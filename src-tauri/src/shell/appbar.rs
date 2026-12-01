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

use super::geometry::{appbar_rect, dock_rect, granted_band, offset_y, Edge, Rect};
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

struct State {
    hwnd: isize,
    edge: Edge,
    registered: bool,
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
/// sits `DOCK_GAP_DIP` above a visible taskbar too.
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

    /// `ABM_QUERYPOS` → `granted_band` → `ABM_SETPOS` → place the dock in the reserved band.
    /// `ABM_SETPOS` is skipped when the granted band equals the current one, but the dock is
    /// always re-placed (one async `SetWindowPos`): tao rescales the dock's rect on
    /// `WM_DPICHANGED` even when the band already matches the new scale. Runs on the msgwindow
    /// thread via [`request_reposition`] (or once during setup, before the dock is shown). The
    /// state lock is never held across a Win32 call.
    pub fn reposition(&self) {
        let (hwnd, edge, current) = {
            let s = self.state();
            if !s.registered {
                return;
            }
            (s.hwnd, s.edge, s.granted)
        };
        let Some((monitor, scale)) = primary_monitor() else {
            tracing::warn!("appbar: no primary monitor info, reposition skipped");
            return;
        };
        let proposed = appbar_rect(monitor, edge, scale);
        let mut data = appbar_data(hwnd);
        data.uEdge = match edge {
            Edge::Bottom => ABE_BOTTOM,
            Edge::Top => ABE_TOP,
        };
        data.rc = proposed.into();
        unsafe { SHAppBarMessage(ABM_QUERYPOS, &mut data) };
        let queried = Rect::from(data.rc);
        let band = granted_band(queried, edge, proposed.height());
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
            s.content_width_dip
        };
        dock_window::place(HWND(hwnd as _), dock_rect(area, edge, scale, width));
    }

    /// Re-centers the dock for a new content width (DIPs) inside the current band.
    pub fn set_content_width(&self, width_dip: f64) {
        let (hwnd, edge, area) = {
            let mut s = self.state();
            if s.content_width_dip == width_dip {
                return;
            }
            s.content_width_dip = width_dip;
            (s.hwnd, s.edge, s.area)
        };
        if let Some((area, scale)) = area {
            dock_window::place(HWND(hwnd as _), dock_rect(area, edge, scale, width_dip));
        }
    }

    /// Moves the dock `dy_dip` DIPs (down when positive) from where the last placement put it, for
    /// a drag: the band and the stored placement are unchanged, so 0 (or the next reposition)
    /// puts it back. No-op before the first placement.
    pub fn set_drag_offset(&self, dy_dip: f64) {
        let (hwnd, placed, scale) = {
            let s = self.state();
            let Some((area, scale)) = s.area else { return };
            (s.hwnd, dock_rect(area, s.edge, scale, s.content_width_dip), scale)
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
