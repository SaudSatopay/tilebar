//! Reads the taskbar-eligible top-level windows and the facts that group them (spec §5.4).
//!
//! None of these calls send messages to other windows: `GetWindowTextW` reads another
//! process's caption without `WM_GETTEXT`, and our own windows are dropped before the title is
//! read, so a hung app (or our own busy main thread) can't block the caller.
//! The AUMID reads use COM; call from a thread with COM initialized.

use std::collections::HashMap;
use std::path::Path;

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetWindow, GetWindowLongPtrW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, GA_ROOTOWNER, GWL_EXSTYLE, GW_OWNER, WS_EX_APPWINDOW,
    WS_EX_TOOLWINDOW,
};

use super::eligibility::{is_desktop, is_shell_ui, is_taskbar_eligible, WindowInfo};
use super::{prop_string, TrackedWindow};

/// File Explorer's AUMID. Its windows carry no AUMID of their own, but its pinned shortcut
/// (`File Explorer.lnk`, which has no file target) does.
pub const EXPLORER_AUMID: &str = "Microsoft.Windows.Explorer";

/// The key windows group by: the window's AUMID, else the packaged process's AUMID, else the
/// lowercase exe path (`%SystemRoot%\explorer.exe` maps to [`EXPLORER_AUMID`]).
/// `explorer` is the lowercase path of `explorer.exe`.
pub fn app_key_for(window_aumid: Option<&str>, process_aumid: Option<&str>, exe_path: Option<&str>, explorer: &str) -> Option<String> {
    let aumid = window_aumid.filter(|a| !a.is_empty()).or(process_aumid.filter(|a| !a.is_empty()));
    if let Some(a) = aumid {
        return Some(a.to_owned());
    }
    let exe = exe_path.filter(|e| !e.is_empty())?.to_lowercase();
    Some(if exe == explorer { EXPLORER_AUMID.to_owned() } else { exe })
}

/// The new tracked list: windows already tracked keep their place (with fresh facts), gone
/// ones drop out, new ones are appended in `fresh` order. Keeps the dock's unpinned apps in
/// first-seen order although `EnumWindows` reports z-order.
pub fn merge_windows(old: &[TrackedWindow], fresh: Vec<TrackedWindow>) -> Vec<TrackedWindow> {
    let mut out: Vec<TrackedWindow> =
        old.iter().filter_map(|o| fresh.iter().find(|f| f.hwnd == o.hwnd).cloned()).collect();
    out.extend(fresh.into_iter().filter(|f| !old.iter().any(|o| o.hwnd == f.hwnd)));
    out
}

/// Every taskbar-eligible window, bottom of the z-order first (so among new windows the most
/// recently active comes last).
pub fn enumerate() -> Vec<TrackedWindow> {
    unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> windows::core::BOOL {
        // SAFETY: `l` is the `&mut Vec<HWND>` passed below, alive for the whole EnumWindows call.
        unsafe { (*(l.0 as *mut Vec<HWND>)).push(h) };
        true.into()
    }
    let mut hwnds: Vec<HWND> = Vec::new();
    if let Err(e) = unsafe { EnumWindows(Some(collect), LPARAM(&mut hwnds as *mut Vec<HWND> as isize)) } {
        tracing::warn!("EnumWindows failed: {e}");
    }
    let ctx = Ctx::new();
    let mut procs = HashMap::new();
    hwnds.iter().rev().filter_map(|&h| track(h, &ctx, &mut procs)).collect()
}

/// `hwnd` as a tracked window, if it is taskbar-eligible.
pub fn probe(hwnd: isize) -> Option<TrackedWindow> {
    track(HWND(hwnd as _), &Ctx::new(), &mut HashMap::new())
}

/// Whether `hwnd` is shell UI (the Start menu, the taskbars; see [`is_shell_ui`]), which must
/// not count as the last foreground window.
pub fn is_shell_ui_window(hwnd: isize) -> bool {
    let h = HWND(hwnd as _);
    let class = class_name(h);
    // Only CoreWindows need the (dearer) process lookup.
    let exe = if class == "Windows.UI.Core.CoreWindow" {
        process_info(window_pid(h)).0.as_deref().map(file_name).unwrap_or_default()
    } else {
        String::new()
    };
    is_shell_ui(&class, &exe)
}

/// Whether `hwnd` is the desktop (`Progman` / `WorkerW`).
pub fn is_desktop_window(hwnd: isize) -> bool {
    is_desktop(&class_name(HWND(hwnd as _)))
}

/// Whether `hwnd` belongs to this process.
pub fn is_ours(hwnd: isize) -> bool {
    window_pid(HWND(hwnd as _)) == unsafe { GetCurrentProcessId() }
}

pub fn is_minimized(hwnd: isize) -> bool {
    unsafe { IsIconic(HWND(hwnd as _)) }.as_bool()
}

/// The window at the root of `hwnd`'s parent and owner chain (`GA_ROOTOWNER`): the app window
/// behind an owned dialog. 0 if `hwnd` is gone.
pub fn root_owner(hwnd: isize) -> isize {
    unsafe { GetAncestor(HWND(hwnd as _), GA_ROOTOWNER) }.0 as isize
}

/// The window's current title (empty if it has none or is gone).
pub fn window_title(hwnd: isize) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(HWND(hwnd as _), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

struct Ctx {
    our_pid: u32,
    explorer: String,
}

impl Ctx {
    fn new() -> Self {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        Ctx { our_pid: unsafe { GetCurrentProcessId() }, explorer: format!(r"{root}\explorer.exe").to_lowercase() }
    }
}

/// (exe path, package AUMID) per process id, for one enumeration.
type ProcCache = HashMap<u32, (Option<String>, Option<String>)>;

fn track(h: HWND, ctx: &Ctx, procs: &mut ProcCache) -> Option<TrackedWindow> {
    if !unsafe { IsWindowVisible(h) }.as_bool() {
        return None;
    }
    let pid = window_pid(h);
    if pid == ctx.our_pid {
        // Ours: never eligible, and our windows are not read further (no cross-thread calls).
        return None;
    }
    let ex = unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) } as u32;
    let title = window_title(h.0 as isize);
    let info = WindowInfo {
        visible: true,
        cloaked: cloaked(h),
        tool_window: ex & WS_EX_TOOLWINDOW.0 != 0,
        app_window: ex & WS_EX_APPWINDOW.0 != 0,
        has_owner: unsafe { GetWindow(h, GW_OWNER) }.is_ok_and(|o| !o.is_invalid()),
        title_empty: title.is_empty(),
        is_ours: false,
    };
    if !is_taskbar_eligible(&info) {
        return None;
    }
    let (exe_path, process_aumid) = procs.entry(pid).or_insert_with(|| process_info(pid)).clone();
    let class = class_name(h);
    let exe_file = exe_path.as_deref().map(file_name).unwrap_or_default();
    if is_shell_ui(&class, &exe_file) || is_desktop(&class) {
        return None;
    }
    let hwnd = h.0 as isize;
    let app_key = app_key_for(window_aumid(h).as_deref(), process_aumid.as_deref(), exe_path.as_deref(), &ctx.explorer)
        .unwrap_or_else(|| format!("hwnd:{hwnd:x}"));
    Some(TrackedWindow { hwnd, app_key, title, exe_path, minimized: unsafe { IsIconic(h) }.as_bool() })
}

fn window_pid(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

fn cloaked(h: HWND) -> bool {
    let mut v = 0u32;
    let ok = unsafe { DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut v as *mut u32 as _, size_of::<u32>() as u32) };
    ok.is_ok() && v != 0
}

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The window's own `System.AppUserModel.ID` (Store app frames and apps that set one per window).
fn window_aumid(h: HWND) -> Option<String> {
    let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(h) }.ok()?;
    prop_string(&store, &PKEY_AppUserModel_ID)
}

/// The process's exe path and, for packaged apps (Notepad, Terminal), its AUMID.
fn process_info(pid: u32) -> (Option<String>, Option<String>) {
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return (None, None);
    };
    let info = (exe_path(handle), package_aumid(handle));
    let _ = unsafe { CloseHandle(handle) };
    info
}

fn exe_path(handle: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

fn package_aumid(handle: HANDLE) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // Fails with APPMODEL_ERROR_NO_APPLICATION for unpackaged processes.
    let err = unsafe { GetApplicationUserModelId(handle, &mut len, Some(PWSTR(buf.as_mut_ptr()))) };
    if err.0 != 0 || len == 0 {
        return None;
    }
    // `len` counts the terminating NUL.
    let s = String::from_utf16_lossy(&buf[..(len as usize).saturating_sub(1).min(buf.len())]);
    (!s.is_empty()).then_some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXPLORER: &str = r"c:\windows\explorer.exe";

    #[test]
    fn window_aumid_wins_then_package_aumid_then_exe_path() {
        let exe = Some(r"C:\Program Files\App\App.exe");
        assert_eq!(app_key_for(Some("Win.Id"), Some("Pkg!App"), exe, EXPLORER).as_deref(), Some("Win.Id"));
        assert_eq!(app_key_for(None, Some("Pkg!App"), exe, EXPLORER).as_deref(), Some("Pkg!App"));
        assert_eq!(app_key_for(Some(""), None, exe, EXPLORER).as_deref(), Some(r"c:\program files\app\app.exe"));
        assert_eq!(app_key_for(None, None, None, EXPLORER), None);
    }

    #[test]
    fn explorer_windows_get_file_explorers_aumid() {
        assert_eq!(app_key_for(None, None, Some(r"C:\WINDOWS\explorer.exe"), EXPLORER).as_deref(), Some(EXPLORER_AUMID));
        // Any other explorer.exe is just an exe.
        assert_eq!(app_key_for(None, None, Some(r"D:\x\explorer.exe"), EXPLORER).as_deref(), Some(r"d:\x\explorer.exe"));
    }

    fn tw(hwnd: isize, title: &str) -> TrackedWindow {
        TrackedWindow { hwnd, app_key: "k".into(), title: title.into(), exe_path: None, minimized: false }
    }

    #[test]
    fn merge_keeps_first_seen_order_and_refreshes_facts() {
        let old = vec![tw(1, "a"), tw(2, "b"), tw(3, "c")];
        // z-order changed, 2 is gone, 4 and 5 are new, 3's title changed.
        let fresh = vec![tw(3, "c2"), tw(5, "e"), tw(1, "a"), tw(4, "d")];
        let merged = merge_windows(&old, fresh);
        assert_eq!(merged.iter().map(|w| w.hwnd).collect::<Vec<_>>(), vec![1, 3, 5, 4]);
        assert_eq!(merged[1].title, "c2");
    }

    /// "Ours" is decided by process, not by a known hwnd: the popover and settings windows are
    /// excluded from the apps list and the last foreground window just like the dock.
    #[test]
    fn any_top_level_window_of_this_process_is_ours() {
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetShellWindow, WINDOW_EX_STYLE, WS_OVERLAPPED,
        };
        // Hidden, so it never shows up on screen or on the real taskbar.
        let h = unsafe {
            CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("Settings"), WS_OVERLAPPED, 0, 0, 10, 10, None, None, None, None)
        }
        .expect("CreateWindowExW");
        let ours = is_ours(h.0 as isize);
        unsafe { DestroyWindow(h) }.expect("DestroyWindow");
        assert!(ours);
        // The desktop's shell window belongs to Explorer.
        let shell = unsafe { GetShellWindow() };
        if !shell.is_invalid() {
            assert!(!is_ours(shell.0 as isize));
        }
    }
}
