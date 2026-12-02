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

use std::cell::RefCell;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicU8, AtomicUsize, Ordering};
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
    FindWindowExW, FindWindowW, GetClassNameW, IsWindowVisible, ShowWindow, ShowWindowAsync,
    EVENT_OBJECT_SHOW, OBJID_WINDOW, SW_HIDE, SW_SHOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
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
/// Whether the last restore in this process failed (any step). Quit then records an unclean
/// shutdown, so the watchdog redoes the full restore right after exit.
static RESTORE_INCOMPLETE: AtomicBool = AtomicBool::new(false);
/// Live [`GuardSuspension`]s. While above 0 the guard leaves shown trays alone (the tray button
/// shows `Shell_TrayWnd` for ~75 ms, v2 spec §5.10); `HIDING` itself is untouched, so a restore
/// or re-hide meanwhile works as usual.
static SUSPENSIONS: AtomicUsize = AtomicUsize::new(0);
/// Bumped by every restore ([`restore_steps`]), so work that found the taskbar hidden can tell
/// that a restore ran since ([`still_hidden`]).
static RESTORES: AtomicU64 = AtomicU64::new(0);

const NOT_HIDDEN: u8 = 0;
/// Byte of the StuckRects3 `Settings` blob that holds the `ABS_*` flags.
const ABS_FLAGS_BYTE: usize = 8;
const STUCK_RECTS3: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StuckRects3");
/// More secondary trays than this means `FindWindowExW` is looping; stop.
const MAX_TRAYS: usize = 32;
/// How long [`emergency_restore`] waits for a running hide / restore before going ahead anyway.
const EMERGENCY_LOCK_WAIT: Duration = Duration::from_millis(500);
/// Restore re-checks (and re-fixes) the result this many times...
const VERIFY_ATTEMPTS: u32 = 3;
/// ...each after this pause, so a guard `ShowWindowAsync(SW_HIDE)` still queued at Explorer
/// lands before we look.
const VERIFY_SETTLE: Duration = Duration::from_millis(50);
/// `<data dir>\watchdog-restored-<pid>`: the watchdog restored the taskbar after `pid` died.
const RESTORED_MARKER_PREFIX: &str = "watchdog-restored-";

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

/// `watchdog_restored`: the watchdog left a marker for `saved.pid`, i.e. it already restored
/// the taskbar after that run died. Restoring again would undo whatever the user changed since.
pub fn startup_action(saved: Option<&SavedTaskbar>, watchdog_restored: bool) -> StartupAction {
    if left_hidden(saved) && !watchdog_restored {
        StartupAction::RestoreThenProceed
    } else {
        StartupAction::Proceed
    }
}

/// What happened before a hide, which decides where its `was_autohide` comes from.
#[derive(Debug, Clone, Copy)]
pub enum Before<'a> {
    /// Startup. `restore_ok`: whether restoring `prev` (a run that left the taskbar hidden)
    /// worked, or `None` when nothing needed restoring. `trays`: taskbar windows found after it.
    Startup { prev: Option<&'a SavedTaskbar>, restore_ok: Option<bool>, trays: usize },
    /// A mode switch while this process has the taskbar hidden (one while it isn't hides
    /// nothing: `settings::switch_taskbar`). `hidden_with`: the saved state it hid the taskbar
    /// with; `None` only if that state is missing, which hiding after saving rules out.
    ModeSwitch { hidden_with: Option<&'a SavedTaskbar> },
}

/// Where the `was_autohide` to save (and restore at quit) comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WasAutohide {
    /// The live `ABM_GETSTATE`: nothing of ours is in it.
    Live,
    /// This saved value: the live state may still hold our own auto-hide (a restore failed, or
    /// was only just undone), and saving that would make quit write it into StuckRects3.
    Known(bool),
    /// Don't hide this run: with no taskbar windows the live state can't be trusted.
    DontHide,
}

impl WasAutohide {
    /// The value to use, given the live one; `None` means don't hide.
    pub fn resolve(self, live: bool) -> Option<bool> {
        match self {
            WasAutohide::Live => Some(live),
            WasAutohide::Known(v) => Some(v),
            WasAutohide::DontHide => None,
        }
    }
}

/// The one rule for which `was_autohide` a hide saves and later restores (spec §5.3, §14): the
/// saved value whenever the live state may be ours, the live state only when it can't be.
pub fn was_autohide_source(before: Before<'_>) -> WasAutohide {
    match before {
        Before::Startup { trays: 0, .. } => WasAutohide::DontHide,
        Before::Startup { prev: Some(prev), restore_ok: Some(false), .. } => WasAutohide::Known(prev.was_autohide),
        Before::Startup { .. } => WasAutohide::Live,
        Before::ModeSwitch { hidden_with: Some(saved) } => WasAutohide::Known(saved.was_autohide),
        Before::ModeSwitch { hidden_with: None } => WasAutohide::Live,
    }
}

/// What quit writes back: a clean shutdown if the restore worked, otherwise "still hidden,
/// unclean", so the watchdog redoes the full (idempotent) restore as soon as we exit.
fn record_exit(saved: &mut SavedTaskbar, restored: bool) {
    saved.hidden_by_us = !restored;
    saved.clean_shutdown = restored;
}

/// Whether quit records a clean shutdown ([`record_exit`]): its own restore worked, or there was
/// nothing of ours to restore (`outcome` of [`restore_hidden`]), and no earlier restore in this
/// process failed (`restore_incomplete`). Earlier ones include startup's restore of a run that
/// left the taskbar hidden: if that failed and startup then bailed, the config still holds that
/// run's state, and recording "unclean" leaves it owed, unchanged, for the next start. If it
/// worked, the restore is no longer owed, and a clean record keeps the next start from redoing it
/// over whatever the user has changed since.
fn quit_restored(outcome: &anyhow::Result<bool>, restore_incomplete: bool) -> bool {
    outcome.is_ok() && !restore_incomplete
}

/// The saved state to keep when startup saved `ours` and then failed to hide: `ours`, marked not
/// hidden (nothing was), unless startup's restore of `prev` failed: that restore is still owed,
/// so `prev` goes back unchanged for the next start.
fn state_after_failed_hide(prev: Option<&SavedTaskbar>, restore_ok: Option<bool>, ours: &SavedTaskbar) -> SavedTaskbar {
    match (prev, restore_ok) {
        (Some(prev), Some(false)) => prev.clone(),
        _ => SavedTaskbar { hidden_by_us: false, ..ours.clone() },
    }
}

/// What is still wrong after a restore, from `ABM_GETSTATE` and every tray's visibility.
#[derive(Debug, PartialEq, Eq)]
struct Mismatch {
    autohide_wrong: bool,
    /// Indexes (into the tray list) of trays still hidden.
    hidden_trays: Vec<usize>,
    no_trays: bool,
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if self.autohide_wrong {
            parts.push("auto-hide state wrong".to_string());
        }
        if !self.hidden_trays.is_empty() {
            parts.push(format!("{} tray(s) hidden", self.hidden_trays.len()));
        }
        if self.no_trays {
            parts.push("no taskbar windows (Explorer not running?)".to_string());
        }
        f.write_str(&parts.join(", "))
    }
}

fn restore_mismatch(abm_state: u32, was_autohide: bool, trays_visible: &[bool]) -> Option<Mismatch> {
    let m = Mismatch {
        autohide_wrong: (abm_state & ABS_AUTOHIDE != 0) != was_autohide,
        hidden_trays: trays_visible.iter().enumerate().filter(|(_, v)| !**v).map(|(i, _)| i).collect(),
        no_trays: trays_visible.is_empty(),
    };
    (m.autohide_wrong || !m.hidden_trays.is_empty() || m.no_trays).then_some(m)
}

fn restored_marker_name(pid: u32) -> String {
    format!("{RESTORED_MARKER_PREFIX}{pid}")
}

fn is_restored_marker(name: &str) -> bool {
    name.strip_prefix(RESTORED_MARKER_PREFIX)
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

/// The file the watchdog writes after restoring the taskbar for dead process `pid`.
pub fn restored_marker(dir: &Path, pid: u32) -> PathBuf {
    dir.join(restored_marker_name(pid))
}

/// Deletes every watchdog marker in `dir` (they only describe runs that are over).
fn remove_restored_markers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_str().is_some_and(is_restored_marker)
            && let Err(e) = std::fs::remove_file(entry.path())
        {
            tracing::warn!("taskbar: removing {}: {e}", entry.path().display());
        }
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

/// The current taskbar state, with `was_autohide` read live from `ABM_GETSTATE`. Persist it
/// **before** [`apply_hide`] changes anything, with `was_autohide` replaced as
/// [`was_autohide_source`] says (the live read may be our own auto-hide).
pub fn current_state() -> SavedTaskbar {
    SavedTaskbar {
        was_autohide: abm_getstate() & ABS_AUTOHIDE != 0,
        hidden_by_us: true,
        clean_shutdown: false,
        pid: std::process::id(),
    }
}

/// The mode this process has the taskbar hidden in, or `None` when it isn't hiding it.
/// Whether `quit_and_restore` has begun.
pub fn quitting() -> bool {
    QUITTING.load(Ordering::Acquire)
}

pub fn hidden_mode() -> Option<TaskbarMode> {
    mode_from_code(HIDDEN_MODE.load(Ordering::Acquire))
}

/// Suspends the guard until the returned value drops: Explorer's trays may then be shown
/// without the guard re-hiding them. Nesting is counted; the guard resumes when the last one
/// drops, and any tray left visible is hidden then ([`GuardSuspension`]). Keep it short (the tray
/// button holds it for ~75 ms) and hold it as a local, so every path drops it, unwinding included.
pub fn suspend_guard() -> GuardSuspension {
    SUSPENSIONS.fetch_add(1, Ordering::SeqCst);
    GuardSuspension { hidden_by_holder: RefCell::new(Vec::new()) }
}

/// Whether a [`GuardSuspension`] is alive.
pub fn guard_suspended() -> bool {
    SUSPENSIONS.load(Ordering::SeqCst) > 0
}

/// RAII from [`suspend_guard`]. Dropping the last one resumes the guard and, while it is hiding
/// the taskbar, hides any tray still visible: a show during the suspension was skipped by the
/// guard, and nothing else would hide it again.
#[must_use = "the guard resumes as soon as the suspension is dropped"]
pub struct GuardSuspension {
    /// Trays the holder has already posted a hide for ([`GuardSuspension::hides`]): their hide may
    /// not have landed yet, so the resume doesn't hide (and log) them a second time.
    hidden_by_holder: RefCell<Vec<isize>>,
}

impl GuardSuspension {
    /// The holder has posted a hide for `tray` itself.
    pub fn hides(&self, tray: isize) {
        self.hidden_by_holder.borrow_mut().push(tray);
    }
}

impl Drop for GuardSuspension {
    fn drop(&mut self) {
        if SUSPENSIONS.fetch_sub(1, Ordering::SeqCst) == 1 {
            rehide_after_suspension(&self.hidden_by_holder.borrow());
        }
    }
}

/// The last suspension ended. Only while the guard is on (`HIDING`), so a restore that ran
/// meanwhile is never undone. Posted (`ShowWindowAsync`): it never waits on Explorer.
fn rehide_after_suspension(hidden_by_holder: &[isize]) {
    if !HIDING.load(Ordering::SeqCst) {
        return;
    }
    let visible: Vec<(isize, bool)> = trays().iter().map(|&t| (t.0 as isize, unsafe { IsWindowVisible(t) }.as_bool())).collect();
    for tray in trays_to_rehide(&visible, hidden_by_holder) {
        if HIDING.load(Ordering::SeqCst) {
            let _ = unsafe { ShowWindowAsync(HWND(tray as _), SW_HIDE) };
            tracing::info!("taskbar: tray 0x{tray:X} still visible after a guard suspension; hidden");
        }
    }
}

/// The trays to hide when a suspension ends: the visible ones (`(tray, visible)`), except those
/// whose hide the holder already posted.
fn trays_to_rehide(visible: &[(isize, bool)], hidden_by_holder: &[isize]) -> Vec<isize> {
    visible.iter().filter(|(t, v)| *v && !hidden_by_holder.contains(t)).map(|(t, _)| *t).collect()
}

/// The op lock (hide / re-hide / restore / quit), for work on Explorer's trays that must not
/// interleave with them: the tray button holds it for its whole press (≤ ~150 ms), so a quit or
/// a restore waits for the press instead of landing in the middle of it.
pub(crate) fn lock_ops() -> MutexGuard<'static, ()> {
    ops()
}

/// The taskbar's state as some work found it: hidden by the guard ("Hide completely"), as of
/// a given restore count. [`hidden_state`] takes it, [`still_hidden`] checks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HiddenState {
    restores: u64,
}

impl HiddenState {
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        HiddenState { restores: 0 }
    }
}

/// `Some` while this process hides the trays with the guard ("Hide completely").
pub fn hidden_state() -> Option<HiddenState> {
    let completely = hidden_mode() == Some(TaskbarMode::HideCompletely);
    (HIDING.load(Ordering::SeqCst) && completely).then(|| HiddenState { restores: RESTORES.load(Ordering::SeqCst) })
}

/// Whether the taskbar is still as `found` found it: hidden by the guard, and no restore has run
/// since. Only then may a tray shown meanwhile be hidden again; after a restore (quit, the panic
/// hook, `WM_ENDSESSION`, a mode switch) hiding it would strand the user without a taskbar.
pub fn still_hidden(found: HiddenState) -> bool {
    may_rehide(Some(found), HIDING.load(Ordering::SeqCst), hidden_mode() == Some(TaskbarMode::HideCompletely), RESTORES.load(Ordering::SeqCst))
}

/// [`still_hidden`]'s rule over the raw state.
fn may_rehide(found: Option<HiddenState>, hiding: bool, completely: bool, restores_now: u64) -> bool {
    found.is_some_and(|f| hiding && completely && f.restores == restores_now)
}

/// Whether the guard hides a window shown with `id_object`: a whole window, while it is hiding
/// the taskbar and no [`GuardSuspension`] is alive. The class check comes after.
fn guard_acts(id_object: i32, hiding: bool, suspensions: usize) -> bool {
    id_object == OBJID_WINDOW.0 && hiding && suspensions == 0
}

/// Hides the taskbar. Persist the state first, and pass its `was_autohide` (chosen by
/// [`was_autohide_source`]): it is what every restore in this process puts back, so the live
/// state, which may still be our own auto-hide, is never re-read here. "Hide completely":
/// auto-hide, the guard hook, then `SW_HIDE` on every tray. "Auto-hide": auto-hide only. To
/// switch modes, call [`restore`] first. Fails, changing nothing, if "Hide completely" can't
/// have its guard.
pub fn apply_hide(mode: TaskbarMode, was_autohide: bool) -> anyhow::Result<()> {
    let _ops = ops();
    // QUITTING is set before quit_and_restore takes this lock, so a hide that gets here first is
    // restored by that quit, and one that comes after it never hides what nothing will restore.
    if QUITTING.load(Ordering::Acquire) {
        anyhow::bail!("the app is quitting; not hiding the taskbar");
    }
    if mode == TaskbarMode::HideCompletely && msgwindow::msg_hwnd() == 0 {
        anyhow::bail!("the shell message thread is not running, so the guard hook can't be installed");
    }
    WAS_AUTOHIDE.store(was_autohide, Ordering::Release);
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
/// process (the watchdog, startup crash recovery). Every step runs; an error means the result
/// check (auto-hide state, tray visibility, trays present) or the StuckRects3 fix failed, so the
/// live auto-hide may still be ours.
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

/// Startup (spec §5.3): restore what a crashed run left hidden (unless its watchdog already
/// did), show any tray still hidden, start the watchdog, persist the state, then hide. Nothing
/// is hidden unless the watchdog runs and the state is saved; on error the taskbar is left as
/// it is. The saved `was_autohide` follows [`was_autohide_source`]: after a failed restore it
/// is the last run's, never the live state (which may still be our auto-hide); with no tray
/// windows nothing is hidden this run and the config is left alone.
pub fn startup(cfg: &mut Config, dir: &Path) -> anyhow::Result<()> {
    let prev = cfg.saved_taskbar.clone();
    let watchdog_restored = prev.as_ref().is_some_and(|p| p.pid != 0 && restored_marker(dir, p.pid).exists());
    let restore_ok = match (startup_action(prev.as_ref(), watchdog_restored), prev.as_ref()) {
        (StartupAction::RestoreThenProceed, Some(prev)) => {
            tracing::warn!("taskbar: the last run left it hidden without a clean shutdown; restoring {prev:?} first");
            let restored = restore(prev);
            if let Err(e) = &restored {
                tracing::error!(
                    "taskbar: startup restore: {e:#}; keeping the last run's auto-hide ({}) as the user's",
                    prev.was_autohide
                );
            }
            Some(restored.is_ok())
        }
        _ if watchdog_restored => {
            tracing::info!("taskbar: the watchdog already restored it after the last run; keeping the current state");
            None
        }
        _ => None,
    };
    // Explorer never SW_HIDEs its own trays, so a hidden one is a dead run's leftover with no
    // saved state to restore it from (e.g. the config was lost).
    let shown = show_hidden_trays();
    if shown > 0 {
        tracing::warn!(
            "taskbar: {shown} tray(s) were hidden with nothing to restore them from; shown again. \
             ABM_GETSTATE is {}; its auto-hide may be a leftover of ours too, and is kept as the user's",
            abm_getstate()
        );
    }
    let trays = trays().len();
    let source = was_autohide_source(Before::Startup { prev: prev.as_ref(), restore_ok, trays });
    let mut state = current_state();
    let Some(was_autohide) = source.resolve(state.was_autohide) else {
        // ABM_GETSTATE goes to Shell_TrayWnd: without it the live state is unknown, and saving
        // it could make quit write a wrong auto-hide bit into StuckRects3. The config and any
        // watchdog marker stay as they are for the next start.
        anyhow::bail!("no taskbar windows (Explorer not running?); not hiding the taskbar this run");
    };
    state.was_autohide = was_autohide;
    watchdog::spawn().context("starting the watchdog")?;
    cfg.saved_taskbar = Some(state.clone());
    cfg.save(dir).context("saving the taskbar state")?;
    // Only now: a start that bailed above still needs the marker for the config it left alone.
    remove_restored_markers(dir);
    if let Err(e) = apply_hide(cfg.taskbar_mode, was_autohide) {
        // Nothing was hidden: don't let a later start or the watchdog "restore" this state, but
        // keep a restore that is still owed.
        cfg.saved_taskbar = Some(state_after_failed_hide(prev.as_ref(), restore_ok, &state));
        if let Err(save) = cfg.save(dir) {
            tracing::error!("taskbar: saving the not-hidden state: {save:#}");
        }
        return Err(e);
    }
    Ok(())
}

/// The single exit path: restores the taskbar, gives back the AppBar band, records a clean
/// shutdown in the config (only if every restore in this process worked: [`quit_restored`]),
/// then exits. Only the first call does anything.
pub fn quit_and_restore(app: &AppHandle) {
    if QUITTING.swap(true, Ordering::AcqRel) {
        return;
    }
    tracing::info!("quit: restoring the taskbar");
    let outcome = restore_hidden();
    match &outcome {
        Ok(true) => {}
        Ok(false) => tracing::info!("quit: the taskbar was not hidden by this process"),
        Err(e) => tracing::error!("quit: taskbar restore: {e:#}"),
    }
    // An earlier restore in this process (startup, panic hook, WM_ENDSESSION) may have failed too.
    let restored = quit_restored(&outcome, RESTORE_INCOMPLETE.load(Ordering::Acquire));
    appbar::APPBAR.unregister();
    record_shutdown(app, restored);
    app.exit(0);
}

fn record_shutdown(app: &AppHandle, restored: bool) {
    let Some(state) = app.try_state::<Mutex<Config>>() else {
        tracing::error!("quit: no config state; shutdown not recorded");
        return;
    };
    let mut cfg = state.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(saved) = cfg.saved_taskbar.as_mut() else {
        return;
    };
    record_exit(saved, restored);
    match cfg.save(&config::data_dir()) {
        Ok(()) if restored => tracing::info!("quit: clean shutdown recorded"),
        Ok(()) => tracing::warn!("quit: restore incomplete; recorded as unclean so the watchdog restores again"),
        Err(e) => tracing::error!("quit: saving the shutdown state: {e:#}"),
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
    //    (In the watchdog there is neither a msgwindow nor a hook.) The count tells a tray press
    //    in flight not to hide the tray again ([`still_hidden`]).
    RESTORES.fetch_add(1, Ordering::SeqCst);
    HIDING.store(false, Ordering::SeqCst);
    if msgwindow::msg_hwnd() != 0 {
        msgwindow::run_on_msg_thread(Box::new(remove_guard));
    }
    // 2. Explorer re-shows the trays itself on this...
    abm_setstate(if was_autohide { ABS_AUTOHIDE } else { 0 });
    // 3. ...and this makes sure; then check, re-fixing what a late guard hide undid.
    let shown = set_trays_visible(true);
    let verified = verify_restored(was_autohide);
    // 4. Explorer may still hold our auto-hide for the next sign-in.
    let fixed = fix_stuck_rects(was_autohide);
    let result = match (verified, fixed) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e),
        (Err(v), Err(f)) => Err(v.context(format!("also: {f:#}"))),
    };
    RESTORE_INCOMPLETE.store(result.is_err(), Ordering::Release);
    match &result {
        Ok(()) => tracing::info!(
            "taskbar: restored (auto-hide {was_autohide}; {shown} trays SW_SHOW; ABM_GETSTATE now {})",
            abm_getstate()
        ),
        Err(e) => tracing::error!("taskbar: restore incomplete (auto-hide {was_autohide}): {e:#}"),
    }
    result
}

/// Checks that `ABM_GETSTATE` and every tray's visibility match the restored state, after a
/// short settle; re-applies whatever doesn't (a guard `SW_HIDE` posted just before the guard
/// went off can land after our `SW_SHOW`). Errors if it still doesn't match.
fn verify_restored(was_autohide: bool) -> anyhow::Result<()> {
    let want = if was_autohide { ABS_AUTOHIDE } else { 0 };
    let mut fixes = 0;
    loop {
        std::thread::sleep(VERIFY_SETTLE);
        let trays = trays();
        let visible: Vec<bool> = trays.iter().map(|&t| unsafe { IsWindowVisible(t) }.as_bool()).collect();
        let Some(mismatch) = restore_mismatch(abm_getstate(), was_autohide, &visible) else {
            return Ok(());
        };
        if fixes == VERIFY_ATTEMPTS {
            anyhow::bail!("taskbar not restored: {mismatch}");
        }
        fixes += 1;
        tracing::warn!("taskbar: restore check {fixes}: {mismatch}; re-applying");
        if mismatch.autohide_wrong {
            abm_setstate(want);
        }
        for &i in &mismatch.hidden_trays {
            let _ = unsafe { ShowWindow(trays[i], SW_SHOW) };
        }
    }
}

/// `SW_SHOW` on every tray, for when the state to restore is unknown (watchdog). Returns how
/// many there were.
pub fn show_trays() -> usize {
    set_trays_visible(true)
}

/// `SW_SHOW` on every tray that is hidden. Returns how many were.
fn show_hidden_trays() -> usize {
    let mut shown = 0;
    for tray in trays() {
        if !unsafe { IsWindowVisible(tray) }.as_bool() {
            let _ = unsafe { ShowWindow(tray, SW_SHOW) };
            shown += 1;
        }
    }
    shown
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
    if !guard_acts(id_object, HIDING.load(Ordering::Relaxed), SUSPENSIONS.load(Ordering::Relaxed)) {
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

/// Serializes tests that read [`guard_suspended`]: the count is process-wide, and tests run in
/// parallel (here and in `tray.rs`).
#[cfg(test)]
pub(crate) static SUSPENSION_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_suspension_nests() {
        let _one_at_a_time = SUSPENSION_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(!guard_suspended());
        let outer = suspend_guard();
        let inner = suspend_guard();
        assert!(guard_suspended());
        drop(inner);
        assert!(guard_suspended(), "the outer suspension still holds");
        drop(outer);
        assert!(!guard_suspended());
    }
    #[test]
    fn the_resume_skips_trays_the_holder_already_hides() {
        // The main tray (1): the press posted its hide, which hasn't landed yet. The secondary (2):
        // Explorer showed it meanwhile. 3 is hidden.
        assert_eq!(trays_to_rehide(&[(1, true), (2, true), (3, false)], &[1]), vec![2]);
        assert_eq!(trays_to_rehide(&[(1, true)], &[]), vec![1]);
        assert!(trays_to_rehide(&[(1, false)], &[]).is_empty());
    }
    #[test]
    fn rehide_only_in_the_state_found() {
        let found = Some(HiddenState { restores: 3 });
        assert!(may_rehide(found, true, true, 3));
        assert!(!may_rehide(found, true, true, 4), "a restore ran since (and the taskbar was hidden again)");
        assert!(!may_rehide(found, false, true, 3), "restored: the guard is off");
        assert!(!may_rehide(found, true, false, 3), "switched to Auto-hide");
        assert!(!may_rehide(None, true, true, 3), "it wasn't hidden by the guard to begin with");
    }
    #[test]
    fn the_guard_leaves_trays_alone_while_suspended() {
        let window = OBJID_WINDOW.0;
        assert!(guard_acts(window, true, 0));
        assert!(!guard_acts(window, true, 1), "suspended");
        assert!(!guard_acts(window, true, 2), "nested");
        assert!(!guard_acts(window, false, 0), "not hiding");
        assert!(!guard_acts(-4, true, 0), "OBJID_CLIENT: not a whole window");
    }

    fn saved(hidden: bool, clean: bool) -> SavedTaskbar {
        SavedTaskbar { was_autohide: false, hidden_by_us: hidden, clean_shutdown: clean, pid: 7 }
    }
    #[test]
    fn startup_with_no_saved_state_proceeds() {
        assert!(matches!(startup_action(None, false), StartupAction::Proceed));
    }
    #[test]
    fn startup_after_crash_restores_first() {
        assert!(matches!(startup_action(Some(&saved(true, false)), false), StartupAction::RestoreThenProceed));
    }
    #[test]
    fn startup_after_clean_exit_proceeds() {
        assert!(matches!(startup_action(Some(&saved(false, true)), false), StartupAction::Proceed));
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
        assert!(matches!(startup_action(Some(&saved(false, false)), false), StartupAction::Proceed));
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

    // Review fix round 1.
    #[test]
    fn startup_after_watchdog_restore_proceeds() {
        // The watchdog already put the taskbar back; restoring again would undo user changes.
        assert!(matches!(startup_action(Some(&saved(true, false)), true), StartupAction::Proceed));
        assert!(matches!(startup_action(None, true), StartupAction::Proceed));
    }
    #[test]
    fn exit_record_is_clean_only_when_the_restore_worked() {
        let mut s = saved(true, false);
        record_exit(&mut s, true);
        assert_eq!((s.hidden_by_us, s.clean_shutdown), (false, true));
        assert!(!watchdog_should_restore(Some(&s)));
        record_exit(&mut s, false);
        assert_eq!((s.hidden_by_us, s.clean_shutdown), (true, false));
        // A failed restore at quit makes the watchdog redo it after exit.
        assert!(watchdog_should_restore(Some(&s)));
        assert_eq!((s.was_autohide, s.pid), (false, 7));
    }
    // Task 17c F1 correction: a restore still owed after a bailed startup stays owed because the
    // failed startup restore makes quit record "unclean" (RESTORE_INCOMPLETE), unchanged.
    #[test]
    fn a_failed_startup_restore_leaves_the_owed_state_unchanged_at_quit() {
        // Startup's restore of pid 7's leftover failed, then startup bailed (no trays, or no
        // watchdog): the config still holds pid 7's state. Nothing of ours is hidden at quit.
        let owed = saved(true, false);
        let mut s = owed.clone();
        record_exit(&mut s, quit_restored(&Ok(false), true));
        assert_eq!(s, owed);
        assert!(matches!(startup_action(Some(&s), false), StartupAction::RestoreThenProceed));
    }
    #[test]
    fn an_owed_restore_already_done_at_startup_is_recorded_clean() {
        // Startup restored pid 7's leftover, then bailed (no watchdog). The restore is done: the
        // next start must not redo it over whatever the user has changed since.
        let mut s = saved(true, false);
        record_exit(&mut s, quit_restored(&Ok(false), false));
        assert_eq!((s.hidden_by_us, s.clean_shutdown), (false, true));
        assert!(matches!(startup_action(Some(&s), false), StartupAction::Proceed));
    }
    #[test]
    fn a_failed_restore_anywhere_in_the_run_makes_quit_record_unclean() {
        assert!(quit_restored(&Ok(true), false));
        assert!(!quit_restored(&Ok(true), true), "an earlier restore (panic hook, WM_ENDSESSION) failed");
        assert!(!quit_restored(&Err(anyhow::anyhow!("trays still hidden")), false));
    }
    #[test]
    fn a_failed_hide_at_startup_keeps_a_restore_that_is_still_owed() {
        let prev = SavedTaskbar { was_autohide: true, ..saved(true, false) };
        let ours = SavedTaskbar { was_autohide: true, hidden_by_us: true, clean_shutdown: false, pid: 4242 };
        // The startup restore of prev failed: prev goes back unchanged, still owed.
        let kept = state_after_failed_hide(Some(&prev), Some(false), &ours);
        assert_eq!(kept, prev);
        assert!(matches!(startup_action(Some(&kept), false), StartupAction::RestoreThenProceed));
        // Nothing owed (the restore worked, or none was needed): this run's state, not hidden.
        for (p, ok) in [(Some(&prev), Some(true)), (None, None)] {
            let kept = state_after_failed_hide(p, ok, &ours);
            assert_eq!(kept, SavedTaskbar { hidden_by_us: false, ..ours.clone() });
            assert!(!watchdog_should_restore(Some(&kept)));
        }
    }
    #[test]
    fn restore_check_accepts_only_the_exact_state() {
        assert_eq!(restore_mismatch(0, false, &[true, true]), None);
        assert_eq!(restore_mismatch(ABS_AUTOHIDE, true, &[true]), None);
        // Other ABS bits don't matter.
        assert_eq!(restore_mismatch(2, false, &[true]), None);
        let m = restore_mismatch(ABS_AUTOHIDE, false, &[true, false]).unwrap();
        assert_eq!(m, Mismatch { autohide_wrong: true, hidden_trays: vec![1], no_trays: false });
        assert_eq!(m.to_string(), "auto-hide state wrong, 1 tray(s) hidden");
        let m = restore_mismatch(0, true, &[]).unwrap();
        assert_eq!(m, Mismatch { autohide_wrong: true, hidden_trays: vec![], no_trays: true });
        assert_eq!(restore_mismatch(0, false, &[false, false]).unwrap().hidden_trays, vec![0, 1]);
    }
    // Final review C1: a failed restore must never make our own auto-hide the user's.
    #[test]
    fn fresh_start_reads_the_live_state() {
        assert_eq!(was_autohide_source(Before::Startup { prev: None, restore_ok: None, trays: 2 }), WasAutohide::Live);
        // A clean last run (or one the watchdog already restored) needed no restore either.
        let clean = saved(false, true);
        assert_eq!(
            was_autohide_source(Before::Startup { prev: Some(&clean), restore_ok: None, trays: 1 }),
            WasAutohide::Live
        );
    }
    #[test]
    fn startup_after_a_successful_restore_reads_the_live_state() {
        let prev = SavedTaskbar { was_autohide: true, ..saved(true, false) };
        assert_eq!(
            was_autohide_source(Before::Startup { prev: Some(&prev), restore_ok: Some(true), trays: 2 }),
            WasAutohide::Live
        );
    }
    #[test]
    fn startup_after_a_failed_restore_keeps_the_last_runs_value() {
        // The live ABM state may still be our auto-hide: never take it as the user's.
        for was in [false, true] {
            let prev = SavedTaskbar { was_autohide: was, ..saved(true, false) };
            assert_eq!(
                was_autohide_source(Before::Startup { prev: Some(&prev), restore_ok: Some(false), trays: 2 }),
                WasAutohide::Known(was)
            );
        }
    }
    #[test]
    fn startup_without_tray_windows_does_not_hide() {
        let prev = saved(true, false);
        for restore_ok in [None, Some(true), Some(false)] {
            assert_eq!(
                was_autohide_source(Before::Startup { prev: Some(&prev), restore_ok, trays: 0 }),
                WasAutohide::DontHide
            );
        }
        assert_eq!(was_autohide_source(Before::Startup { prev: None, restore_ok: None, trays: 0 }), WasAutohide::DontHide);
    }
    #[test]
    fn mode_switch_keeps_the_saved_value() {
        for was in [false, true] {
            let old = SavedTaskbar { was_autohide: was, ..saved(true, false) };
            assert_eq!(was_autohide_source(Before::ModeSwitch { hidden_with: Some(&old) }), WasAutohide::Known(was));
        }
        // No saved state to keep: the live state is all there is.
        assert_eq!(was_autohide_source(Before::ModeSwitch { hidden_with: None }), WasAutohide::Live);
    }
    #[test]
    fn known_value_overrides_the_live_one_in_the_state_to_save() {
        let live = SavedTaskbar { was_autohide: true, hidden_by_us: true, clean_shutdown: false, pid: 42 };
        assert_eq!(WasAutohide::Known(false).resolve(live.was_autohide), Some(false));
        assert_eq!(WasAutohide::Live.resolve(live.was_autohide), Some(true));
        assert_eq!(WasAutohide::DontHide.resolve(live.was_autohide), None);
    }

    #[test]
    fn restored_markers_are_named_by_pid_and_cleaned_up() {
        assert_eq!(restored_marker_name(1234), "watchdog-restored-1234");
        assert!(is_restored_marker("watchdog-restored-1234"));
        assert!(!is_restored_marker("watchdog-restored-"));
        assert!(!is_restored_marker("watchdog-restored-12a"));
        assert!(!is_restored_marker("config.json"));
        let d = tempfile::tempdir().unwrap();
        std::fs::write(restored_marker(d.path(), 1), b"").unwrap();
        std::fs::write(restored_marker(d.path(), 22), b"").unwrap();
        std::fs::write(d.path().join("config.json"), b"{}").unwrap();
        remove_restored_markers(d.path());
        assert!(!restored_marker(d.path(), 1).exists());
        assert!(!restored_marker(d.path(), 22).exists());
        assert!(d.path().join("config.json").exists());
    }
}
