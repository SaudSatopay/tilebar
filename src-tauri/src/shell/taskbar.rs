//! Hides and restores the Windows taskbar (spec §5.2, §5.3; recipes in §14).
//!
//! Hide: `ABM_SETSTATE(ABS_AUTOHIDE)` frees the work area. In "Hide completely" mode every tray
//! window is also `SW_HIDE`d, and an `EVENT_OBJECT_SHOW` guard hook re-hides any tray that
//! Explorer shows again (it does so by itself ~1.75 s after every hide). Restore undoes all of
//! it and fixes the auto-hide bit that Explorer persists lazily in StuckRects3.
//!
//! Tray HWNDs are never cached: they change on every Explorer restart.
//!
//! Every path that can end the process restores first: [`quit_and_restore`] (the one exit
//! path), [`emergency_restore`] (panic hook, `WM_ENDSESSION`) and, from outside the process,
//! the watchdog (`watchdog.rs`), which calls [`restore`] with the state saved in the config.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use anyhow::Context;
use tauri::{AppHandle, Manager};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, HWND, LPARAM};
use windows::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_BINARY, RRF_RT_REG_BINARY,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_GETSTATE, ABM_SETSTATE, ABS_AUTOHIDE, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetClassNameW, ShowWindow, ShowWindowAsync, EVENT_OBJECT_SHOW,
    OBJID_WINDOW, SW_HIDE, SW_SHOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

use super::{appbar, msgwindow, watchdog};
use crate::config::{self, Config, SavedTaskbar, TaskbarMode};

/// The guard's switch. The hook callback reads it on every window show system-wide.
static HIDING: AtomicBool = AtomicBool::new(false);
/// The guard's `HWINEVENTHOOK` (0 = none). Only set and cleared on the msgwindow thread.
static GUARD_HOOK: AtomicIsize = AtomicIsize::new(0);
/// While this process has the taskbar hidden: the mode applied ([`mode_code`]), else 0.
/// Atomics, so the panic hook and `WM_ENDSESSION` can read them without a lock.
static HIDDEN_MODE: AtomicU8 = AtomicU8::new(NOT_HIDDEN);
/// Whether the taskbar was auto-hidden before this process first hid it.
static WAS_AUTOHIDE: AtomicBool = AtomicBool::new(false);
/// Serializes hide / re-hide / restore, so a restore can't interleave with a re-hide and
/// leave the taskbar hidden behind it.
static OPS: Mutex<()> = Mutex::new(());
/// Set by the first [`quit_and_restore`]; later calls (e.g. from `ExitRequested`) do nothing.
static QUITTING: AtomicBool = AtomicBool::new(false);

const NOT_HIDDEN: u8 = 0;
/// Byte of the StuckRects3 `Settings` blob that holds the `ABS_*` flags.
const ABS_FLAGS_BYTE: usize = 8;
const STUCK_RECTS3: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StuckRects3");
/// More secondary trays than this means `FindWindowExW` is looping; stop.
const MAX_TRAYS: usize = 32;
/// How long [`emergency_restore`] waits for a running hide / restore before going ahead anyway.
const EMERGENCY_LOCK_WAIT: Duration = Duration::from_millis(500);

/// What startup must do before hiding the taskbar again.
#[derive(Debug)]
pub enum StartupAction {
    Proceed,
    /// The last run hid the taskbar and never shut down cleanly: put it back first.
    RestoreThenProceed,
}

/// True when a run hid the taskbar and ended without restoring it.
fn left_hidden(saved: Option<&SavedTaskbar>) -> bool {
    saved.is_some_and(|s| s.hidden_by_us && !s.clean_shutdown)
}

pub fn startup_action(saved: Option<&SavedTaskbar>) -> StartupAction {
    if left_hidden(saved) {
        StartupAction::RestoreThenProceed
    } else {
        StartupAction::Proceed
    }
}

/// Whether the watchdog must restore the taskbar after the main process has exited.
pub fn watchdog_should_restore(saved: Option<&SavedTaskbar>) -> bool {
    left_hidden(saved)
}

/// The auto-hide bit (byte 8, bit `0x01`) of a StuckRects3 `Settings` blob; `None` if too short.
pub fn autohide_bit(blob: &[u8]) -> Option<bool> {
    blob.get(ABS_FLAGS_BYTE).map(|b| b & ABS_AUTOHIDE as u8 != 0)
}

/// A copy of `blob` with only the auto-hide bit set to `autohide`. A blob of 8 bytes or fewer
/// comes back unchanged.
pub fn patch_autohide_bit(blob: &[u8], autohide: bool) -> Vec<u8> {
    let mut out = blob.to_vec();
    if let Some(flags) = out.get_mut(ABS_FLAGS_BYTE) {
        if autohide {
            *flags |= ABS_AUTOHIDE as u8;
        } else {
            *flags &= !(ABS_AUTOHIDE as u8);
        }
    }
    out
}

/// The blob to write back so StuckRects3 says `was_autohide`, or `None` when it already does
/// (or has no auto-hide byte at all).
fn fixed_settings(blob: &[u8], was_autohide: bool) -> Option<Vec<u8>> {
    match autohide_bit(blob) {
        Some(bit) if bit != was_autohide => Some(patch_autohide_bit(blob, was_autohide)),
        _ => None,
    }
}

/// Whether a window class name (UTF-16, no terminator) is one of Explorer's taskbar windows.
fn is_tray_class(name: &[u16]) -> bool {
    ["Shell_TrayWnd", "Shell_SecondaryTrayWnd"]
        .iter()
        .any(|class| class.encode_utf16().eq(name.iter().copied()))
}

fn mode_code(mode: TaskbarMode) -> u8 {
    match mode {
        TaskbarMode::HideCompletely => 1,
        TaskbarMode::AutoHide => 2,
    }
}

fn mode_from_code(code: u8) -> Option<TaskbarMode> {
    match code {
        1 => Some(TaskbarMode::HideCompletely),
        2 => Some(TaskbarMode::AutoHide),
        _ => None,
    }
}

fn ops() -> MutexGuard<'static, ()> {
    OPS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The current taskbar state, to persist **before** [`apply_hide`] changes anything.
pub fn current_state() -> SavedTaskbar {
    SavedTaskbar { was_autohide: abm_getstate() & ABS_AUTOHIDE != 0, hidden_by_us: true, clean_shutdown: false }
}

/// The mode this process has the taskbar hidden in, or `None` when it isn't hiding it.
pub fn hidden_mode() -> Option<TaskbarMode> {
    mode_from_code(HIDDEN_MODE.load(Ordering::Acquire))
}

/// Hides the taskbar. Persist [`current_state`] first. "Hide completely": auto-hide, the guard
/// hook, then `SW_HIDE` on every tray. "Auto-hide": auto-hide only. To switch modes, call
/// [`restore`] first. Fails, changing nothing, if "Hide completely" can't have its guard.
pub fn apply_hide(mode: TaskbarMode) -> anyhow::Result<()> {
    let _ops = ops();
    if mode == TaskbarMode::HideCompletely && msgwindow::msg_hwnd() == 0 {
        anyhow::bail!("the shell message thread is not running, so the guard hook can't be installed");
    }
    if hidden_mode().is_none() {
        // What restore puts back: the state right before the first hide.
        WAS_AUTOHIDE.store(abm_getstate() & ABS_AUTOHIDE != 0, Ordering::Release);
    }
    abm_setstate(ABS_AUTOHIDE);
    let mut hidden = 0;
    if mode == TaskbarMode::HideCompletely {
        HIDING.store(true, Ordering::SeqCst);
        // WinEvent hooks need the pumping msgwindow thread. Explorer's re-show comes ~1.75 s
        // after the hide, so the hook is in place long before it.
        msgwindow::run_on_msg_thread(Box::new(install_guard));
        hidden = set_trays_visible(false);
    }
    HIDDEN_MODE.store(mode_code(mode), Ordering::Release);
    tracing::info!(
        "taskbar: hidden ({mode:?}; was auto-hide {}; {hidden} trays SW_HIDE)",
        WAS_AUTOHIDE.load(Ordering::Acquire)
    );
    Ok(())
}

/// Puts the taskbar back as `saved` describes: guard off, `ABM_SETSTATE`, `SW_SHOW` on every
/// tray, and the StuckRects3 auto-hide bit. Works without the guard ever having run in this
/// process (the watchdog, startup crash recovery). Every step runs; an error means only the
/// StuckRects3 check or fix failed.
pub fn restore(saved: &SavedTaskbar) -> anyhow::Result<()> {
    let _ops = ops();
    HIDDEN_MODE.store(NOT_HIDDEN, Ordering::Release);
    restore_steps(saved.was_autohide)
}

/// Restores the taskbar if this process hid it. Returns whether it did.
pub fn restore_hidden() -> anyhow::Result<bool> {
    let _ops = ops();
    match take_hidden() {
        Some(was_autohide) => restore_steps(was_autohide).map(|()| true),
        None => Ok(false),
    }
}

/// [`restore_hidden`] for the panic hook and `WM_ENDSESSION`, logging instead of returning.
/// It never waits long for the op lock: a panic may come from inside an op on this very
/// thread, and `WM_ENDSESSION` can arrive re-entrantly while the msgwindow thread waits on
/// Explorer inside one. After [`EMERGENCY_LOCK_WAIT`] it goes ahead without the lock.
pub fn emergency_restore() {
    let deadline = Instant::now() + EMERGENCY_LOCK_WAIT;
    let _ops = loop {
        match OPS.try_lock() {
            Ok(guard) => break Some(guard),
            Err(TryLockError::Poisoned(p)) => break Some(p.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Err(TryLockError::WouldBlock) => break None,
        }
    };
    if let Some(was_autohide) = take_hidden()
        && let Err(e) = restore_steps(was_autohide)
    {
        tracing::error!("taskbar: emergency restore: {e:#}");
    }
}

/// After an Explorer restart (`TaskbarCreated`), once the AppBar is registered again: re-apply
/// auto-hide, which a forced restart drops, and in "Hide completely" mode `SW_HIDE` the new
/// trays. The guard survives the restart and catches trays shown before this runs. No-op
/// unless this process has the taskbar hidden.
pub fn rehide(mode: TaskbarMode) {
    let _ops = ops();
    if hidden_mode().is_none() {
        return;
    }
    abm_setstate(ABS_AUTOHIDE);
    let hidden = if mode == TaskbarMode::HideCompletely { set_trays_visible(false) } else { 0 };
    tracing::info!("taskbar: re-hidden after Explorer restart ({mode:?}; {hidden} trays SW_HIDE)");
}

/// Startup (spec §5.3): restore what a crashed run left hidden, start the watchdog, persist
/// the current state, then hide. Nothing is hidden unless the watchdog runs and the state is
/// saved; on error the taskbar is left as it is.
pub fn startup(cfg: &mut Config, dir: &Path) -> anyhow::Result<()> {
    if let (StartupAction::RestoreThenProceed, Some(prev)) =
        (startup_action(cfg.saved_taskbar.as_ref()), cfg.saved_taskbar.as_ref())
    {
        tracing::warn!("taskbar: the last run left it hidden without a clean shutdown; restoring {prev:?} first");
        if let Err(e) = restore(prev) {
            tracing::error!("taskbar: startup restore: {e:#}");
        }
    }
    watchdog::spawn().context("starting the watchdog")?;
    cfg.saved_taskbar = Some(current_state());
    cfg.save(dir).context("saving the taskbar state")?;
    if let Err(e) = apply_hide(cfg.taskbar_mode) {
        // Nothing was hidden: don't let a later start or the watchdog "restore" this state.
        if let Some(s) = cfg.saved_taskbar.as_mut() {
            s.hidden_by_us = false;
        }
        if let Err(save) = cfg.save(dir) {
            tracing::error!("taskbar: saving the not-hidden state: {save:#}");
        }
        return Err(e);
    }
    Ok(())
}

/// The single exit path: restores the taskbar, gives back the AppBar band, records a clean
/// shutdown in the config, then exits. Only the first call does anything.
pub fn quit_and_restore(app: &AppHandle) {
    if QUITTING.swap(true, Ordering::AcqRel) {
        return;
    }
    tracing::info!("quit: restoring the taskbar");
    match restore_hidden() {
        Ok(true) => {}
        Ok(false) => tracing::info!("quit: the taskbar was not hidden by this process"),
        Err(e) => tracing::error!("quit: taskbar restore: {e:#}"),
    }
    appbar::APPBAR.unregister();
    record_clean_shutdown(app);
    app.exit(0);
}

fn record_clean_shutdown(app: &AppHandle) {
    let Some(state) = app.try_state::<Mutex<Config>>() else {
        tracing::error!("quit: no config state; clean shutdown not recorded");
        return;
    };
    let mut cfg = state.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(saved) = cfg.saved_taskbar.as_mut() else {
        return;
    };
    saved.hidden_by_us = false;
    saved.clean_shutdown = true;
    match cfg.save(&config::data_dir()) {
        Ok(()) => tracing::info!("quit: clean shutdown recorded"),
        Err(e) => tracing::error!("quit: saving the clean shutdown: {e:#}"),
    }
}

/// Clears the hidden state; returns what to restore if this process was hiding the taskbar.
fn take_hidden() -> Option<bool> {
    let was_hidden = HIDDEN_MODE.swap(NOT_HIDDEN, Ordering::AcqRel) != NOT_HIDDEN;
    was_hidden.then(|| WAS_AUTOHIDE.load(Ordering::Acquire))
}

/// Restore steps 1–4 (§14). Takes no lock: [`emergency_restore`] runs it too.
fn restore_steps(was_autohide: bool) -> anyhow::Result<()> {
    // 1. Guard off. The flag stops it at once; the hook can only be removed on its own thread.
    //    (In the watchdog there is neither a msgwindow nor a hook.)
    HIDING.store(false, Ordering::SeqCst);
    if msgwindow::msg_hwnd() != 0 {
        msgwindow::run_on_msg_thread(Box::new(remove_guard));
    }
    // 2. Explorer re-shows the trays itself on this...
    abm_setstate(if was_autohide { ABS_AUTOHIDE } else { 0 });
    // 3. ...and this makes sure.
    let shown = set_trays_visible(true);
    // 4. Explorer may still hold our auto-hide for the next sign-in.
    let fixed = fix_stuck_rects(was_autohide);
    tracing::info!(
        "taskbar: restored (auto-hide {was_autohide}; {shown} trays SW_SHOW; ABM_GETSTATE now {})",
        abm_getstate()
    );
    fixed
}

fn install_guard() {
    if !HIDING.load(Ordering::SeqCst) || GUARD_HOOK.load(Ordering::Relaxed) != 0 {
        return;
    }
    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    let hook = unsafe { SetWinEventHook(EVENT_OBJECT_SHOW, EVENT_OBJECT_SHOW, None, Some(guard_proc), 0, 0, flags) };
    if hook.is_invalid() {
        tracing::error!("taskbar: SetWinEventHook(EVENT_OBJECT_SHOW) failed; Explorer will re-show the taskbar");
        return;
    }
    GUARD_HOOK.store(hook.0 as isize, Ordering::Relaxed);
    tracing::info!("taskbar: guard hook installed");
}

fn remove_guard() {
    let hook = GUARD_HOOK.swap(0, Ordering::Relaxed);
    if hook != 0 {
        let ok = unsafe { UnhookWinEvent(HWINEVENTHOOK(hook as _)) }.as_bool();
        tracing::info!("taskbar: guard hook removed ({ok})");
    }
}

/// The guard. It runs for every window shown anywhere, so the cheapest checks come first, and
/// it never blocks: no locks, no I/O, no logging on the miss path. `ShowWindowAsync` posts the
/// hide instead of waiting for Explorer's thread, so a hung Explorer can't stall the msgwindow.
unsafe extern "system" fn guard_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 || !HIDING.load(Ordering::Relaxed) {
        return;
    }
    let mut class = [0u16; 32];
    let len = unsafe { GetClassNameW(hwnd, &mut class) };
    if len > 0 && is_tray_class(&class[..len as usize]) {
        let _ = unsafe { ShowWindowAsync(hwnd, SW_HIDE) };
        tracing::debug!("taskbar: guard re-hid tray 0x{:X}", hwnd.0 as isize);
    }
}

/// `Shell_TrayWnd` and every `Shell_SecondaryTrayWnd`, found afresh.
fn trays() -> Vec<HWND> {
    let mut trays = Vec::new();
    unsafe {
        if let Ok(primary) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) {
            trays.push(primary);
        }
        let mut after = None;
        while let Ok(secondary) = FindWindowExW(None, after, w!("Shell_SecondaryTrayWnd"), PCWSTR::null()) {
            trays.push(secondary);
            after = Some(secondary);
            if trays.len() > MAX_TRAYS {
                tracing::warn!("taskbar: more than {MAX_TRAYS} tray windows; stopped looking");
                break;
            }
        }
    }
    trays
}

/// `SW_SHOW` or `SW_HIDE` on every tray. Returns how many there were.
fn set_trays_visible(visible: bool) -> usize {
    let cmd = if visible { SW_SHOW } else { SW_HIDE };
    let trays = trays();
    for &tray in &trays {
        let _ = unsafe { ShowWindow(tray, cmd) };
    }
    trays.len()
}

fn appbar_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: hwnd, ..Default::default() }
}

fn abm_getstate() -> u32 {
    let mut data = appbar_data(HWND::default());
    unsafe { SHAppBarMessage(ABM_GETSTATE, &mut data) as u32 }
}

fn abm_setstate(state: u32) {
    let tray = unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) }.unwrap_or_default();
    let mut data = appbar_data(tray);
    data.lParam = LPARAM(state as isize);
    unsafe { SHAppBarMessage(ABM_SETSTATE, &mut data) };
}

/// Makes StuckRects3's auto-hide bit say `was_autohide` (§14 "StuckRects3 trap"). Only that
/// bit is rewritten: the rest of the blob holds positions that change legitimately.
fn fix_stuck_rects(was_autohide: bool) -> anyhow::Result<()> {
    let Some(blob) = read_stuck_rects()? else {
        tracing::info!("taskbar: no StuckRects3 Settings value; nothing to fix");
        return Ok(());
    };
    let Some(fixed) = fixed_settings(&blob, was_autohide) else {
        tracing::info!("taskbar: StuckRects3 auto-hide bit already {was_autohide} (byte 8 = {:02X?})", blob.get(ABS_FLAGS_BYTE));
        return Ok(());
    };
    let err = unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, STUCK_RECTS3, w!("Settings"), REG_BINARY.0, Some(fixed.as_ptr().cast()), fixed.len() as u32)
    };
    err.ok().context("writing StuckRects3 Settings")?;
    tracing::info!(
        "taskbar: StuckRects3 auto-hide bit rewritten to {was_autohide} (byte 8 {:02X} -> {:02X})",
        blob[ABS_FLAGS_BYTE],
        fixed[ABS_FLAGS_BYTE]
    );
    Ok(())
}

/// The StuckRects3 `Settings` blob, or `None` if the value doesn't exist.
fn read_stuck_rects() -> anyhow::Result<Option<Vec<u8>>> {
    let mut len = 0u32;
    let err = unsafe { RegGetValueW(HKEY_CURRENT_USER, STUCK_RECTS3, w!("Settings"), RRF_RT_REG_BINARY, None, None, Some(&mut len)) };
    if err == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    err.ok().context("reading the StuckRects3 Settings size")?;
    let mut blob = vec![0u8; len as usize];
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            STUCK_RECTS3,
            w!("Settings"),
            RRF_RT_REG_BINARY,
            None,
            Some(blob.as_mut_ptr().cast()),
            Some(&mut len),
        )
    };
    err.ok().context("reading StuckRects3 Settings")?;
    blob.truncate(len as usize);
    Ok(Some(blob))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(hidden: bool, clean: bool) -> SavedTaskbar {
        SavedTaskbar { was_autohide: false, hidden_by_us: hidden, clean_shutdown: clean }
    }
    #[test]
    fn startup_with_no_saved_state_proceeds() {
        assert!(matches!(startup_action(None), StartupAction::Proceed));
    }
    #[test]
    fn startup_after_crash_restores_first() {
        assert!(matches!(startup_action(Some(&saved(true, false))), StartupAction::RestoreThenProceed));
    }
    #[test]
    fn startup_after_clean_exit_proceeds() {
        assert!(matches!(startup_action(Some(&saved(false, true))), StartupAction::Proceed));
    }
    #[test]
    fn watchdog_restores_on_unclean_exit() {
        assert!(watchdog_should_restore(Some(&saved(true, false))));
    }
    #[test]
    fn watchdog_skips_after_clean_exit() {
        assert!(!watchdog_should_restore(Some(&saved(true, true))));
    }
    // StuckRects3 byte 8 (this PC's real prefix: 30 00 00 00 FE FF FF FF 02 ...)
    const SR: [u8; 12] = [0x30, 0, 0, 0, 0xFE, 0xFF, 0xFF, 0xFF, 0x02, 0, 0, 0];
    #[test]
    fn patch_sets_autohide_bit() {
        assert_eq!(patch_autohide_bit(&SR, true)[8], 0x03);
    }
    #[test]
    fn patch_clears_autohide_bit_only() {
        let mut b = SR;
        b[8] = 0x03;
        let p = patch_autohide_bit(&b, false);
        assert_eq!(p[8], 0x02);
        assert_eq!(&p[..8], &b[..8]);
        assert_eq!(&p[9..], &b[9..]);
    }
    #[test]
    fn patch_short_blob_is_unchanged() {
        assert_eq!(patch_autohide_bit(&[1, 2, 3], true), vec![1, 2, 3]);
    }
    #[test]
    fn autohide_bit_reads_byte8() {
        assert_eq!(autohide_bit(&SR), Some(false));
        assert_eq!(autohide_bit(&[0; 4]), None);
    }

    // Beyond the brief: the helpers the Win32 code decides with.
    #[test]
    fn watchdog_skips_without_saved_state_or_when_never_hidden() {
        assert!(!watchdog_should_restore(None));
        assert!(!watchdog_should_restore(Some(&saved(false, false))));
    }
    #[test]
    fn startup_proceeds_when_the_last_run_never_hid() {
        assert!(matches!(startup_action(Some(&saved(false, false))), StartupAction::Proceed));
    }
    #[test]
    fn fixed_settings_rewrites_only_a_wrong_bit() {
        let mut on = SR;
        on[8] = 0x03;
        // Explorer kept our 03 although the user had auto-hide off: write 02 back.
        assert_eq!(fixed_settings(&on, false), Some(SR.to_vec()));
        assert_eq!(fixed_settings(&SR, true), Some(on.to_vec()));
        // Already right: no write.
        assert_eq!(fixed_settings(&SR, false), None);
        assert_eq!(fixed_settings(&on, true), None);
        // No auto-hide byte: nothing to fix.
        assert_eq!(fixed_settings(&SR[..8], false), None);
    }
    #[test]
    fn tray_classes_match_exactly() {
        let utf16 = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert!(is_tray_class(&utf16("Shell_TrayWnd")));
        assert!(is_tray_class(&utf16("Shell_SecondaryTrayWnd")));
        assert!(!is_tray_class(&utf16("Shell_TrayWn")));
        assert!(!is_tray_class(&utf16("Shell_TrayWndX")));
        assert!(!is_tray_class(&utf16("Chrome_WidgetWin_1")));
        assert!(!is_tray_class(&[]));
    }
    #[test]
    fn mode_codes_round_trip_and_zero_means_not_hidden() {
        for mode in [TaskbarMode::HideCompletely, TaskbarMode::AutoHide] {
            assert_ne!(mode_code(mode), NOT_HIDDEN);
            assert_eq!(mode_from_code(mode_code(mode)), Some(mode));
        }
        assert_eq!(mode_from_code(NOT_HIDDEN), None);
    }
}
