//! The dock's AppBar: reserves a band on the monitor edge so maximized windows stop above the
//! dock (spec §5.2; recipe in §14). Registered with the dock HWND; the dock subclass receives
//! the shell's callbacks and forwards `ABN_POSCHANGED` as `ShellMsg::AppBarPosChanged`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABE_BOTTOM, ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

use super::geometry::{appbar_rect, dock_rect, granted_band, offset_y, DockMetrics, Edge, Rect};
use super::{dock_window, msgwindow};

/// `APPBARDATA.uCallbackMessage`: the shell's AppBar notifications to the dock window.
pub const APPBAR_CALLBACK: u32 = WM_APP + 1;

/// Content width used until the frontend reports its own (`set_dock_content_width`).
pub const INITIAL_CONTENT_WIDTH_DIP: f64 = 1200.0;

/// The dock's AppBar. There is one dock, hence one instance.
pub static APPBAR: AppBar = AppBar::new();

/// Coalesces reposition requests: set while a `WM_REPOSITION` is queued to the msgwindow.
static REPOSITION_PENDING: AtomicBool = AtomicBool::new(false);

pub struct AppBar {
    state: Mutex<State>,
}

/// The window width in DIPs for a dock whose content measures `layout_dip` layout px. The
/// frontend reports layout px (its ResizeObserver, measured in Edge 158: an element with
/// `zoom: 1.167` and 1000 px of content reports 999.98), but the zoomed root paints
/// `layout * factor` px (its `getBoundingClientRect` is 1167). Rust applies the zoom here.
pub fn visual_width_dip(layout_dip: f64, size_factor: f64) -> f64 {
    layout_dip * size_factor
}

/// What a placement change asks of the AppBar.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlacementChange {
    /// Same edge and metrics: nothing to do.
    None,
    /// Same edge, new height or gap: re-query the band and re-place the dock.
    Reposition,
    /// New edge: the shell must `ABM_REMOVE` the band and `ABM_NEW` on the other edge.
    Reregister,
}

/// What moving from the `old` to the `new` (edge, metrics) pair takes. An edge change always
/// re-registers (an AppBar's edge is fixed at `ABM_NEW`); any other change only repositions.
pub fn placement_change(old: (Edge, DockMetrics), new: (Edge, DockMetrics)) -> PlacementChange {
    if old.0 != new.0 {
        PlacementChange::Reregister
    } else if old.1 != new.1 {
        PlacementChange::Reposition
    } else {
        PlacementChange::None
    }
}

struct State {
    hwnd: isize,
    edge: Edge,
    metrics: DockMetrics,
    /// The CSS zoom of the dock root for the size (`appearance::size_factor`).
    size_factor: f64,
    registered: bool,
    /// The dock's content width in layout px, as the frontend measures it (before the root's
    /// zoom; see [`visual_width_dip`]).
    content_width_dip: f64,
    /// The band `granted_band` produced at the last `ABM_SETPOS`, and the rect that call
    /// reserved. A reposition that computes the same band skips `ABM_SETPOS`.
    granted: Option<(Rect, Rect)>,
    /// Where the dock was last placed from: the monitor clipped to the reserved band, and the scale.
    area: Option<(Rect, f64)>,
}

/// Physical-pixel rect and scale (1.0 = 96 DPI) of the primary monitor, which holds the dock.
pub(super) fn primary_monitor() -> Option<(Rect, f64)> {
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return None;
        }
        let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
        let scale = match GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) {
            Ok(()) if dpi_x > 0 => f64::from(dpi_x) / 96.0,
            _ => 1.0,
        };
        Some((mi.rcMonitor.into(), scale))
    }
}

fn appbar_data(hwnd: isize) -> APPBARDATA {
    APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: HWND(hwnd as _), ..Default::default() }
}

/// The monitor clipped to the reserved band's outer side: the area the dock centers in, so it
/// sits its gap above a visible taskbar too.
fn dock_area(monitor: Rect, reserved: Rect, edge: Edge) -> Rect {
    match edge {
        Edge::Bottom => Rect { bottom: reserved.bottom, ..monitor },
        Edge::Top => Rect { top: reserved.top, ..monitor },
    }
}

impl AppBar {
    pub const fn new() -> Self {
        AppBar {
            state: Mutex::new(State {
                hwnd: 0,
                edge: Edge::Bottom,
                // `metrics(M, Pill)` (v1's look), until the config's placement arrives.
                metrics: DockMetrics { height_dip: 60.0, gap_dip: 6.0, side_margin_dip: 16.0 },
                size_factor: 1.0,
                registered: false,
                content_width_dip: INITIAL_CONTENT_WIDTH_DIP,
                granted: None,
                area: None,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `ABM_NEW` for `hwnd` on `edge`. Call again after `TaskbarCreated` (a new Explorer has
    /// no AppBars); the next [`reposition`](Self::reposition) then always calls `ABM_SETPOS`.
    /// Returns what `ABM_NEW` returned (false also when `hwnd` is already registered).
    pub fn register(&self, hwnd: HWND, edge: Edge) -> bool {
        let mut data = appbar_data(hwnd.0 as isize);
        data.uCallbackMessage = APPBAR_CALLBACK;
        let ok = unsafe { SHAppBarMessage(ABM_NEW, &mut data) } != 0;
        tracing::info!("appbar: ABM_NEW -> {ok}");
        let mut s = self.state();
        s.hwnd = hwnd.0 as isize;
        s.edge = edge;
        s.registered = true;
        s.granted = None;
        ok
    }

    /// The edge the dock is placed on now (the one `TaskbarCreated` re-registers on).
    pub fn edge(&self) -> Edge {
        self.state().edge
    }

    /// The dock root's zoom for its size (S 0.867, M 1, L 1.167), as `set_placement` got it
    /// from `appearance::size_factor`: the one source, also behind `--size-factor`.
    pub fn size_factor(&self) -> f64 {
        self.state().size_factor
    }

    /// Records the wanted edge, metrics and zoom and says what applying them takes. Win32-free.
    fn store_placement(&self, edge: Edge, metrics: DockMetrics, size_factor: f64) -> PlacementChange {
        let mut s = self.state();
        let mut change = placement_change((s.edge, s.metrics), (edge, metrics));
        if change == PlacementChange::None && s.size_factor != size_factor {
            change = PlacementChange::Reposition;
        }
        s.edge = edge;
        s.metrics = metrics;
        s.size_factor = size_factor;
        change
    }

    /// Applies a new edge and metrics. A new edge re-registers (`ABM_REMOVE`, `ABM_NEW`) and
    /// repositions; new metrics on the same edge only reposition; the same placement does
    /// nothing. Before the AppBar is registered it only records them for `register`. Runs on the
    /// msgwindow thread, like every Win32 call here.
    pub fn set_placement(&self, edge: Edge, metrics: DockMetrics, size_factor: f64) {
        let old_edge = self.edge();
        let change = self.store_placement(edge, metrics, size_factor);
        let (hwnd, registered) = {
            let s = self.state();
            (s.hwnd, s.registered)
        };
        if !registered {
            return;
        }
        tracing::info!("appbar: placement {old_edge:?} -> {edge:?}, {metrics:?}: {change:?}");
        match change {
            PlacementChange::None => {}
            PlacementChange::Reposition => self.reposition(),
            PlacementChange::Reregister => {
                self.unregister();
                self.register(HWND(hwnd as _), edge);
                self.reposition();
            }
        }
    }

    /// `ABM_NEW` again on the stored edge, then reposition: a new Explorer (`TaskbarCreated`)
    /// has no AppBars. Never falls back to the bottom edge.
    pub fn reregister_current(&self) {
        let (hwnd, edge) = {
            let s = self.state();
            (s.hwnd, s.edge)
        };
        if hwnd != 0 {
            self.register(HWND(hwnd as _), edge);
            self.reposition();
        }
    }

    /// `ABM_QUERYPOS` → `granted_band` → `ABM_SETPOS` → place the dock in the reserved band.
    /// `ABM_SETPOS` is skipped when the granted band equals the current one, but the dock is
    /// always re-placed (one async `SetWindowPos`): tao rescales the dock's rect on
    /// `WM_DPICHANGED` even when the band already matches the new scale. Runs on the msgwindow
    /// thread via [`request_reposition`] (or once during setup, before the dock is shown). The
    /// state lock is never held across a Win32 call.
    pub fn reposition(&self) {
        let (hwnd, edge, m, current) = {
            let s = self.state();
            if !s.registered {
                return;
            }
            (s.hwnd, s.edge, s.metrics, s.granted)
        };
        let Some((monitor, scale)) = primary_monitor() else {
            tracing::warn!("appbar: no primary monitor info, reposition skipped");
            return;
        };
        let proposed = appbar_rect(monitor, edge, scale, &m);
        let mut data = appbar_data(hwnd);
        data.uEdge = match edge {
            Edge::Bottom => ABE_BOTTOM,
            Edge::Top => ABE_TOP,
        };
        data.rc = proposed.into();
        unsafe { SHAppBarMessage(ABM_QUERYPOS, &mut data) };
        let queried = Rect::from(data.rc);
        let band = granted_band(queried, edge, scale, &m);
        let reserved = match current {
            Some((current_band, reserved)) if current_band == band => {
                tracing::debug!("appbar: band unchanged {band:?}");
                reserved
            }
            _ => {
                data.rc = band.into();
                unsafe { SHAppBarMessage(ABM_SETPOS, &mut data) };
                let reserved = Rect::from(data.rc);
                tracing::info!("appbar: scale {scale}, queried {queried:?}, band {band:?}, reserved {reserved:?}");
                reserved
            }
        };

        let area = dock_area(monitor, reserved, edge);
        let width = {
            let mut s = self.state();
            s.granted = Some((band, reserved));
            s.area = Some((area, scale));
            visual_width_dip(s.content_width_dip, s.size_factor)
        };
        dock_window::place(HWND(hwnd as _), dock_rect(area, edge, scale, width, &m));
    }

    /// Re-centers the dock for a new content width (layout px, before the zoom) inside the current band.
    pub fn set_content_width(&self, width_dip: f64) {
        let (hwnd, edge, m, area, factor) = {
            let mut s = self.state();
            if s.content_width_dip == width_dip {
                return;
            }
            s.content_width_dip = width_dip;
            (s.hwnd, s.edge, s.metrics, s.area, s.size_factor)
        };
        if let Some((area, scale)) = area {
            dock_window::place(HWND(hwnd as _), dock_rect(area, edge, scale, visual_width_dip(width_dip, factor), &m));
        }
    }

    /// Moves the dock `dy_dip` DIPs (down when positive) from where the last placement put it, for
    /// a drag: the band and the stored placement are unchanged, so 0 (or the next reposition)
    /// puts it back. No-op before the first placement.
    pub fn set_drag_offset(&self, dy_dip: f64) {
        let (hwnd, placed, scale) = {
            let s = self.state();
            let Some((area, scale)) = s.area else { return };
            let width = visual_width_dip(s.content_width_dip, s.size_factor);
            (s.hwnd, dock_rect(area, s.edge, scale, width, &s.metrics), scale)
        };
        dock_window::place(HWND(hwnd as _), offset_y(placed, dy_dip, scale));
    }

    /// `ABM_REMOVE`; maximized windows reclaim the band. No-op when not registered.
    pub fn unregister(&self) {
        let hwnd = {
            let mut s = self.state();
            if !s.registered {
                return;
            }
            s.registered = false;
            s.granted = None;
            s.area = None;
            s.hwnd
        };
        let mut data = appbar_data(hwnd);
        let r = unsafe { SHAppBarMessage(ABM_REMOVE, &mut data) };
        tracing::info!("appbar: ABM_REMOVE -> {r}");
    }
}

/// Schedules one [`AppBar::reposition`] of [`APPBAR`] on the msgwindow thread. Requests made
/// while one is pending are dropped, so a burst of `ABN_POSCHANGED` costs one reposition
/// (no timer). Safe to call from any thread.
pub fn request_reposition() {
    if REPOSITION_PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    if !msgwindow::post(msgwindow::WM_REPOSITION) {
        REPOSITION_PENDING.store(false, Ordering::Release);
    }
}

/// The msgwindow's `WM_REPOSITION` handler. Clears the pending flag first, so a change that
/// lands during the reposition schedules another one.
pub(super) fn on_reposition_message() {
    REPOSITION_PENDING.store(false, Ordering::Release);
    APPBAR.reposition();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DockShape, DockSize};
    use crate::shell::geometry::metrics;

    fn m(size: DockSize, shape: DockShape) -> DockMetrics {
        metrics(size, shape)
    }
    const MP: fn() -> DockMetrics = || metrics(DockSize::M, DockShape::Pill);

    #[test]
    fn placement_change_edge_reregisters() {
        assert_eq!(placement_change((Edge::Bottom, MP()), (Edge::Top, MP())), PlacementChange::Reregister);
        // An edge change wins over a size change at the same time.
        let big = m(DockSize::L, DockShape::FullWidth);
        assert_eq!(placement_change((Edge::Top, MP()), (Edge::Bottom, big)), PlacementChange::Reregister);
    }

    #[test]
    fn placement_change_size_repositions() {
        for new in [m(DockSize::L, DockShape::Pill), m(DockSize::S, DockShape::Pill), m(DockSize::M, DockShape::FullWidth)] {
            assert_eq!(placement_change((Edge::Top, MP()), (Edge::Top, new)), PlacementChange::Reposition);
        }
    }

    #[test]
    fn placement_change_same_is_none() {
        assert_eq!(placement_change((Edge::Top, MP()), (Edge::Top, MP())), PlacementChange::None);
    }

    #[test]
    fn taskbar_created_reregisters_current_edge() {
        let bar = AppBar::new();
        assert_eq!(bar.store_placement(Edge::Top, m(DockSize::L, DockShape::FullWidth), 1.167), PlacementChange::Reregister);
        // What `reregister_current` registers on, and what `edge()` reports: the stored edge.
        assert_eq!(bar.edge(), Edge::Top);
        assert_eq!(bar.store_placement(Edge::Top, m(DockSize::L, DockShape::FullWidth), 1.167), PlacementChange::None);
        assert_eq!(bar.edge(), Edge::Top);
        bar.store_placement(Edge::Bottom, MP(), 1.0);
        assert_eq!(bar.edge(), Edge::Bottom);
    }

    #[test]
    fn size_factor_follows_the_stored_height() {
        let bar = AppBar::new();
        assert_eq!(bar.size_factor(), 1.0);
        bar.store_placement(Edge::Bottom, m(DockSize::L, DockShape::Pill), 1.167);
        assert!((bar.size_factor() - 1.167).abs() < 0.001);
        bar.store_placement(Edge::Bottom, m(DockSize::S, DockShape::FullWidth), 0.867);
        assert!((bar.size_factor() - 0.867).abs() < 0.001);
    }

    #[test]
    fn a_zoom_only_change_repositions() {
        let bar = AppBar::new();
        bar.store_placement(Edge::Bottom, MP(), 1.0);
        assert_eq!(bar.store_placement(Edge::Bottom, MP(), 1.2), PlacementChange::Reposition);
        assert_eq!(bar.size_factor(), 1.2);
    }

    #[test]
    fn content_width_applies_size_factor() {
        // The frontend reports layout px; the zoomed root paints layout * factor.
        assert_eq!(visual_width_dip(1000.0, 1.0), 1000.0);
        assert_eq!(visual_width_dip(1000.0, 1.167), 1167.0);
        assert!((visual_width_dip(1000.0, 0.867) - 867.0).abs() < 1e-9);
    }
}
