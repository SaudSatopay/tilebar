//! The popover window: one pre-created, hidden, focusable window reused for every widget popover
//! (spec §5.1).
//!
//! A tile asks for it with [`show_popover`]; Rust works out where it goes (centered above the
//! tile, inside the work area) and tells the popover webview which widget to render
//! (`popover:show`). The webview then reports its content size ([`set_popover_content_size`]);
//! Rust sizes the window to it, re-anchors it, and shows + focuses it on the first report, so the
//! popover never flashes stale or mis-sized content. It hides on focus loss, on Esc (frontend), on
//! a second click on the same tile, or on [`hide_popover`].
//!
//! Unlike the dock, the popover is a normal focusable window: Tauri's `show()` / `hide()` /
//! `set_focus()` are right here, and holding focus is what lets it close on an outside click.
//! Like the dock it is a tool window, kept out of Alt+Tab by a subclass ([`popover_exstyle`]).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tauri::{App, AppHandle, Emitter, Manager, WebviewWindow, WindowEvent};
use ts_rs::TS;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, STYLESTRUCT, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WM_NCDESTROY, WM_STYLECHANGING,
};

use crate::apps;
use crate::emit::SnapshotStore;
use crate::services::Service;
use crate::services::claude::{ClaudeService, RefreshReason};
use crate::shell::dock_window;
use crate::shell::geometry::{Edge, Rect};

const LABEL: &str = "popover";
/// The popover's subclass id; arbitrary, unique per subclass proc (the dock's is 0x7442).
const SUBCLASS_ID: usize = 0x7443;
const SHOW_EVENT: &str = "popover:show";
/// Gap between the tile and the popover, also its minimum margin from the work-area edges (DIPs).
const GAP_DIP: f64 = 8.0;

/// A tile's rect in dock-window logical (CSS) px, as `getBoundingClientRect()` reports it.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, TS)]
#[ts(export)]
pub struct AnchorRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Payload of `popover:show`: the widget whose `Popover` the popover window renders.
#[derive(Serialize, Clone, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct PopoverShow {
    pub widget: String,
}

/// The popover's current widget and placement inputs; `None` while hidden.
struct Current {
    widget: String,
    /// The tile, in screen px.
    anchor: Rect,
    /// Work area of the tile's monitor.
    work: Rect,
    scale: f64,
    /// Waiting for the webview's first content size before showing.
    pending: bool,
}

static CURRENT: Mutex<Option<Current>> = Mutex::new(None);

/// Never held across a Tauri or Win32 call: focus changes run window-event handlers that lock it.
fn current() -> MutexGuard<'static, Option<Current>> {
    CURRENT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Top-left corner (screen px) for a `size` popover, centered on `anchor_screen` with `gap`
/// between them, kept `gap` inside `monitor`'s left and right edges:
/// - `Bottom` dock: above the anchor, `gap` inside the top edge and inside the bottom.
/// - `Top` dock: below the anchor, inside the top edge and `gap` inside the bottom.
///
/// A popover wider (taller) than the space pins to the left (top) side.
pub fn popover_position(anchor_screen: Rect, size: (i32, i32), monitor: Rect, gap: i32, edge: Edge) -> (i32, i32) {
    let (w, h) = size;
    let center = anchor_screen.left + anchor_screen.width() / 2;
    let x = (center - w / 2).min(monitor.right - gap - w).max(monitor.left + gap);
    let y = match edge {
        Edge::Bottom => (anchor_screen.top - gap - h).min(monitor.bottom - h).max(monitor.top + gap),
        Edge::Top => (anchor_screen.bottom + gap).min(monitor.bottom - gap - h).max(monitor.top),
    };
    (x, y)
}

/// `anchor` (dock-window logical px) in screen px, for a dock client area at physical `origin`.
pub fn anchor_to_screen(anchor: AnchorRect, origin: (i32, i32), scale: f64) -> Rect {
    let px = |v: f64| (v * scale).round() as i32;
    Rect {
        left: origin.0 + px(anchor.x),
        top: origin.1 + px(anchor.y),
        right: origin.0 + px(anchor.x + anchor.width),
        bottom: origin.1 + px(anchor.y + anchor.height),
    }
}

/// How long after the popover hid on focus loss a click on the same widget's tile still counts as
/// the click that closed it. While the popover has focus our process owns the foreground, so a
/// press on the dock activates the dock (its WebView2 takes focus on the press) and the popover
/// hides on that press, before the tile's click arrives to toggle it.
const BLUR_TOGGLE_WINDOW: Duration = Duration::from_millis(500);

/// The widget whose popover last hid on focus loss, and when.
static LAST_BLUR: Mutex<LastBlur> = Mutex::new(LastBlur(None));

fn last_blur() -> MutexGuard<'static, LastBlur> {
    LAST_BLUR.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a click on `widget`'s tile should leave the popover closed: `last_blur` (the widget
/// that last hid on focus loss, and how long ago) says this click's own press just closed it.
pub fn closed_by_this_click(last_blur: Option<(&str, Duration)>, widget: &str) -> bool {
    matches!(last_blur, Some((w, ago)) if w == widget && ago <= BLUR_TOGGLE_WINDOW)
}

/// The popover's last hide on focus loss: which widget, and when ([`BLUR_TOGGLE_WINDOW`]).
#[derive(Default)]
struct LastBlur(Option<(String, Instant)>);

impl LastBlur {
    /// The popover showing `widget` hid on focus loss at `at`.
    fn record(&mut self, widget: String, at: Instant) {
        self.0 = Some((widget, at));
    }

    /// The popover was hidden by command (`hide_popover`: Esc, or a press on a tile without a
    /// popover, which also takes its focus): no click that follows is the one that closed it.
    fn forget(&mut self) {
        self.0 = None;
    }

    /// Whether a click on `widget`'s tile at `now` is the one whose press just closed the popover
    /// ([`closed_by_this_click`]). Consumes the record.
    fn closes(&mut self, widget: &str, now: Instant) -> bool {
        let last = self.0.take();
        closed_by_this_click(last.as_ref().map(|(w, at)| (w.as_str(), now.saturating_duration_since(*at))), widget)
    }
}

/// Whether the foreground window `fg` is the dock (`dock`: its HWND, 0 when unknown). No
/// foreground window (0) is never the dock.
pub fn is_dock(fg: isize, dock: isize) -> bool {
    dock != 0 && fg == dock
}

/// The popover's extended style: tao's, with the dock's Alt+Tab bits
/// ([`dock_window::dock_exstyle`]): `WS_EX_TOOLWINDOW` on, `WS_EX_APPWINDOW` off (tao sets it
/// despite `skipTaskbar`). No `WS_EX_NOACTIVATE`: a tool window still activates and takes focus,
/// which blur-to-close needs.
pub fn popover_exstyle(ex: u32) -> u32 {
    dock_window::dock_exstyle(ex)
}

/// Subclasses the popover and applies [`popover_exstyle`] now; the subclass re-applies it
/// whenever tao rewrites `GWL_EXSTYLE` (it does on every `show()` / `hide()`). Call on the main
/// thread, which owns the window. The hover preview window uses it too.
pub(crate) fn keep_out_of_alt_tab(popover: &WebviewWindow) -> tauri::Result<()> {
    let hwnd = popover.hwnd()?;
    unsafe {
        if !SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0).as_bool() {
            tracing::error!("popover: SetWindowSubclass failed; it may show in Alt+Tab");
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, popover_exstyle(ex) as isize);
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
    Ok(())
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
        WM_STYLECHANGING if wp.0 as i32 == GWL_EXSTYLE.0 => {
            // SAFETY: for WM_STYLECHANGING, lParam points to a STYLESTRUCT the system owns.
            if let Some(styles) = unsafe { (lp.0 as *mut STYLESTRUCT).as_mut() } {
                styles.styleNew = popover_exstyle(styles.styleNew);
            }
        }
        WM_NCDESTROY => {
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID) };
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

/// Logical size to whole physical px, rounded up so the content never clips.
fn physical_size(width: f64, height: f64, scale: f64) -> (i32, i32) {
    ((width * scale).ceil() as i32, (height * scale).ceil() as i32)
}

/// Work area of the monitor nearest to `p`.
pub(crate) fn work_area_at(p: (i32, i32)) -> Option<Rect> {
    unsafe {
        let mon = MonitorFromPoint(POINT { x: p.0, y: p.1 }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(mon, &mut mi).as_bool().then(|| mi.rcWork.into())
    }
}

fn window(app: &AppHandle) -> anyhow::Result<WebviewWindow> {
    app.get_webview_window(LABEL).context("popover window missing")
}

/// Hides the popover when it loses focus (an outside click, Alt+Tab, another app opening).
/// Tauri synthesizes `Focused` from the WebView2 controller's focus, so focus moving into the
/// popover's own webview doesn't count as a loss. Without the window the dock runs on, popover-less.
///
/// A press on the dock is a focus loss too ([`BLUR_TOGGLE_WINDOW`]); it is remembered so the
/// tile's click that follows doesn't reopen the popover.
///
/// Runs on the main thread (Tauri's setup), so it also installs [`keep_out_of_alt_tab`].
pub fn setup(app: &App) {
    let popover = match window(app.handle()) {
        Ok(w) => w,
        Err(e) => {
            tracing::error!("{e:#}");
            return;
        }
    };
    if let Err(e) = keep_out_of_alt_tab(&popover) {
        tracing::error!("popover: no HWND to keep out of Alt+Tab: {e}");
    }
    let handle = app.handle().clone();
    popover.on_window_event(move |event| {
        if let WindowEvent::Focused(false) = event {
            if let Some(widget) = hide(&handle) {
                last_blur().record(widget, Instant::now());
            }
        }
    });
}

/// Opens the popover for `widget` above `anchor` (the tile, in dock-window logical px), or hides
/// it when it is already showing that widget (a second click on the tile closes it). While a
/// different widget's popover is visible it stays up and re-anchors on the next size report.
#[tauri::command]
pub fn show_popover(app: AppHandle, widget: String, anchor: AnchorRect) {
    if let Err(e) = show(&app, widget, anchor) {
        tracing::warn!("show_popover: {e:#}");
    }
}

fn show(app: &AppHandle, widget: String, anchor: AnchorRect) -> anyhow::Result<()> {
    if last_blur().closes(&widget, Instant::now()) {
        return Ok(());
    }
    let visible = match current().as_ref() {
        Some(c) if c.widget == widget && !c.pending => None,
        Some(c) if c.pending => {
            // The webview never reported a size for it: a Popover that rendered nothing, threw, or
            // a webview that isn't running.
            tracing::warn!("popover: showing {widget} replaces {}, which never reported its size", c.widget);
            Some(false)
        }
        c => Some(c.is_some()),
    };
    let Some(visible) = visible else {
        hide(app);
        return Ok(());
    };
    let dock = app.get_webview_window("dock").context("dock window missing")?;
    let origin = dock.inner_position()?;
    let scale = dock.scale_factor()?;
    let anchor = anchor_to_screen(anchor, (origin.x, origin.y), scale);
    let center = (anchor.left + anchor.width() / 2, anchor.top + anchor.height() / 2);
    let work = work_area_at(center).context("no monitor at the anchor")?;
    *current() = Some(Current { widget: widget.clone(), anchor, work, scale, pending: !visible });

    refresh_on_open(app, &widget);
    let payload = PopoverShow { widget };
    // The snapshot covers a popover webview that (re)loads after this emit.
    app.state::<SnapshotStore>().set(SHOW_EVENT, serde_json::to_value(&payload)?);
    app.emit_to(LABEL, SHOW_EVENT, &payload)?;
    Ok(())
}

/// Spec §5.5: the Claude popover polls usage on open. The service debounces it (no poll when
/// the last success is under a minute old) and only queues it here, so nothing waits.
fn refresh_on_open(app: &AppHandle, widget: &str) {
    if let Some(claude) = app.try_state::<Arc<ClaudeService>>()
        && claude.widget_id() == widget
    {
        claude.refresh(RefreshReason::PopoverOpen);
    }
}

/// The popover's rendered content size for `widget`, in CSS px. Sizes the window to it, centered
/// above the anchor, and shows + focuses it if it was waiting for this. Reports for a widget the
/// popover isn't showing (stale, or after a hide) are ignored.
#[tauri::command]
pub fn set_popover_content_size(app: AppHandle, widget: String, width: f64, height: f64) {
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        tracing::warn!("set_popover_content_size: ignoring {width}x{height}");
        return;
    }
    let (rect, first) = {
        let mut cur = current();
        let Some(c) = cur.as_mut().filter(|c| c.widget == widget) else { return };
        let size = physical_size(width, height, c.scale);
        let gap = (GAP_DIP * c.scale).round() as i32;
        // The dock is placed at the bottom until the shell follows the configured edge.
        let (x, y) = popover_position(c.anchor, size, c.work, gap, Edge::Bottom);
        let first = std::mem::replace(&mut c.pending, false);
        (Rect { left: x, top: y, right: x + size.0, bottom: y + size.1 }, first)
    };
    let Ok(popover) = window(&app) else { return };
    match popover.hwnd() {
        // One call for position and size, so the window never shows at one without the other.
        Ok(hwnd) => {
            let flags = SWP_NOZORDER | SWP_NOACTIVATE;
            if let Err(e) = unsafe { SetWindowPos(hwnd, None, rect.left, rect.top, rect.width(), rect.height(), flags) } {
                tracing::warn!("popover: SetWindowPos({rect:?}) failed: {e}");
            }
        }
        Err(e) => tracing::warn!("popover: no HWND: {e}"),
    }
    if first {
        if let Err(e) = popover.show().and_then(|()| popover.set_focus()) {
            tracing::warn!("popover: show failed: {e}");
        }
    }
}

/// Hides the popover. A no-op when it is already hidden.
///
/// A press on a tile without a popover takes the popover's focus too, so its focus-loss hide may
/// already have recorded a blur; forget it, or a click on the popover's tile within
/// [`BLUR_TOGGLE_WINDOW`] would be swallowed instead of reopening it.
#[tauri::command]
pub fn hide_popover(app: AppHandle) {
    last_blur().forget();
    hide(&app);
}

/// Hides the popover; returns the widget it was showing, or `None` if it was already hidden.
///
/// A press on the dock while the popover had focus left the dock as the foreground window
/// ([`BLUR_TOGGLE_WINDOW`]), whichever path hides it (focus loss, the dock's `hide_popover`, a
/// toggle): then the foreground goes back to the app that had it, as after a dock menu.
fn hide(app: &AppHandle) -> Option<String> {
    let widget = current().take()?.widget;
    if let Ok(popover) = window(app) {
        if let Err(e) = popover.hide() {
            tracing::warn!("popover: hide failed: {e}");
        }
    }
    let dock = dock_window::hwnd().0 as isize;
    apps::actions::hand_back_foreground(app, move |fg| is_dock(fg, dock));
    Some(widget)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FHD: Rect = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
    fn anchor(left: i32, right: i32) -> Rect {
        Rect { left, top: 1014, right, bottom: 1062 }
    }

    #[test]
    fn centered_above_the_anchor() {
        assert_eq!(popover_position(anchor(900, 952), (320, 200), FHD, 8, Edge::Bottom), (766, 806));
    }
    #[test]
    fn clamped_to_the_left_edge_plus_gap() {
        assert_eq!(popover_position(anchor(100, 152), (320, 200), FHD, 8, Edge::Bottom), (8, 806));
    }
    #[test]
    fn clamped_to_the_right_edge_minus_gap() {
        assert_eq!(popover_position(anchor(1880, 1910), (320, 200), FHD, 8, Edge::Bottom), (1592, 806));
    }
    #[test]
    fn too_tall_for_the_space_above_pins_to_the_top_margin() {
        assert_eq!(popover_position(anchor(900, 952), (320, 1100), FHD, 8, Edge::Bottom).1, 8);
    }
    #[test]
    fn stays_inside_the_work_area_bottom() {
        // A work area that ends above the anchor (the AppBar band): the popover never dips into it.
        let work = Rect { bottom: 1000, ..FHD };
        assert_eq!(popover_position(anchor(900, 952), (320, 200), work, 8, Edge::Bottom), (766, 800));
    }
    const TOP_ANCHOR: Rect = Rect { left: 900, top: 6, right: 952, bottom: 54 };
    #[test]
    fn popover_opens_below_for_top_edge() {
        assert_eq!(popover_position(TOP_ANCHOR, (300, 200), FHD, 8, Edge::Top), (776, 62));
    }
    #[test]
    fn below_a_top_dock_it_stays_inside_the_work_area() {
        // Too tall for the space below: lifted to stay `gap` above the bottom...
        assert_eq!(popover_position(TOP_ANCHOR, (300, 1050), FHD, 8, Edge::Top).1, 22);
        // ...but never into the band above the work area: taller still pins to its top.
        let work = Rect { top: 60, ..FHD };
        assert_eq!(popover_position(TOP_ANCHOR, (300, 1100), work, 8, Edge::Top).1, 60);
    }

    #[test]
    fn anchor_converts_logical_to_screen_px() {
        let a = AnchorRect { x: 400.0, y: 3.0, width: 54.0, height: 54.0 };
        assert_eq!(anchor_to_screen(a, (460, 1014), 1.0), Rect { left: 860, top: 1017, right: 914, bottom: 1071 });
        assert_eq!(anchor_to_screen(a, (210, 981), 1.5), Rect { left: 810, top: 986, right: 891, bottom: 1067 });
    }
    #[test]
    fn the_popover_stays_out_of_alt_tab_but_can_take_focus() {
        use windows::Win32::UI::WindowsAndMessaging::{WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST};
        // Task L 12.12: tao gave the popover 0x00040118 (WS_EX_APPWINDOW, no tool window, no
        // owner), so Windows listed it in Alt+Tab while it was open.
        let tao = 0x0004_0118;
        let ex = popover_exstyle(tao);
        assert_ne!(ex & WS_EX_TOOLWINDOW.0, 0, "a tool window is never in Alt+Tab");
        assert_eq!(ex & WS_EX_APPWINDOW.0, 0, "WS_EX_APPWINDOW would put it back");
        assert_eq!(ex & WS_EX_NOACTIVATE.0, 0, "it takes focus, to close on blur");
        assert_ne!(ex & WS_EX_TOPMOST.0, 0, "tao's other bits stay");
        assert_eq!(popover_exstyle(ex), ex);
    }
    #[test]
    fn a_click_right_after_its_own_press_hid_the_popover_closes_it() {
        // Pressing the tile hid the popover on focus loss; the click that follows must not reopen it.
        let ms = Duration::from_millis;
        assert!(closed_by_this_click(Some(("now-playing", ms(120))), "now-playing"));
        assert!(closed_by_this_click(Some(("now-playing", ms(500))), "now-playing"));
        // A later click, or a click on another popover tile (a switch), opens it.
        assert!(!closed_by_this_click(Some(("now-playing", ms(501))), "now-playing"));
        assert!(!closed_by_this_click(Some(("now-playing", ms(120))), "screen-time"));
        assert!(!closed_by_this_click(None, "now-playing"));
    }
    // Task 17c F4.
    #[test]
    fn a_hide_by_command_forgets_the_blur_so_a_quick_click_reopens() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        // Focus loss alone (a press on the popover's own tile): its click is the closing click.
        let mut blur = LastBlur::default();
        blur.record("now-playing".into(), t0);
        assert!(blur.closes("now-playing", t0 + ms(120)));
        assert!(!blur.closes("now-playing", t0 + ms(200)), "used up by that click");
        // A press on a tile without a popover: focus loss, then hide_popover. A click on the
        // popover's tile 300 ms later is a reopen.
        blur.record("now-playing".into(), t0);
        blur.forget();
        assert!(!blur.closes("now-playing", t0 + ms(300)));
    }
    #[test]
    fn no_foreground_window_is_never_the_dock() {
        assert!(is_dock(0x1234, 0x1234));
        assert!(!is_dock(0x5678, 0x1234));
        // The dock's HWND isn't known yet (0) and nothing is in front (0): not the dock, so no
        // hand-back.
        assert!(!is_dock(0, 0));
        assert!(!is_dock(0x1234, 0));
    }
    #[test]
    fn content_size_rounds_up_to_whole_pixels() {
        assert_eq!(physical_size(300.0, 112.4, 1.0), (300, 113));
        assert_eq!(physical_size(300.0, 112.0, 1.5), (450, 168));
    }
}
