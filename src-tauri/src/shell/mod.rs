//! Windows shell integration: the dock window, its AppBar band and the shell message thread.

pub mod appbar;
pub mod dock_window;
pub mod geometry;
pub mod msgwindow;

use anyhow::Context;
use tauri::{App, Manager};
use windows::Win32::Foundation::RECT;

use geometry::{Edge, Rect};
use msgwindow::ShellMsg;

impl From<RECT> for Rect {
    fn from(r: RECT) -> Self {
        Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
    }
}

impl From<Rect> for RECT {
    fn from(r: Rect) -> Self {
        RECT { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
    }
}

/// Shell setup, in order: message thread, dock subclass, AppBar + first placement, then show
/// the dock without activating it.
pub fn setup(app: &App) -> anyhow::Result<()> {
    msgwindow::start()?;
    spawn_reposition_listener()?;
    let dock = app.get_webview_window("dock").context("dock window missing")?;
    let hwnd = dock_window::install(&dock)?;
    appbar::APPBAR.register(hwnd, Edge::Bottom);
    appbar::APPBAR.reposition();
    dock_window::show_no_activate(hwnd);
    Ok(())
}

/// Re-reserves and re-places the dock after taskbar or display changes. DPI changes request
/// repositions from Tauri's `ScaleFactorChanged` (`lib.rs`) and the dock subclass.
fn spawn_reposition_listener() -> std::io::Result<()> {
    let rx = msgwindow::subscribe();
    std::thread::Builder::new().name("shell-reposition".into()).spawn(move || {
        for msg in rx {
            if matches!(msg, ShellMsg::AppBarPosChanged | ShellMsg::DisplayChanged) {
                appbar::request_reposition();
            }
        }
    })?;
    Ok(())
}

/// The dock's measured content width in DIPs (CSS px); re-centers the dock window to it.
#[tauri::command]
pub fn set_dock_content_width(width: f64) {
    if !width.is_finite() || width <= 0.0 {
        tracing::warn!("set_dock_content_width: ignoring {width}");
        return;
    }
    msgwindow::run_on_msg_thread(Box::new(move || appbar::APPBAR.set_content_width(width)));
}
