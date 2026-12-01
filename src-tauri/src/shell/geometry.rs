//! Pure placement math for the AppBar band and the dock window (physical pixels).

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

/// The monitor edge the dock and its AppBar band sit on.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Edge {
    Top,
    Bottom,
}

pub const DOCK_HEIGHT_DIP: f64 = 60.0;
pub const DOCK_GAP_DIP: f64 = 6.0;
pub const DOCK_SIDE_MARGIN_DIP: f64 = 16.0;

/// DIPs to physical pixels at `scale` (1.0 = 100%).
fn px(dip: f64, scale: f64) -> i32 {
    (dip * scale).round() as i32
}

/// The band to propose to `ABM_QUERYPOS`: full monitor width on `edge`, as thick as the
/// dock plus its gap.
pub fn appbar_rect(monitor: Rect, edge: Edge, scale: f64) -> Rect {
    let thickness = px(DOCK_HEIGHT_DIP + DOCK_GAP_DIP, scale);
    match edge {
        Edge::Bottom => Rect { top: monitor.bottom - thickness, ..monitor },
        Edge::Top => Rect { bottom: monitor.top + thickness, ..monitor },
    }
}

/// Fixes up the rect `ABM_QUERYPOS` returned. The shell moves the outer side inward past a
/// visible taskbar (`bottom` up for `Bottom`) but leaves the inner side where we proposed it,
/// so keep the side the shell moved and put the other side `thickness` away from it.
pub fn granted_band(queried: Rect, edge: Edge, thickness: i32) -> Rect {
    match edge {
        Edge::Bottom => Rect { top: queried.bottom - thickness, ..queried },
        Edge::Top => Rect { bottom: queried.top + thickness, ..queried },
    }
}

/// The dock window: centered in `monitor`, `DOCK_GAP_DIP` from `edge`, as wide as the content
/// but at most the monitor width minus `DOCK_SIDE_MARGIN_DIP` on each side. To stack above a
/// visible taskbar, pass the monitor clipped to the granted band's outer side
/// (`Rect { bottom: band.bottom, ..monitor }` for `Bottom`).
pub fn dock_rect(monitor: Rect, edge: Edge, scale: f64, content_width_dip: f64) -> Rect {
    let height = px(DOCK_HEIGHT_DIP, scale);
    let gap = px(DOCK_GAP_DIP, scale);
    let max_width = (monitor.width() - 2 * px(DOCK_SIDE_MARGIN_DIP, scale)).max(0);
    let width = px(content_width_dip, scale).clamp(0, max_width);
    let left = monitor.left + (monitor.width() - width) / 2;
    let top = match edge {
        Edge::Bottom => monitor.bottom - gap - height,
        Edge::Top => monitor.top + gap,
    };
    Rect { left, top, right: left + width, bottom: top + height }
}

/// `r` moved `dy_dip` DIPs down (up when negative) at `scale`: the dock window during a drag.
pub fn offset_y(r: Rect, dy_dip: f64, scale: f64) -> Rect {
    let dy = px(dy_dip, scale);
    Rect { top: r.top + dy, bottom: r.bottom + dy, ..r }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_y_moves_vertically_in_physical_px() {
        let docked = dock_rect(FHD, Edge::Bottom, 1.0, 1000.0);
        assert_eq!(offset_y(docked, -100.0, 1.0), Rect { left: 460, top: 914, right: 1460, bottom: 974 });
        assert_eq!(offset_y(docked, -100.0, 1.5), Rect { top: 864, bottom: 924, ..docked });
        assert_eq!(offset_y(docked, 0.0, 1.5), docked);
    }

    const FHD: Rect = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
    #[test] fn appbar_rect_bottom_100pct() { assert_eq!(appbar_rect(FHD, Edge::Bottom, 1.0), Rect { left: 0, top: 1014, right: 1920, bottom: 1080 }); }
    #[test] fn appbar_rect_bottom_150pct() { assert_eq!(appbar_rect(FHD, Edge::Bottom, 1.5), Rect { left: 0, top: 981, right: 1920, bottom: 1080 }); }
    #[test] fn dock_rect_centers_content() { assert_eq!(dock_rect(FHD, Edge::Bottom, 1.0, 1000.0), Rect { left: 460, top: 1014, right: 1460, bottom: 1074 }); }
    #[test] fn dock_rect_clamps_to_margins() { let r = dock_rect(FHD, Edge::Bottom, 1.0, 5000.0); assert_eq!((r.left, r.right), (16, 1904)); }
    #[test] fn dock_rect_top_edge() { assert_eq!(dock_rect(FHD, Edge::Top, 1.0, 1000.0).top, 6); }
    // 150%: 90 px tall, 9 px gap (fills the 99 px band exactly), 24 px side margins.
    #[test] fn dock_rect_bottom_150pct() { assert_eq!(dock_rect(FHD, Edge::Bottom, 1.5, 1000.0), Rect { left: 210, top: 981, right: 1710, bottom: 1071 }); }
    #[test] fn dock_rect_clamps_to_margins_150pct() { let r = dock_rect(FHD, Edge::Bottom, 1.5, 5000.0); assert_eq!((r.left, r.right), (24, 1896)); }
    // granted_band: values measured in the spike (§14)
    #[test] fn granted_band_resets_top_above_visible_taskbar() { assert_eq!(granted_band(Rect { left: 0, top: 1014, right: 1920, bottom: 1032 }, Edge::Bottom, 66), Rect { left: 0, top: 966, right: 1920, bottom: 1032 }); }
    #[test] fn granted_band_keeps_free_edge() { assert_eq!(granted_band(Rect { left: 0, top: 1014, right: 1920, bottom: 1080 }, Edge::Bottom, 66), Rect { left: 0, top: 1014, right: 1920, bottom: 1080 }); }
    #[test] fn granted_band_top_edge_resets_bottom() { assert_eq!(granted_band(Rect { left: 0, top: 48, right: 1920, bottom: 66 }, Edge::Top, 66), Rect { left: 0, top: 48, right: 1920, bottom: 114 }); }
}
