//! The dock window's Win32 side: keeps it off the taskbar and Alt-Tab, forwards the AppBar
//! callback, and places, shows and hides it without activating it (spec §5.1, §14).
//!
//! Never call Tauri's `show()` / `hide()` on the dock: `show()` activates it, and both make tao
//! rewrite `GWL_EXSTYLE`. tao also keeps its own `VISIBLE` flag, which these raw calls don't
//! update; any later tao call that changes a window flag (`set_focusable`, `set_resizable`,
//! `set_always_on_top` with a new value, ...) then `SW_HIDE`s the dock, so call
//! [`show_no_activate`] after one.
//!
//! Activation: `tauri.conf.json` sets `"focusable": false` on the dock, so tao applies
//! `WS_EX_NOACTIVATE` from its own flags. Don't set it raw; tao would wipe it.

use std::sync::atomic::{AtomicIsize, Ordering};

use tauri::WebviewWindow;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, ABN_POSCHANGED};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, ShowWindowAsync, GWL_EXSTYLE, HWND_TOPMOST,
    STYLESTRUCT, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, SW_SHOWNA, WM_DESTROY, WM_DPICHANGED, WM_NCDESTROY, WM_STYLECHANGING, WM_WINDOWPOSCHANGED,
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};

use super::appbar::{APPBAR, APPBAR_CALLBACK};
use super::geometry::Rect;
use super::msgwindow::{self, ShellMsg};

const SUBCLASS_ID: usize = 0x7442; // arbitrary, unique per subclass proc

static DOCK_HWND: AtomicIsize = AtomicIsize::new(0);

/// `ex` with the dock's two forced bits: `WS_EX_TOOLWINDOW` on (keeps it out of Alt-Tab) and
/// `WS_EX_APPWINDOW` off (tao leaves it set despite `skipTaskbar`).
pub fn dock_exstyle(ex: u32) -> u32 {
    (ex | WS_EX_TOOLWINDOW.0) & !WS_EX_APPWINDOW.0
}

/// Subclasses the dock window and applies [`dock_exstyle`] once. Call on the main thread
/// (the window's owner), before the dock is first shown. Returns the dock HWND.
pub fn install(window: &WebviewWindow) -> tauri::Result<HWND> {
    let hwnd = window.hwnd()?;
    DOCK_HWND.store(hwnd.0 as isize, Ordering::Release);
    unsafe {
        if !SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0).as_bool() {
            tracing::error!("dock: SetWindowSubclass failed");
        }
        // The subclass forces the bits on every later style change; this applies them now.
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, dock_exstyle(ex) as isize);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
        );
    }
    log_exstyle(hwnd, "after install");
    Ok(hwnd)
}

/// The dock HWND once [`install`] ran (null before).
pub fn hwnd() -> HWND {
    HWND(DOCK_HWND.load(Ordering::Acquire) as _)
}

/// Moves and sizes the dock to `r`, topmost, without activating it. `SWP_ASYNCWINDOWPOS`: from
/// another thread the move is queued to the dock's thread instead of blocking on it, and lands
/// after whatever that thread is doing (e.g. tao's own resize on `WM_DPICHANGED`).
pub fn place(hwnd: HWND, r: Rect) {
    let flags = SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    if let Err(e) = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), r.left, r.top, r.width(), r.height(), flags) } {
        tracing::warn!("dock: SetWindowPos({r:?}) failed: {e}");
    }
}

/// Shows the dock without activating it. Async: safe from any thread without blocking on the
/// dock's thread.
pub fn show_no_activate(hwnd: HWND) {
    let _ = unsafe { ShowWindowAsync(hwnd, SW_SHOWNA) };
}

/// Hides the dock (async, like [`show_no_activate`]).
pub fn hide(hwnd: HWND) {
    let _ = unsafe { ShowWindowAsync(hwnd, SW_HIDE) };
}

/// Logs the dock's extended style bits that matter here.
pub fn log_exstyle(hwnd: HWND, when: &str) {
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    tracing::info!(
        "dock exstyle {when}: 0x{ex:08X} TOOLWINDOW={} APPWINDOW={} NOACTIVATE={} TOPMOST={}",
        ex & WS_EX_TOOLWINDOW.0 != 0,
        ex & WS_EX_APPWINDOW.0 != 0,
        ex & WS_EX_NOACTIVATE.0 != 0,
        ex & WS_EX_TOPMOST.0 != 0,
    );
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        // tao rewrites GWL_EXSTYLE wholesale on every flag change; keep our two bits.
        WM_STYLECHANGING if wp.0 as i32 == GWL_EXSTYLE.0 => {
            // SAFETY: for WM_STYLECHANGING, lParam points to a STYLESTRUCT the system owns.
            if let Some(styles) = unsafe { (lp.0 as *mut STYLESTRUCT).as_mut() } {
                styles.styleNew = dock_exstyle(styles.styleNew);
            }
        }
        APPBAR_CALLBACK => {
            if wp.0 as u32 == ABN_POSCHANGED {
                tracing::debug!("appbar: ABN_POSCHANGED");
                msgwindow::broadcast(ShellMsg::AppBarPosChanged);
            }
            return LRESULT(0);
        }
        // tao resizes the dock to Windows' suggested rect while handling this, after Tauri's
        // ScaleFactorChanged (lib.rs) already requested a reposition. Request one more once tao
        // is done, so the last placement is always `dock_rect` for the new scale.
        WM_DPICHANGED => {
            let result = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
            super::appbar::request_reposition();
            return result;
        }
        // The glass follows the dock's position and size (it posts to its own thread).
        WM_WINDOWPOSCHANGED => super::glass::dock_moved(),
        // Give the band back while the HWND is still valid; RunEvent::Exit comes after this.
        WM_DESTROY => APPBAR.unregister(),
        WM_NCDESTROY => {
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID) };
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_exstyle_sets_toolwindow_and_clears_appwindow() {
        let tao = WS_EX_APPWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOPMOST.0;
        assert_eq!(dock_exstyle(tao), WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOPMOST.0);
        assert_eq!(dock_exstyle(dock_exstyle(tao)), dock_exstyle(tao));
    }
}
