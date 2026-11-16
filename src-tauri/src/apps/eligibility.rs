//! Which top-level windows get a dock button (spec §5.4). Pure rules; the facts come from
//! `enumerate`.

/// Facts about one top-level window that decide whether it belongs on the taskbar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowInfo {
    pub visible: bool,
    /// DWM-cloaked (`DWMWA_CLOAKED`): suspended Store apps, windows on other virtual desktops.
    pub cloaked: bool,
    /// `WS_EX_TOOLWINDOW`.
    pub tool_window: bool,
    /// `WS_EX_APPWINDOW`: forces a taskbar button.
    pub app_window: bool,
    /// `GetWindow(GW_OWNER)` is non-null.
    pub has_owner: bool,
    pub title_empty: bool,
    /// Belongs to this process (the dock, popover, settings, message window).
    pub is_ours: bool,
}

/// Visible, not cloaked, titled, not ours, and either `WS_EX_APPWINDOW` or an unowned
/// non-tool window. `WS_EX_APPWINDOW` wins over `WS_EX_TOOLWINDOW` and an owner, as on the
/// Windows taskbar.
pub fn is_taskbar_eligible(w: &WindowInfo) -> bool {
    w.visible
        && !w.cloaked
        && !w.is_ours
        && !w.title_empty
        && (w.app_window || (!w.tool_window && !w.has_owner))
}

/// Shell UI that is never an app: the Windows taskbars, and the shell's `CoreWindow` surfaces.
/// On build 26300 the open Start menu is a `Windows.UI.Core.CoreWindow` titled "Search" in
/// **SearchHost.exe** (spec §14); the other hosts carry Start, Action Center and Quick Settings
/// on other builds. Excluded from window tracking and from the last foreground window.
/// `exe_file` is the process image's file name (any case).
pub fn is_shell_ui(class: &str, exe_file: &str) -> bool {
    const SHELL_HOSTS: [&str; 4] =
        ["searchhost.exe", "startmenuexperiencehost.exe", "shellexperiencehost.exe", "shellhost.exe"];
    match class {
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" => true,
        "Windows.UI.Core.CoreWindow" => SHELL_HOSTS.iter().any(|h| h.eq_ignore_ascii_case(exe_file)),
        _ => false,
    }
}

/// The desktop (`Progman`, `WorkerW`). Never tracked, but it does count as the foreground
/// window: clicking the desktop deactivates every app.
pub fn is_desktop(class: &str) -> bool {
    matches!(class, "Progman" | "WorkerW")
}

/// The window class DWM gives the stand-in ("ghost") it shows while a window is not
/// responding. The hung window keeps its own button, so the ghost would be a second one.
pub const GHOST_CLASS: &str = "Ghost";

/// Windows that never get a button of their own, however eligible they look: shell UI
/// ([`is_shell_ui`]), the desktop ([`is_desktop`]) and DWM's ghost of a hung window
/// ([`GHOST_CLASS`]).
pub fn is_never_an_app(class: &str, exe_file: &str) -> bool {
    is_shell_ui(class, exe_file) || is_desktop(class) || class == GHOST_CLASS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_menu_on_26300_is_shell_ui() {
        assert!(is_shell_ui("Windows.UI.Core.CoreWindow", "SearchHost.exe"));
        assert!(is_shell_ui("Windows.UI.Core.CoreWindow", "searchhost.exe"));
        assert!(is_shell_ui("Windows.UI.Core.CoreWindow", "StartMenuExperienceHost.exe"));
        assert!(is_shell_ui("Windows.UI.Core.CoreWindow", "ShellExperienceHost.exe"));
    }
    #[test]
    fn taskbars_are_shell_ui() {
        assert!(is_shell_ui("Shell_TrayWnd", "explorer.exe"));
        assert!(is_shell_ui("Shell_SecondaryTrayWnd", "explorer.exe"));
    }
    #[test]
    fn app_core_windows_and_explorer_windows_are_not_shell_ui() {
        // A Store app's own CoreWindow and a File Explorer window are apps.
        assert!(!is_shell_ui("Windows.UI.Core.CoreWindow", "CalculatorApp.exe"));
        assert!(!is_shell_ui("CabinetWClass", "explorer.exe"));
        assert!(!is_shell_ui("ApplicationFrameWindow", "ApplicationFrameHost.exe"));
    }
    #[test]
    fn desktop_classes() {
        assert!(is_desktop("Progman"));
        assert!(is_desktop("WorkerW"));
        assert!(!is_desktop("CabinetWClass"));
    }
    #[test]
    fn dwm_ghost_of_a_hung_window_is_never_an_app() {
        // DWM's stand-in for a window that stopped responding: the hung window keeps its own
        // button, so the ghost must not add a second one (its process is DWM, often unreadable).
        assert!(is_never_an_app("Ghost", ""));
        assert!(is_never_an_app("Ghost", "dwm.exe"));
        // The class match is exact: an app's own window class that merely contains the word is kept.
        assert!(!is_never_an_app("GhostWriterMainWindow", "ghostwriter.exe"));
    }
    #[test]
    fn shell_ui_and_the_desktop_are_never_apps_either() {
        assert!(is_never_an_app("Shell_TrayWnd", "explorer.exe"));
        assert!(is_never_an_app("Windows.UI.Core.CoreWindow", "SearchHost.exe"));
        assert!(is_never_an_app("Progman", "explorer.exe"));
        assert!(!is_never_an_app("Notepad", "notepad.exe"));
        assert!(!is_never_an_app("CabinetWClass", "explorer.exe"));
    }

    fn w() -> WindowInfo { WindowInfo { visible: true, cloaked: false, tool_window: false, app_window: false, has_owner: false, title_empty: false, is_ours: false } }
    #[test] fn plain_visible_window_is_eligible() { assert!(is_taskbar_eligible(&w())); }
    #[test] fn cloaked_is_not() { assert!(!is_taskbar_eligible(&WindowInfo { cloaked: true, ..w() })); }
    #[test] fn tool_window_is_not() { assert!(!is_taskbar_eligible(&WindowInfo { tool_window: true, ..w() })); }
    #[test] fn owned_without_appwindow_is_not() { assert!(!is_taskbar_eligible(&WindowInfo { has_owner: true, ..w() })); }
    #[test] fn owned_with_appwindow_is() { assert!(is_taskbar_eligible(&WindowInfo { has_owner: true, app_window: true, ..w() })); }
    #[test] fn our_windows_are_not() { assert!(!is_taskbar_eligible(&WindowInfo { is_ours: true, ..w() })); }
    #[test] fn hidden_is_not() { assert!(!is_taskbar_eligible(&WindowInfo { visible: false, ..w() })); }
    #[test] fn untitled_is_not() { assert!(!is_taskbar_eligible(&WindowInfo { title_empty: true, ..w() })); }
    #[test] fn appwindow_beats_toolwindow() { assert!(is_taskbar_eligible(&WindowInfo { tool_window: true, app_window: true, ..w() })); }
    #[test] fn cloaked_appwindow_is_not() { assert!(!is_taskbar_eligible(&WindowInfo { cloaked: true, app_window: true, ..w() })); }
}
