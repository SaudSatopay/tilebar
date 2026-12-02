//! Windows shell integration: the dock window, its AppBar band, the shell message thread, and
//! hiding the Windows taskbar safely.

pub mod appbar;
pub mod dock_window;
pub mod fullscreen;
pub mod geometry;
pub mod glass;
pub mod idle;
pub mod keys;
pub mod locale;
pub mod minanim;
pub mod ms_settings;
pub mod msgwindow;
pub mod startup_timing;
pub mod taskbar;
pub mod thumbs;
pub mod tray;
pub mod watchdog;

use std::sync::{Mutex, PoisonError};

use anyhow::Context;
use tauri::{App, AppHandle, Manager};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{LPARAM, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, SC_TASKLIST, WM_SYSCOMMAND};

use crate::appearance;
use crate::config::{self, Config, DockEdge};
use geometry::{metrics, Edge, Rect};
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

impl From<DockEdge> for Edge {
    fn from(edge: DockEdge) -> Self {
        match edge {
            DockEdge::Bottom => Edge::Bottom,
            DockEdge::Top => Edge::Top,
        }
    }
}

/// Shell setup, in order: message thread (with the synchronous end-session restore), dock
/// subclass, taskbar hide (crash recovery, watchdog, saved state first), AppBar + first
/// placement, then show the dock without activating it.
pub fn setup(app: &App) -> anyhow::Result<()> {
    msgwindow::start()?;
    // Runs inside WM_ENDSESSION, before Windows may end the process.
    msgwindow::set_end_session_handler(taskbar::emergency_restore);
    spawn_shell_listener()?;
    // Before the config is read, so a change in between is applied (twice at worst).
    spawn_appearance_listener()?;
    let dock = app.get_webview_window("dock").context("dock window missing")?;
    let hwnd = dock_window::install(&dock)?;
    hide_taskbar(app);
    let (edge, dock_metrics, factor) = {
        let state = app.state::<Mutex<Config>>();
        let cfg = state.lock().unwrap_or_else(PoisonError::into_inner);
        (Edge::from(cfg.edge), metrics(cfg.size, cfg.shape), appearance::size_factor(cfg.size))
    };
    appbar::APPBAR.set_placement(edge, dock_metrics, factor); // not registered yet: only recorded
    appbar::APPBAR.register(hwnd, edge);
    appbar::APPBAR.reposition();
    dock_window::show_no_activate(hwnd);
    startup_timing::log_dock_shown();
    // After the show above, so its first evaluation decides the dock's visibility.
    fullscreen::start(
        app.handle().clone(),
        app.state::<crate::emit::SnapshotStore>().inner().clone(),
        app.state::<crate::services::Paused>().inner().clone(),
    )?;
    // After the dock is shown: the v1 CSS tint covers the ~0.5 s until the first glass frame.
    glass::setup(app.handle());
    Ok(())
}

/// Hides the taskbar per the config. A failure leaves the taskbar visible and the dock running.
fn hide_taskbar(app: &App) {
    let state = app.state::<Mutex<Config>>();
    let mut cfg = state.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(e) = taskbar::startup(&mut cfg, &config::data_dir()) {
        tracing::error!("taskbar left visible: {e:#}");
    }
}

/// Re-reserves and re-places the dock after taskbar or display changes, and re-registers and
/// re-hides after an Explorer restart. DPI changes request repositions from Tauri's
/// `ScaleFactorChanged` (`lib.rs`) and the dock subclass.
fn spawn_shell_listener() -> std::io::Result<()> {
    let rx = msgwindow::subscribe();
    std::thread::Builder::new().name("shell-listener".into()).spawn(move || {
        for msg in rx {
            match msg {
                ShellMsg::AppBarPosChanged | ShellMsg::DisplayChanged => appbar::request_reposition(),
                ShellMsg::TaskbarCreated => msgwindow::run_on_msg_thread(Box::new(on_taskbar_created)),
                _ => {}
            }
        }
    })?;
    Ok(())
}

/// Follows the appearance live (v2 spec §5.4, §5.5): a change of edge, size or shape is applied
/// on the msgwindow thread (like every AppBar call), which re-registers or repositions. Nothing
/// polls: the thread sleeps on the subscription.
fn spawn_appearance_listener() -> std::io::Result<()> {
    let rx = appearance::subscribe();
    std::thread::Builder::new().name("appearance-listener".into()).spawn(move || {
        while let Ok(mut latest) = rx.recv() {
            // Only the newest placement matters when several changes queued up.
            while let Ok(next) = rx.try_recv() {
                latest = next;
            }
            let edge = Edge::from(latest.edge);
            let dock_metrics = metrics(latest.size, latest.shape);
            let factor = latest.size_factor;
            msgwindow::run_on_msg_thread(Box::new(move || {
                let before = appbar::APPBAR.size_factor();
                // Re-places the dock itself; the glass follows the window (`WM_WINDOWPOSCHANGED`).
                appbar::APPBAR.set_placement(edge, dock_metrics, factor);
                if let Some(msg) = after_size_factor_change(before, appbar::APPBAR.size_factor()) {
                    msgwindow::broadcast(msg);
                }
            }));
        }
    })?;
    Ok(())
}

/// What a placement that took the dock's zoom from `before` to `after` broadcasts: only
/// [`ShellMsg::IconSizeChanged`] (the apps re-extract their icons at the new pixel size), never
/// `DisplayChanged`, which would rebuild the glass's device (a tint blink) and re-enumerate every
/// window (final review m-2).
pub(crate) fn after_size_factor_change(before: f64, after: f64) -> Option<ShellMsg> {
    (before != after).then_some(ShellMsg::IconSizeChanged)
}

/// A new Explorer has no AppBars, has dropped auto-hide, and has new tray windows. The AppBar
/// comes back on the current edge, not the bottom.
fn on_taskbar_created() {
    tracing::info!("TaskbarCreated: Explorer restarted");
    appbar::APPBAR.reregister_current();
    if let Some(mode) = taskbar::hidden_mode() {
        taskbar::rehide(mode);
    }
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

/// Docks the dock on `edge` (the end of a drag, or Settings' Position): saves it, then publishes
/// the appearance, which the shell follows.
#[tauri::command(async)]
pub fn set_edge(app: AppHandle, edge: DockEdge) -> Result<(), String> {
    {
        let state = app.state::<Mutex<Config>>();
        let mut cfg = state.lock().unwrap_or_else(PoisonError::into_inner);
        if cfg.edge != edge {
            let previous = std::mem::replace(&mut cfg.edge, edge);
            if let Err(e) = cfg.save(&config::data_dir()) {
                cfg.edge = previous;
                return Err(format!("saving the edge: {e:#}"));
            }
        }
    }
    appearance::publish(&app);
    Ok(())
}

/// While the dock is dragged: moves the dock window `dy` DIPs (CSS px, down when positive) from
/// where it is placed, without touching the AppBar band. 0 puts it back.
#[tauri::command]
pub fn set_dock_drag_offset(dy: f64) {
    if !dy.is_finite() {
        tracing::warn!("set_dock_drag_offset: ignoring {dy}");
        return;
    }
    msgwindow::run_on_msg_thread(Box::new(move || appbar::APPBAR.set_drag_offset(dy)));
}

/// The Start button: toggles the Start menu with `SC_TASKLIST` posted to the (hidden) taskbar
/// (spec §14). Only if that can't be sent, it taps the Windows key instead.
#[tauri::command]
pub fn start_menu() {
    let tray = unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) }.ok().filter(|h| !h.is_invalid());
    let posted = tray.is_some_and(|tray| {
        unsafe { PostMessageW(Some(tray), WM_SYSCOMMAND, WPARAM(SC_TASKLIST as usize), LPARAM(0)) }.is_ok()
    });
    if !posted {
        tracing::warn!("start_menu: no Shell_TrayWnd to post SC_TASKLIST to; pressing the Windows key");
        keys::press_win();
    }
}

/// Restores the Windows taskbar and quits (`taskbar::quit_and_restore`).
#[tauri::command]
pub fn quit_and_restore(app: AppHandle) {
    taskbar::quit_and_restore(&app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_edge_maps_to_the_shell_edge() {
        assert_eq!(Edge::from(DockEdge::Bottom), Edge::Bottom);
        assert_eq!(Edge::from(DockEdge::Top), Edge::Top);
    }
}
