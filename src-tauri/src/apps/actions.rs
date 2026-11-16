//! What the apps section's buttons do (spec §5.4): launch, switch, minimize, cycle, pin/unpin
//! and close. The decisions are pure functions; the effects are Win32 calls.
//!
//! Window effects never block on the target app: minimize and restore go through
//! `ShowWindowAsync`, close is a posted `WM_CLOSE` (never `TerminateProcess`), and the
//! foreground switch runs on the shell message thread. `ShellExecuteW` may take a while (or show
//! an error box), so launches get a thread of their own.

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
    EnumWindows, GetForegroundWindow, GetLastActivePopup, GetWindow, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, PostMessageW, SetForegroundWindow, ShowWindowAsync, GW_OWNER, SW_MINIMIZE, SW_RESTORE,
    SW_SHOWNORMAL, WM_CLOSE,
};

use super::grouping::same;
use super::{enumerate, icons, AppsService, ComGuard};
use crate::config::{self, Config, LaunchTarget, PinnedApp};
use crate::shell::msgwindow;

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

/// What a new pin for a running app launches, from its item key (the windows' `app_key`) and
/// exe. Packaged apps (`<family>!<app>`) and File Explorer go through `shell:AppsFolder`; a
/// desktop app's own AUMID may have no Start-menu entry to launch, so it runs its exe.
pub fn pin_target(key: &str, exe: Option<&str>) -> Option<LaunchTarget> {
    if key.contains('!') || key == enumerate::EXPLORER_AUMID {
        return Some(LaunchTarget::Aumid(key.to_owned()));
    }
    if let Some(exe) = exe.filter(|e| !e.is_empty()) {
        return Some(LaunchTarget::Path(exe.to_owned()));
    }
    if key.starts_with("hwnd:") {
        None
    } else if key.contains('\\') {
        Some(LaunchTarget::Path(key.to_owned()))
    } else {
        Some(LaunchTarget::Aumid(key.to_owned()))
    }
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
        ClickAction::Activate(hwnd) => msgwindow::run_on_msg_thread(Box::new(move || activate(hwnd))),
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
    let Some(apps) = app.try_state::<Arc<AppsService>>() else { return };
    let Some(previous) = apps.last_foreground() else { return };
    msgwindow::run_on_msg_thread(Box::new(move || {
        let fg = unsafe { GetForegroundWindow() };
        if enumerate::is_ours(fg.0 as isize) {
            activate(previous);
        }
    }));
}

/// The pin for the running item `key`: its windows' exe, the item's display name.
fn new_pin(apps: &AppsService, key: &str) -> Option<PinnedApp> {
    let exe = apps.tracked().into_iter().find(|w| same(&w.app_key, key)).and_then(|w| w.exe_path);
    let target = pin_target(key, exe.as_deref())?;
    let name = apps.item(key).map(|i| i.name).filter(|n| !n.is_empty()).unwrap_or_else(|| key.to_owned());
    Some(PinnedApp { id: key.to_owned(), name, target })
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
/// front. Run on the shell message thread: it has the message queue `AttachThreadInput` needs,
/// and it is never the dock's UI thread.
fn activate(hwnd: isize) {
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

/// `SetForegroundWindow` from a process that isn't in front: the dock never takes activation,
/// so Windows' foreground lock would refuse the call (and flash the window instead). Sharing
/// the foreground thread's input state for the call lifts it.
fn set_foreground(target: HWND) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg == target {
            return true;
        }
        let fg_thread = if fg.is_invalid() { 0 } else { GetWindowThreadProcessId(fg, None) };
        let me = GetCurrentThreadId();
        let attached = fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, true).as_bool();
        let ok = SetForegroundWindow(target).as_bool();
        if attached {
            let _ = AttachThreadInput(me, fg_thread, false);
        }
        ok
    }
}

/// Minimizes `hwnd`; Windows activates the next window.
fn minimize(hwnd: isize) {
    let _ = unsafe { ShowWindowAsync(HWND(hwnd as _), SW_MINIMIZE) };
}

/// Asks `hwnd` to close, as its close button would; the app may still prompt to save.
fn close(hwnd: isize) {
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

    #[test]
    fn pin_targets_packaged_apps_by_aumid_and_desktop_apps_by_exe() {
        let calc = "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App";
        let frame_host = Some(r"C:\Windows\System32\ApplicationFrameHost.exe");
        assert_eq!(pin_target(calc, frame_host), Some(LaunchTarget::Aumid(calc.into())));
        assert_eq!(
            pin_target("Microsoft.Windows.Explorer", Some(r"C:\Windows\explorer.exe")),
            Some(LaunchTarget::Aumid("Microsoft.Windows.Explorer".into()))
        );
        // A desktop app's own AUMID may not be launchable through shell:AppsFolder; its exe is.
        let chrome = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
        assert_eq!(pin_target("Chrome", Some(chrome)), Some(LaunchTarget::Path(chrome.into())));
        assert_eq!(pin_target(r"c:\x\zed.exe", Some(r"C:\X\Zed.exe")), Some(LaunchTarget::Path(r"C:\X\Zed.exe".into())));
        // Nothing to launch.
        assert_eq!(pin_target("hwnd:1a2b", None), None);
        assert_eq!(pin_target(r"c:\x\zed.exe", None), Some(LaunchTarget::Path(r"c:\x\zed.exe".into())));
        assert_eq!(pin_target("Vendor.App", None), Some(LaunchTarget::Aumid("Vendor.App".into())));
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
