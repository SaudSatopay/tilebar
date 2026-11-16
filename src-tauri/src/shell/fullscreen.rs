//! Fullscreen detection: while an app covers the dock's monitor the dock hides and services
//! pause (spec §5.2, §14). Driven by the foreground / location-change WinEvents that
//! `msgwindow` already forwards; no hooks of its own.

use std::sync::atomic::Ordering;

use serde::Serialize;
use tauri::AppHandle;
use ts_rs::TS;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONULL};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow, GetWindowRect};

use super::geometry::Rect;
use super::msgwindow::{self, ShellMsg};
use super::{appbar, dock_window};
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

/// Whether the foreground window is a fullscreen app on the dock's (primary) monitor.
/// `None` when there is no foreground window (a transition); the caller keeps its state.
fn foreground_is_fullscreen() -> Option<bool> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() || fg == dock_window::hwnd() {
        return None;
    }
    let (monitor, _) = appbar::primary_monitor()?;
    let mut r = RECT::default();
    unsafe { GetWindowRect(fg, &mut r) }.ok()?;
    let shell = is_shell_class(&class_name(fg));
    if is_fullscreen(r.into(), monitor, shell) {
        return Some(true);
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
            return Some(Rect::from(mi.rcMonitor) == monitor);
        }
    }
    Some(false)
}

/// Starts the watcher thread. Call after the dock is first shown, so the initial evaluation
/// is the last word on its visibility.
pub fn start(app: AppHandle, snapshots: SnapshotStore, paused: Paused) -> std::io::Result<()> {
    let rx = msgwindow::subscribe();
    std::thread::Builder::new().name("fullscreen".into()).spawn(move || {
        let emitter = ChangeEmitter::<DockState>::new(app, EVENT, snapshots);
        let mut hidden = false;
        emitter.emit(DockState { hidden_for_fullscreen: false });
        let mut evaluate = || {
            let Some(now) = foreground_is_fullscreen() else { return };
            if now == hidden {
                return;
            }
            hidden = now;
            tracing::info!("fullscreen: {}", if now { "dock hidden" } else { "dock shown" });
            let hwnd = dock_window::hwnd();
            if now {
                dock_window::hide(hwnd);
            } else {
                dock_window::show_no_activate(hwnd);
            }
            paused.0.store(now, Ordering::Release);
            emitter.emit(DockState { hidden_for_fullscreen: now });
        };
        evaluate();
        for msg in rx {
            if matches!(msg, ShellMsg::Foreground(_) | ShellMsg::LocationChange(_) | ShellMsg::DisplayChanged) {
                evaluate();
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
}
