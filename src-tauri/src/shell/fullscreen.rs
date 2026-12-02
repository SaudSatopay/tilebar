//! Fullscreen detection: while an app covers the dock's monitor the dock hides and services
//! pause (spec §5.2, §14). Driven by the foreground / location-change WinEvents and the
//! window-destroyed shell hook that `msgwindow` already forwards; no hooks of its own.

use std::sync::atomic::Ordering;

use serde::Serialize;
use tauri::AppHandle;
use ts_rs::TS;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONULL};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowRect, IsIconic, IsWindow, IsWindowVisible, HSHELL_WINDOWDESTROYED,
};

use super::geometry::Rect;
use super::msgwindow::{self, ShellMsg};
use super::{appbar, dock_window, glass};
use crate::emit::{ChangeEmitter, SnapshotStore};
use crate::services::Paused;

const EVENT: &str = "dock:state";

/// Payload of `dock:state`.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct DockState {
    pub hidden_for_fullscreen: bool,
}

/// Whether `window` is a fullscreen cover of `monitor`: it reaches every monitor edge (overscan
/// allowed) and is not the desktop or the shell. A window on another monitor, or a maximized
/// one stopping at the work area, does not cover it.
pub fn is_fullscreen(window: Rect, monitor: Rect, is_desktop_or_shell: bool) -> bool {
    !is_desktop_or_shell
        && window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

/// Window classes of the desktop and the shell, which cover the monitor without being an app.
fn is_shell_class(class: &str) -> bool {
    matches!(class, "Progman" | "WorkerW" | "Shell_TrayWnd")
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Facts about the foreground window that the transition needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Foreground {
    hwnd: isize,
    fullscreen: bool,
}

/// The next fullscreen window to remember (`Some` = dock hidden for it).
/// - `current`: the window that hid the dock, if hidden.
/// - `current_still_fullscreen`: whether that window still exists, is visible, not minimized and
///   covers the primary monitor. While true the dock stays hidden whatever has focus, so
///   clicking a window on another monitor doesn't pop the dock over the video.
/// - `fg`: the foreground window, `None` for none or the dock itself (a transition: keep state).
fn next_fs_window(current: Option<isize>, current_still_fullscreen: bool, fg: Option<Foreground>) -> Option<isize> {
    if current.is_some() && current_still_fullscreen {
        return current;
    }
    match fg {
        None => current,
        Some(f) if f.fullscreen => Some(f.hwnd),
        Some(_) => None,
    }
}

/// Whether the remembered fullscreen window `current` still keeps the dock hidden, given
/// `still_fullscreen` (see [`still_fullscreen`]). `destroyed` is a window the shell just reported
/// destroyed: if it is `current` it no longer counts, even while `IsWindow` can still see it
/// (the shell hook may arrive first).
fn holds_dock_hidden(current: Option<isize>, destroyed: Option<isize>, still_fullscreen: impl Fn(isize) -> bool) -> bool {
    current.is_some_and(|w| destroyed != Some(w) && still_fullscreen(w))
}

/// Whether `hwnd` is a live, visible, non-minimized fullscreen cover of the primary monitor.
fn still_fullscreen(hwnd: isize) -> bool {
    let h = HWND(hwnd as _);
    unsafe {
        if !IsWindow(Some(h)).as_bool() || !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return false;
        }
    }
    let Some((monitor, _)) = appbar::primary_monitor() else { return false };
    let mut r = RECT::default();
    if unsafe { GetWindowRect(h, &mut r) }.is_err() {
        return false;
    }
    is_fullscreen(r.into(), monitor, is_shell_class(&class_name(h)))
}

/// The foreground window and whether it is a fullscreen app on the dock's (primary) monitor.
/// `None` when there is no foreground window or it is the dock (a transition).
fn foreground() -> Option<Foreground> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() || fg == dock_window::hwnd() {
        return None;
    }
    let (monitor, _) = appbar::primary_monitor()?;
    let mut r = RECT::default();
    unsafe { GetWindowRect(fg, &mut r) }.ok()?;
    let shell = is_shell_class(&class_name(fg));
    let mk = |fullscreen| Some(Foreground { hwnd: fg.0 as isize, fullscreen });
    if is_fullscreen(r.into(), monitor, shell) {
        return mk(true);
    }
    // Exclusive-mode D3D and presentations don't always cover the monitor as a window; the
    // notification state is global, so also require the foreground window to sit on the dock's
    // monitor.
    let exclusive = matches!(
        unsafe { SHQueryUserNotificationState() },
        Ok(QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
    );
    if exclusive && !shell {
        let on_primary = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONULL) };
        let mut mi = windows::Win32::Graphics::Gdi::MONITORINFO {
            cbSize: size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32,
            ..Default::default()
        };
        if !on_primary.is_invalid()
            && unsafe { windows::Win32::Graphics::Gdi::GetMonitorInfoW(on_primary, &mut mi) }.as_bool()
        {
            return mk(Rect::from(mi.rcMonitor) == monitor);
        }
    }
    mk(false)
}

/// Starts the watcher thread. Call after the dock is first shown, so the initial evaluation
/// is the last word on its visibility.
pub fn start(app: AppHandle, snapshots: SnapshotStore, paused: Paused) -> std::io::Result<()> {
    let rx = msgwindow::subscribe();
    std::thread::Builder::new().name("fullscreen".into()).spawn(move || {
        let emitter = ChangeEmitter::<DockState>::new(app, EVENT, snapshots);
        // The window that hid the dock; `Some` while hidden.
        let mut fs_window: Option<isize> = None;
        emitter.emit(DockState { hidden_for_fullscreen: false });
        // `destroyed`: a window the shell reported destroyed; only the remembered one matters.
        let mut evaluate = |destroyed: Option<isize>| {
            if destroyed.is_some() && destroyed != fs_window {
                return;
            }
            let still = holds_dock_hidden(fs_window, destroyed, still_fullscreen);
            let next = next_fs_window(fs_window, still, foreground());
            let (was, now) = (fs_window.is_some(), next.is_some());
            fs_window = next;
            if was == now {
                return;
            }
            tracing::info!("fullscreen: {}", if now { "dock hidden" } else { "dock shown" });
            let hwnd = dock_window::hwnd();
            if now {
                dock_window::hide(hwnd);
            } else {
                dock_window::show_no_activate(hwnd);
            }
            paused.0.store(now, Ordering::Release);
            // The capture session may keep fullscreen apps from independent flip: close it.
            glass::set_dock_hidden(now);
            emitter.emit(DockState { hidden_for_fullscreen: now });
        };
        evaluate(None);
        for msg in rx {
            match msg {
                ShellMsg::Foreground(_) | ShellMsg::LocationChange(_) | ShellMsg::DisplayChanged => evaluate(None),
                // Closing the fullscreen window while a window on another monitor has focus
                // changes no foreground, so this is the only event that brings the dock back.
                ShellMsg::ShellHook(HSHELL_WINDOWDESTROYED, hwnd) => evaluate(Some(hwnd)),
                _ => {}
            }
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: Rect = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
    #[test] fn exact_cover_is_fullscreen() { assert!(is_fullscreen(M, M, false)); }
    #[test] fn overscan_is_fullscreen() { assert!(is_fullscreen(Rect { left: -8, top: -8, right: 1928, bottom: 1088 }, M, false)); }
    #[test] fn maximized_window_is_not() { assert!(!is_fullscreen(Rect { left: 0, top: 0, right: 1920, bottom: 1014 }, M, false)); }
    #[test] fn desktop_is_never_fullscreen() { assert!(!is_fullscreen(M, M, true)); }
    #[test] fn fullscreen_on_other_monitor_is_not() { assert!(!is_fullscreen(Rect { left: 1920, top: 0, right: 3840, bottom: 1080 }, M, false)); }

    const FS: isize = 100;
    const OTHER: isize = 200;
    fn fg(hwnd: isize, fullscreen: bool) -> Option<Foreground> { Some(Foreground { hwnd, fullscreen }) }

    #[test] fn fullscreen_foreground_hides() { assert_eq!(next_fs_window(None, false, fg(FS, true)), Some(FS)); }
    #[test] fn normal_foreground_stays_shown() { assert_eq!(next_fs_window(None, false, fg(OTHER, false)), None); }
    #[test]
    fn focus_moving_to_second_monitor_keeps_dock_hidden() {
        assert_eq!(next_fs_window(Some(FS), true, fg(OTHER, false)), Some(FS));
    }
    #[test]
    fn destroyed_or_minimized_fullscreen_window_shows_dock() {
        assert_eq!(next_fs_window(Some(FS), false, fg(OTHER, false)), None);
    }
    #[test]
    fn another_fullscreen_window_takes_over_when_the_first_is_gone() {
        assert_eq!(next_fs_window(Some(FS), false, fg(OTHER, true)), Some(OTHER));
    }
    #[test]
    fn destroyed_fullscreen_window_releases_the_dock_while_another_monitor_has_focus() {
        // The shell reports FS destroyed; IsWindow may still see it (probe says "still fullscreen").
        let still = holds_dock_hidden(Some(FS), Some(FS), |_| true);
        assert!(!still);
        assert_eq!(next_fs_window(Some(FS), still, fg(OTHER, false)), None);
    }
    #[test]
    fn other_destroyed_windows_do_not_release_it() {
        assert!(holds_dock_hidden(Some(FS), Some(OTHER), |_| true));
        assert!(holds_dock_hidden(Some(FS), None, |w| w == FS));
        assert!(!holds_dock_hidden(Some(FS), None, |_| false));
        assert!(!holds_dock_hidden(None, None, |_| true));
    }
    #[test]
    fn null_or_dock_foreground_keeps_state() {
        assert_eq!(next_fs_window(Some(FS), true, None), Some(FS));
        assert_eq!(next_fs_window(Some(FS), false, None), Some(FS));
        assert_eq!(next_fs_window(None, false, None), None);
    }
}
