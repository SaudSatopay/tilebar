//! What the apps section's buttons do (spec §5.4): launch, switch, minimize, cycle, pin/unpin
//! and close. The decisions are pure functions; the effects are Win32 calls.
//!
//! Window effects never block on the target app: minimize and restore go through
//! `ShowWindowAsync`, close is a posted `WM_CLOSE` (never `TerminateProcess`), and each
//! foreground switch runs on a short-lived thread of its own, never on the shell message thread.
//! `ShellExecuteW` may take a while (or show an error box), so launches get a thread too.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};
use ts_rs::TS;
use windows::core::{BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetLastActivePopup, GetWindow, GetWindowThreadProcessId, IsHungAppWindow,
    IsIconic, IsWindow, IsWindowVisible, PeekMessageW, PostMessageW, SendMessageTimeoutW, SetForegroundWindow,
    ShowWindowAsync, GW_OWNER, MSG, PM_NOREMOVE, SMTO_ABORTIFHUNG, SW_MINIMIZE, SW_RESTORE, SW_SHOWNORMAL, WM_CLOSE,
    WM_NULL,
};

use super::grouping::same;
use super::{enumerate, icons, AppsService, ComGuard};
use crate::config::{self, Config, LaunchTarget, PinnedApp};

/// What a left click on an app item does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickAction {
    /// No windows: start the pinned app.
    Launch,
    /// Bring this window to the front (restoring it if minimized).
    Activate(isize),
    /// The item's only window is already in front: minimize it.
    Minimize(isize),
}

/// A right-click menu choice on an app item.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum AppAction {
    Pin,
    Unpin,
    Close,
}

/// `windows`: the item's windows in order, each with whether it is minimized. `foreground`: the
/// last foreground window that isn't ours, as [`effective_foreground`] resolves it.
pub fn click_action(windows: &[(isize, bool)], foreground: Option<isize>) -> ClickAction {
    match windows {
        [] => ClickAction::Launch,
        &[(hwnd, minimized)] if foreground == Some(hwnd) && !minimized => ClickAction::Minimize(hwnd),
        &[(hwnd, _)] => ClickAction::Activate(hwnd),
        several => {
            let next = foreground.and_then(|f| several.iter().position(|w| w.0 == f)).map_or(0, |k| (k + 1) % several.len());
            ClickAction::Activate(several[next].0)
        }
    }
}

/// The foreground window as the dock counts it: a tracked window stays itself; anything else
/// (an owned Save As dialog, a message box) counts as the window at the root of its owner
/// chain (`root_owner`, i.e. `GetAncestor(GA_ROOTOWNER)`), so its app stays active and a click
/// on that app still minimizes it.
pub fn effective_foreground(
    foreground: Option<isize>,
    is_tracked: impl Fn(isize) -> bool,
    root_owner: impl Fn(isize) -> isize,
) -> Option<isize> {
    let f = foreground?;
    if is_tracked(f) {
        return Some(f);
    }
    Some(Some(root_owner(f)).filter(|&r| r != 0).unwrap_or(f))
}

/// The pin for a running app, from its item key (the windows' `app_key`), its exe and its name.
/// - An AUMID key that `shell:AppsFolder` resolves (`aumid_resolves`) launches through it: Store
///   and packaged apps, File Explorer, Chrome PWAs and profiles, Squirrel apps' Start-menu
///   entries. Packaged apps and File Explorer pin by AUMID even if the check fails, since their
///   exe can't be started directly.
/// - Otherwise the exe; a Squirrel `<root>\app-<version>\X.exe`, which an update deletes, pins
///   the `<root>\X.exe` stub instead when it exists (`file_exists`).
/// - Ids follow seeding ([`super::pinned::pin_id`]): the AUMID for an AUMID target, the target
///   file in lowercase for a path, so the app's windows group under the pin.
///
/// `None`: nothing to launch (a window known only by its HWND, an AUMID with no exe).
pub fn pin_for(
    key: &str,
    exe: Option<&str>,
    name: String,
    aumid_resolves: impl Fn(&str) -> bool,
    file_exists: impl Fn(&str) -> bool,
) -> Option<PinnedApp> {
    let is_aumid = !key.is_empty() && !key.contains('\\') && !key.starts_with("hwnd:");
    if is_aumid && (key.contains('!') || key == enumerate::EXPLORER_AUMID || aumid_resolves(key)) {
        return Some(PinnedApp { id: key.to_owned(), name, target: LaunchTarget::Aumid(key.to_owned()) });
    }
    let exe = exe.filter(|e| !e.is_empty()).or_else(|| key.contains('\\').then_some(key))?;
    let path = squirrel_stub(exe).filter(|s| file_exists(s)).unwrap_or_else(|| exe.to_owned());
    Some(PinnedApp { id: path.to_lowercase(), name, target: LaunchTarget::Path(path) })
}

/// `<root>\X.exe` for a Squirrel install's `<root>\app-<version>\X.exe`.
fn squirrel_stub(exe: &str) -> Option<String> {
    let exe = Path::new(exe);
    let version_dir = exe.parent()?;
    if !version_dir.file_name()?.to_string_lossy().to_ascii_lowercase().starts_with("app-") {
        return None;
    }
    let root = version_dir.parent().filter(|r| !r.as_os_str().is_empty())?;
    Some(root.join(exe.file_name()?).to_string_lossy().into_owned())
}

/// Whether to share the foreground thread's input state for a switch: never with no foreground
/// window or with our own thread, and never with a thread that is hung (`hung`) or doesn't
/// answer at once (`responds`). While attached, our focus changes wait on that thread.
pub fn should_attach(fg_thread: u32, me: u32, hung: impl FnOnce() -> bool, responds: impl FnOnce() -> bool) -> bool {
    fg_thread != 0 && fg_thread != me && !hung() && responds()
}

/// `pins` with `pin` appended; `None` if a pin with its id is already there.
pub fn with_pin(pins: &[PinnedApp], pin: PinnedApp) -> Option<Vec<PinnedApp>> {
    if pins.iter().any(|p| same(&p.id, &pin.id)) {
        return None;
    }
    let mut out = pins.to_vec();
    out.push(pin);
    Some(out)
}

/// `pins` without the pin(s) whose id is `key`; `None` if there is none.
pub fn without_pin(pins: &[PinnedApp], key: &str) -> Option<Vec<PinnedApp>> {
    let out: Vec<PinnedApp> = pins.iter().filter(|p| !same(&p.id, key)).cloned().collect();
    (out.len() != pins.len()).then_some(out)
}

/// Left click on an app item: launch it, bring its window to the front, minimize it, or cycle
/// through its windows ([`click_action`]).
#[tauri::command(async)]
pub fn app_click(app: AppHandle, key: String) {
    let Some(apps) = app.try_state::<Arc<AppsService>>() else { return };
    let windows = apps.windows_for(&key);
    let action = click_action(&windows, apps.last_foreground());
    tracing::debug!("app_click: {} window(s) -> {action:?}", windows.len());
    match action {
        ClickAction::Launch => match pinned_target(&app, &key) {
            Some(target) => launch(target),
            None => tracing::warn!("app_click: no windows and no pin to launch"),
        },
        ClickAction::Activate(hwnd) => on_activation_thread(move || activate(hwnd)),
        ClickAction::Minimize(hwnd) => minimize(hwnd),
    }
}

/// A right-click menu choice: pin or unpin (edits `config.pinned` and saves it), or close
/// every window of the item.
#[tauri::command(async)]
pub fn app_action(app: AppHandle, key: String, action: AppAction) {
    let Some(apps) = app.try_state::<Arc<AppsService>>() else { return };
    let changed = match action {
        AppAction::Close => {
            for (hwnd, _) in apps.windows_for(&key) {
                close(hwnd);
            }
            return;
        }
        AppAction::Pin => match new_pin(&apps, &key) {
            Some(pin) => edit_pins(&app, |pins| with_pin(pins, pin)),
            None => {
                tracing::warn!("app_action: this item has nothing to launch, not pinned");
                false
            }
        },
        AppAction::Unpin => edit_pins(&app, |pins| without_pin(pins, &key)),
    };
    if changed {
        apps.refresh();
    }
}

/// An app item's popup menu closed. Showing it made the dock the foreground window (a popup
/// menu needs that to close on an outside click); unless the user has since clicked another
/// window, give the foreground back to the app that had it, so typing reaches it again.
#[tauri::command(async)]
pub fn app_menu_closed(app: AppHandle) {
    hand_back_foreground(&app, enumerate::is_ours);
}

/// After a popup menu owned by the dock has closed (an app item's menu, the dock menu): if the
/// foreground window still passes `still_ours` (the user has not clicked another window since),
/// give the foreground back to the app that had it. Runs on an activation thread.
pub fn hand_back_foreground(app: &AppHandle, still_ours: impl Fn(isize) -> bool + Send + 'static) {
    let Some(apps) = app.try_state::<Arc<AppsService>>() else { return };
    let Some(previous) = apps.last_foreground() else { return };
    on_activation_thread(move || {
        let fg = unsafe { GetForegroundWindow() };
        let minimized = || unsafe { IsIconic(HWND(previous as _)) }.as_bool();
        if should_hand_back(still_ours(fg.0 as isize), minimized) {
            activate(previous);
        }
    });
}

/// Whether [`hand_back_foreground`] gives the foreground back: only while it is `still_ours`
/// (the user hasn't clicked another window since) and the previous window isn't `minimized`,
/// which activating would restore.
pub fn should_hand_back(still_ours: bool, minimized: impl FnOnce() -> bool) -> bool {
    still_ours && !minimized()
}

/// Runs a foreground switch on a short-lived thread of its own, never on the shell message
/// thread (it runs the taskbar guard, the WinEvent hooks and the end-session restore): a switch
/// that waits on a hung app, or on a minimized window's restore, then stalls only this thread.
pub(crate) fn on_activation_thread(f: impl FnOnce() + Send + 'static) {
    let spawned = std::thread::Builder::new().name("apps-activate".into()).spawn(move || {
        // Creates this thread's message queue, which AttachThreadInput needs.
        let mut msg = MSG::default();
        let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
        f();
    });
    if let Err(e) = spawned {
        tracing::warn!("app_click: could not start the activation thread: {e}");
    }
}

/// The pin for the running item `key` ([`pin_for`]), from its windows' exe and the item's
/// display name. Runs on the command thread, outside the Config lock: the AUMID check is a COM
/// call (`icons::apps_folder_resolves` brings its own `ComGuard`).
fn new_pin(apps: &AppsService, key: &str) -> Option<PinnedApp> {
    let exe = apps.tracked().into_iter().find(|w| same(&w.app_key, key)).and_then(|w| w.exe_path);
    let name = apps.item(key).map(|i| i.name).filter(|n| !n.is_empty()).unwrap_or_else(|| key.to_owned());
    pin_for(key, exe.as_deref(), name, icons::apps_folder_resolves, |p| Path::new(p).is_file())
}

/// Applies `edit` to `config.pinned` and saves; false if it changed nothing.
fn edit_pins(app: &AppHandle, edit: impl FnOnce(&[PinnedApp]) -> Option<Vec<PinnedApp>>) -> bool {
    let state = app.state::<Mutex<Config>>();
    let mut cfg = state.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(pins) = edit(&cfg.pinned) else { return false };
    cfg.pinned = pins;
    if let Err(e) = cfg.save(&config::data_dir()) {
        tracing::error!("saving pins failed: {e:#}");
    }
    true
}

fn pinned_target(app: &AppHandle, key: &str) -> Option<LaunchTarget> {
    let state = app.state::<Mutex<Config>>();
    let cfg = state.lock().unwrap_or_else(PoisonError::into_inner);
    cfg.pinned.iter().find(|p| same(&p.id, key)).map(|p| p.target.clone())
}

/// Opens a pin the way Explorer does: the default verb on the `.lnk`/exe, or
/// `shell:AppsFolder\<AUMID>`.
fn launch(target: LaunchTarget) {
    let file = match &target {
        LaunchTarget::Path(p) => p.clone(),
        LaunchTarget::Aumid(a) => icons::apps_folder(a),
    };
    let spawned = std::thread::Builder::new().name("apps-launch".into()).spawn(move || {
        // ShellExecute may hand off to shell extensions, which want an STA.
        let _com = ComGuard::new();
        let null = PCWSTR::null();
        let r = unsafe { ShellExecuteW(None, null, &HSTRING::from(file.as_str()), null, null, SW_SHOWNORMAL) };
        // Values above 32 mean success.
        if r.0 as isize <= 32 {
            tracing::warn!("launch failed: ShellExecuteW returned {}", r.0 as isize);
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("launch: could not start a thread: {e}");
    }
}

/// How long [`activate`] waits for a minimized window's restore to land.
const RESTORE_WAIT: Duration = Duration::from_millis(250);

/// The window to bring forward for the app window `hwnd`:
/// - `hwnd` is disabled (a modal dialog is open): the enabled window it waits on, following
///   `first_owned` (the first visible window an owner owns) through nested modal dialogs;
/// - else its last active popup (a modeless dialog) if that is visible;
/// - else `hwnd` itself, also when no visible modal dialog turns up (a restore still pending).
///
/// `last_popup` is `GetLastActivePopup(hwnd)` read before any restore: restoring activates
/// `hwnd`, which then becomes its own last active popup.
pub fn activation_target(
    hwnd: isize,
    last_popup: isize,
    enabled: impl Fn(isize) -> bool,
    visible: impl Fn(isize) -> bool,
    first_owned: impl Fn(isize) -> Option<isize>,
) -> isize {
    if !enabled(hwnd) {
        // Bounded: owner chains are short, and a cycle must not hang the message thread.
        let mut owner = hwnd;
        for _ in 0..8 {
            match first_owned(owner) {
                Some(w) if enabled(w) => return w,
                Some(w) => owner = w,
                None => break,
            }
        }
        return hwnd;
    }
    if last_popup != hwnd && last_popup != 0 && visible(last_popup) {
        return last_popup;
    }
    hwnd
}

/// Restores `hwnd` if minimized and brings it, or its dialog ([`activation_target`]), to the
/// front. Runs on an activation thread ([`on_activation_thread`]).
pub(crate) fn activate(hwnd: isize) {
    let h = HWND(hwnd as _);
    unsafe {
        // Gone already (e.g. the window "Close window" just closed).
        if !IsWindow(Some(h)).as_bool() {
            return;
        }
        let last_popup = GetLastActivePopup(h).0 as isize;
        if IsIconic(h).as_bool() {
            let _ = ShowWindowAsync(h, SW_RESTORE);
            // The app's handling of the restore activates `h`, overriding a dialog brought
            // forward before then, and only after that are its dialogs shown again. So wait
            // until it is restored and, if a modal dialog is open, that dialog is visible; but
            // never long on a hung app.
            let settled = || {
                !IsIconic(h).as_bool() && (IsWindowEnabled(h).as_bool() || first_owned_visible(hwnd).is_some())
            };
            let until = Instant::now() + RESTORE_WAIT;
            while !settled() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let target = activation_target(
            hwnd,
            last_popup,
            |w| IsWindowEnabled(HWND(w as _)).as_bool(),
            |w| IsWindowVisible(HWND(w as _)).as_bool(),
            first_owned_visible,
        );
        if !set_foreground(HWND(target as _)) {
            tracing::warn!("app_click: SetForegroundWindow was refused");
        }
    }
}

/// The topmost visible top-level window owned by `owner`.
fn first_owned_visible(owner: isize) -> Option<isize> {
    unsafe extern "system" fn find(h: HWND, l: LPARAM) -> BOOL {
        // SAFETY: `l` is the `&mut (isize, isize)` passed below, alive for the whole EnumWindows call.
        let (owner, found) = unsafe { &mut *(l.0 as *mut (isize, isize)) };
        let owned = unsafe { GetWindow(h, GW_OWNER) }.is_ok_and(|o| o.0 as isize == *owner);
        if owned && unsafe { IsWindowVisible(h) }.as_bool() {
            *found = h.0 as isize;
            return false.into();
        }
        true.into()
    }
    let mut state = (owner, 0isize);
    // Stopping early makes EnumWindows report an error; the result is in `state`.
    let _ = unsafe { EnumWindows(Some(find), LPARAM(&mut state as *mut (isize, isize) as isize)) };
    Some(state.1).filter(|&h| h != 0)
}

/// How long the foreground thread gets to answer before we decline to attach to it.
const RESPONSIVE_MS: u32 = 50;

/// `SetForegroundWindow` from a process that isn't in front: the dock never takes activation,
/// so Windows' foreground lock would refuse the call (and flash the window instead). Sharing
/// the foreground thread's input state for the call lifts it, unless that thread is hung or
/// busy ([`should_attach`]); then the plain call is tried. Attach and detach always pair up.
fn set_foreground(target: HWND) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg == target {
            return true;
        }
        let fg_thread = if fg.is_invalid() { 0 } else { GetWindowThreadProcessId(fg, None) };
        let me = GetCurrentThreadId();
        let attach = should_attach(fg_thread, me, || IsHungAppWindow(fg).as_bool(), || responds(fg));
        let attached = attach && AttachThreadInput(me, fg_thread, true).as_bool();
        let ok = SetForegroundWindow(target).as_bool();
        if attached {
            let _ = AttachThreadInput(me, fg_thread, false);
        }
        tracing::debug!("set_foreground: attached={attached} ok={ok}");
        ok
    }
}

/// Whether `hwnd`'s thread answers a `WM_NULL` within [`RESPONSIVE_MS`].
fn responds(hwnd: HWND) -> bool {
    let mut result = 0usize;
    let r = unsafe {
        SendMessageTimeoutW(hwnd, WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, RESPONSIVE_MS, Some(&mut result))
    };
    r.0 != 0
}

/// Minimizes `hwnd`; Windows activates the next window.
fn minimize(hwnd: isize) {
    let _ = unsafe { ShowWindowAsync(HWND(hwnd as _), SW_MINIMIZE) };
}

/// Asks `hwnd` to close, as its close button would; the app may still prompt to save.
pub(crate) fn close(hwnd: isize) {
    if let Err(e) = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_CLOSE, WPARAM(0), LPARAM(0)) } {
        tracing::warn!("close: PostMessageW(WM_CLOSE) failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::{build_items, TrackedWindow};

    #[test] fn no_windows_launches() { assert_eq!(click_action(&[], None), ClickAction::Launch); }
    #[test] fn single_foreground_minimizes() { assert_eq!(click_action(&[(1, false)], Some(1)), ClickAction::Minimize(1)); }
    #[test] fn single_background_activates() { assert_eq!(click_action(&[(1, false)], Some(9)), ClickAction::Activate(1)); }
    #[test] fn single_minimized_activates() { assert_eq!(click_action(&[(1, true)], Some(1)), ClickAction::Activate(1)); }
    #[test] fn several_cycles_from_foreground() { assert_eq!(click_action(&[(1, false), (2, false), (3, false)], Some(2)), ClickAction::Activate(3)); }
    #[test] fn several_wraps() { assert_eq!(click_action(&[(1, false), (2, false)], Some(2)), ClickAction::Activate(1)); }

    #[test]
    fn several_without_foreground_activate_the_first() {
        assert_eq!(click_action(&[(4, true), (5, false)], Some(9)), ClickAction::Activate(4));
        assert_eq!(click_action(&[(4, false), (5, false)], None), ClickAction::Activate(4));
    }

    /// Window 1 is Notepad; 50 is its Save As dialog (owned, so not tracked).
    fn owner_of(h: isize) -> isize {
        if h == 50 { 1 } else { h }
    }

    #[test]
    fn an_owned_dialog_in_front_counts_as_its_owner() {
        let tracked = |h: isize| h == 1;
        let fg = effective_foreground(Some(50), tracked, owner_of);
        assert_eq!(fg, Some(1));
        // So the app's button still minimizes it...
        assert_eq!(click_action(&[(1, false)], fg), ClickAction::Minimize(1));
        // ...and stays marked active.
        let w = TrackedWindow { hwnd: 1, app_key: "Notepad!App".into(), title: "t".into(), exe_path: None, minimized: false };
        assert!(build_items(&[], &[w], fg)[0].active);
    }

    #[test]
    fn a_tracked_owned_window_stays_itself() {
        // An owned window with WS_EX_APPWINDOW has its own button: it is the foreground itself.
        let tracked = |h: isize| h == 1 || h == 50;
        assert_eq!(effective_foreground(Some(50), tracked, owner_of), Some(50));
        assert_eq!(click_action(&[(1, false), (50, false)], Some(50)), ClickAction::Activate(1));
    }

    #[test]
    fn no_foreground_or_no_owner_passes_through() {
        assert_eq!(effective_foreground(None, |_| false, owner_of), None);
        // The desktop, or a window GetAncestor can't resolve (0): itself.
        assert_eq!(effective_foreground(Some(7), |_| false, |_| 0), Some(7));
        assert_eq!(effective_foreground(Some(7), |_| false, owner_of), Some(7));
    }

    /// Window 1 owns 50 (Save As), which owns 60 (an overwrite prompt); 70 is a modeless Find
    /// window owned by 2.
    fn first_owned(h: isize) -> Option<isize> {
        match h {
            1 => Some(50),
            50 => Some(60),
            2 => Some(70),
            _ => None,
        }
    }

    #[test]
    fn a_disabled_window_hands_activation_to_its_modal_dialog() {
        let visible = |_| true;
        // Save As open: 1 is disabled; GetLastActivePopup may already name 1 itself (a restore
        // activated it).
        assert_eq!(activation_target(1, 1, |h| h != 1, visible, first_owned), 50);
        // Save As has its own prompt open: both are disabled.
        assert_eq!(activation_target(1, 1, |h| h == 60, visible, first_owned), 60);
        // Restore still pending (the dialog is hidden, so nothing is owned and visible): itself.
        assert_eq!(activation_target(1, 50, |h| h != 1, visible, |_| None), 1);
    }

    #[test]
    fn an_enabled_window_hands_activation_to_its_visible_last_popup() {
        let enabled = |_| true;
        assert_eq!(activation_target(2, 70, enabled, |_| true, first_owned), 70);
        // A popup that has been hidden is skipped; no popup at all is the window itself.
        assert_eq!(activation_target(2, 70, enabled, |h| h != 70, first_owned), 2);
        assert_eq!(activation_target(2, 2, enabled, |_| true, first_owned), 2);
        assert_eq!(activation_target(2, 0, enabled, |_| true, first_owned), 2);
    }

    // Task 17c F4: the hand-back must never un-minimize the window it hands back to.
    #[test]
    fn the_hand_back_skips_a_minimized_previous_window() {
        assert!(should_hand_back(true, || false));
        assert!(!should_hand_back(true, || true), "activating it would restore what the user minimized");
        // The user clicked another window meanwhile: nothing to hand back, nothing to probe.
        assert!(!should_hand_back(false, || panic!("probed IsIconic without a hand-back")));
    }

    #[test]
    fn attach_only_to_a_responsive_foreground_thread_of_another_app() {
        let yes = || true;
        let no = || false;
        assert!(should_attach(7, 1, no, yes));
        assert!(!should_attach(0, 1, no, yes), "no foreground window");
        assert!(!should_attach(1, 1, no, yes), "our own thread");
        assert!(!should_attach(7, 1, yes, yes), "hung (IsHungAppWindow)");
        assert!(!should_attach(7, 1, no, no), "busy (WM_NULL timed out)");
        // A window already known to be hung is not probed (the probe itself waits).
        assert!(!should_attach(7, 1, yes, || panic!("probed a hung window")));
    }

    /// `aumid_resolves` for a fixed set of AUMIDs registered with the Start menu.
    fn registered(aumids: &[&'static str]) -> impl Fn(&str) -> bool {
        let aumids = aumids.to_vec();
        move |a| aumids.iter().any(|k| k.eq_ignore_ascii_case(a))
    }

    fn running(hwnd: isize, app_key: &str, exe: &str) -> TrackedWindow {
        TrackedWindow { hwnd, app_key: app_key.into(), title: "t".into(), exe_path: Some(exe.into()), minimized: false }
    }

    /// The new pin's item: pinned, and holding `windows`.
    fn item_of(pin: &PinnedApp, windows: &[TrackedWindow]) -> crate::apps::AppItem {
        let items = build_items(std::slice::from_ref(pin), windows, None);
        assert_eq!(items.len(), 1, "every window groups under the new pin");
        items[0].clone()
    }

    #[test]
    fn a_registered_aumid_pins_through_the_apps_folder() {
        // A Chrome PWA: its windows carry the app's AUMID but run plain chrome.exe.
        let pwa = "Chrome._crx_abcdefghijklmnop";
        let chrome = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
        let pin = pin_for(pwa, Some(chrome), "Mail".into(), registered(&[pwa]), |_| false).unwrap();
        assert_eq!((pin.id.as_str(), pin.name.as_str()), (pwa, "Mail"));
        assert_eq!(pin.target, LaunchTarget::Aumid(pwa.into()));
        let item = item_of(&pin, &[running(1, pwa, chrome)]);
        assert!(item.pinned && item.running);
        // A Squirrel app whose Start-menu shortcut carries its AUMID: launching through it
        // survives auto-updates.
        let discord = "com.squirrel.Discord.Discord";
        let versioned = r"C:\u\AppData\Local\Discord\app-1.0.9\Discord.exe";
        let pin = pin_for(discord, Some(versioned), "Discord".into(), registered(&[discord]), |_| true).unwrap();
        assert_eq!(pin.target, LaunchTarget::Aumid(discord.into()));
    }

    #[test]
    fn packaged_apps_and_file_explorer_pin_by_aumid_even_if_unregistered() {
        // A packaged app's exe can't be started directly.
        let calc = "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App";
        let frame_host = r"C:\Windows\System32\ApplicationFrameHost.exe";
        let pin = pin_for(calc, Some(frame_host), "Calculator".into(), registered(&[]), |_| true).unwrap();
        assert_eq!(pin.id, calc);
        assert_eq!(pin.target, LaunchTarget::Aumid(calc.into()));
        let pin = pin_for(enumerate::EXPLORER_AUMID, Some(r"C:\Windows\explorer.exe"), "File Explorer".into(), registered(&[]), |_| true)
            .unwrap();
        assert_eq!(pin.target, LaunchTarget::Aumid(enumerate::EXPLORER_AUMID.into()));
    }

    #[test]
    fn a_squirrel_exe_pins_its_root_stub_not_the_versioned_exe() {
        let versioned = r"C:\u\AppData\Local\Discord\app-1.0.9\Discord.exe";
        let stub = r"C:\u\AppData\Local\Discord\Discord.exe";
        let key = versioned.to_lowercase(); // windows without an AUMID key on the exe
        let pin = pin_for(&key, Some(versioned), "Discord".into(), registered(&[]), |p| p.eq_ignore_ascii_case(stub)).unwrap();
        assert_eq!(pin.target, LaunchTarget::Path(stub.into()));
        // The id seeding gives a shortcut to that stub: its target file, lowercase.
        assert_eq!(pin.id, stub.to_lowercase());
        // This version's windows and the next one's group under it.
        let next = r"C:\u\AppData\Local\Discord\app-1.0.10\Discord.exe";
        let item = item_of(&pin, &[running(1, &key, versioned), running(2, &next.to_lowercase(), next)]);
        assert!(item.pinned && item.running && item.window_count == 2);
        // No stub on disk: the exe itself.
        let pin = pin_for(&key, Some(versioned), "Discord".into(), registered(&[]), |_| false).unwrap();
        assert_eq!(pin.id, key);
        assert_eq!(pin.target, LaunchTarget::Path(versioned.into()));
    }

    #[test]
    fn other_desktop_apps_pin_their_exe_and_unlaunchable_ones_are_not_pinned() {
        let zed = r"C:\X\Zed.exe";
        let pin = pin_for(r"c:\x\zed.exe", Some(zed), "Zed".into(), registered(&[]), |_| true).unwrap();
        assert_eq!(pin.id, r"c:\x\zed.exe");
        assert_eq!(pin.target, LaunchTarget::Path(zed.into()));
        // A desktop app's own AUMID with no Start-menu entry: its exe, which its windows match.
        let tool = r"C:\Apps\Tool.exe";
        let pin = pin_for("Vendor.Tool", Some(tool), "Tool".into(), registered(&[]), |_| true).unwrap();
        assert_eq!(pin.id, r"c:\apps\tool.exe");
        assert_eq!(pin.target, LaunchTarget::Path(tool.into()));
        assert!(item_of(&pin, &[running(1, "Vendor.Tool", tool)]).running);
        // Nothing to launch.
        assert_eq!(pin_for("hwnd:1a2b", None, "?".into(), registered(&[]), |_| true), None);
        assert_eq!(pin_for("Vendor.Tool", None, "Tool".into(), registered(&[]), |_| true), None);
    }

    fn pin(id: &str) -> PinnedApp {
        PinnedApp { id: id.into(), name: id.to_uppercase(), target: LaunchTarget::Aumid(id.into()) }
    }

    #[test]
    fn pinning_appends_once() {
        let pins = vec![pin("a")];
        let after = with_pin(&pins, pin("b")).unwrap();
        assert_eq!(after.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(with_pin(&after, pin("B")), None, "ids compare case-insensitively");
    }

    #[test]
    fn unpinning_removes_by_id_case_insensitively() {
        let pins = vec![pin("a"), pin(r"c:\x\zed.exe"), pin("c")];
        let after = without_pin(&pins, r"C:\X\Zed.exe").unwrap();
        assert_eq!(after.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["a", "c"]);
        assert_eq!(without_pin(&after, "missing"), None);
    }

    #[test]
    fn app_action_wire_format_is_snake_case() {
        assert_eq!(serde_json::to_value(AppAction::Unpin).unwrap(), "unpin");
        assert_eq!(serde_json::from_value::<AppAction>("close".into()).unwrap(), AppAction::Close);
    }
}
