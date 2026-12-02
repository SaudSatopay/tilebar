//! Pure placement math for the AppBar band and the dock window (physical pixels).

use crate::config::{DockShape, DockSize};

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

/// How tall the dock is and how far it keeps from the monitor, in DIPs. Comes from the dock's
/// size and shape ([`metrics`]); the geometry functions take it instead of constants.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct DockMetrics {
    pub height_dip: f64,
    /// Between the dock and the monitor edge it sits on (also the band's extra thickness).
    pub gap_dip: f64,
    /// Between the dock and the monitor's left and right edges, at the widest.
    pub side_margin_dip: f64,
}

impl DockMetrics {
    /// A full-width bar: flush with the monitor's sides (a pill always keeps a side margin).
    pub fn is_full_width(&self) -> bool {
        self.side_margin_dip <= 0.0
    }
}

/// The metrics for `size` and `shape`: 52 / 60 / 70 DIP tall. A pill keeps a 6 DIP gap and a
/// 16 DIP side margin; a full-width bar sits flush on the edge, with neither.
pub fn metrics(size: DockSize, shape: DockShape) -> DockMetrics {
    let height_dip = match size {
        DockSize::S => 52.0,
        DockSize::M => 60.0,
        DockSize::L => 70.0,
    };
    match shape {
        DockShape::Pill => DockMetrics { height_dip, gap_dip: 6.0, side_margin_dip: 16.0 },
        DockShape::FullWidth => DockMetrics { height_dip, gap_dip: 0.0, side_margin_dip: 0.0 },
    }
}

/// DIPs to physical pixels at `scale` (1.0 = 100%).
fn px(dip: f64, scale: f64) -> i32 {
    (dip * scale).round() as i32
}

/// How thick the AppBar band is: the dock plus its gap.
pub fn band_thickness(scale: f64, m: &DockMetrics) -> i32 {
    px(m.height_dip + m.gap_dip, scale)
}

/// The band to propose to `ABM_QUERYPOS`: full monitor width on `edge`, as thick as the
/// dock plus its gap.
pub fn appbar_rect(monitor: Rect, edge: Edge, scale: f64, m: &DockMetrics) -> Rect {
    let thickness = band_thickness(scale, m);
    match edge {
        Edge::Bottom => Rect { top: monitor.bottom - thickness, ..monitor },
        Edge::Top => Rect { bottom: monitor.top + thickness, ..monitor },
    }
}

/// Fixes up the rect `ABM_QUERYPOS` returned. The shell moves the outer side inward past a
/// visible taskbar (`bottom` up for `Bottom`) but leaves the inner side where we proposed it,
/// so keep the side the shell moved and put the other side one band thickness away from it.
pub fn granted_band(queried: Rect, edge: Edge, scale: f64, m: &DockMetrics) -> Rect {
    let thickness = band_thickness(scale, m);
    match edge {
        Edge::Bottom => Rect { top: queried.bottom - thickness, ..queried },
        Edge::Top => Rect { bottom: queried.top + thickness, ..queried },
    }
}

/// The dock window: centered in `monitor`, `gap_dip` from `edge`, as wide as the content but at
/// most the monitor width minus `side_margin_dip` on each side. A full-width dock spans the
/// monitor whatever the content width. To stack above a visible taskbar, pass the monitor
/// clipped to the granted band's outer side (`Rect { bottom: band.bottom, ..monitor }` for
/// `Bottom`).
pub fn dock_rect(monitor: Rect, edge: Edge, scale: f64, content_width_dip: f64, m: &DockMetrics) -> Rect {
    let height = px(m.height_dip, scale);
    // The band's rounded thickness minus the rounded height, so the dock fills its band exactly
    // (rounding height and gap separately can leave a 1 px overlap at fractional scales).
    let gap = band_thickness(scale, m) - height;
    let max_width = (monitor.width() - 2 * px(m.side_margin_dip, scale)).max(0);
    let width = if m.is_full_width() { monitor.width() } else { px(content_width_dip, scale).clamp(0, max_width) };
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

    const FHD: Rect = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
    fn m() -> DockMetrics {
        metrics(DockSize::M, DockShape::Pill)
    }
    #[test] fn appbar_rect_bottom_100pct() { assert_eq!(appbar_rect(FHD, Edge::Bottom, 1.0, &m()), Rect { left: 0, top: 1014, right: 1920, bottom: 1080 }); }
    #[test] fn appbar_rect_bottom_150pct() { assert_eq!(appbar_rect(FHD, Edge::Bottom, 1.5, &m()), Rect { left: 0, top: 981, right: 1920, bottom: 1080 }); }
    #[test] fn dock_rect_centers_content() { assert_eq!(dock_rect(FHD, Edge::Bottom, 1.0, 1000.0, &m()), Rect { left: 460, top: 1014, right: 1460, bottom: 1074 }); }
    #[test] fn dock_rect_clamps_to_margins() { let r = dock_rect(FHD, Edge::Bottom, 1.0, 5000.0, &m()); assert_eq!((r.left, r.right), (16, 1904)); }
    #[test] fn dock_rect_top_edge() { assert_eq!(dock_rect(FHD, Edge::Top, 1.0, 1000.0, &m()).top, 6); }
    // 150%: 90 px tall, 9 px gap (fills the 99 px band exactly), 24 px side margins.
    #[test] fn dock_rect_bottom_150pct() { assert_eq!(dock_rect(FHD, Edge::Bottom, 1.5, 1000.0, &m()), Rect { left: 210, top: 981, right: 1710, bottom: 1071 }); }
    #[test] fn dock_rect_clamps_to_margins_150pct() { let r = dock_rect(FHD, Edge::Bottom, 1.5, 5000.0, &m()); assert_eq!((r.left, r.right), (24, 1896)); }
    // granted_band: values measured in the spike (§14)
    #[test] fn granted_band_resets_top_above_visible_taskbar() { assert_eq!(granted_band(Rect { left: 0, top: 1014, right: 1920, bottom: 1032 }, Edge::Bottom, 1.0, &m()), Rect { left: 0, top: 966, right: 1920, bottom: 1032 }); }
    #[test] fn granted_band_keeps_free_edge() { assert_eq!(granted_band(Rect { left: 0, top: 1014, right: 1920, bottom: 1080 }, Edge::Bottom, 1.0, &m()), Rect { left: 0, top: 1014, right: 1920, bottom: 1080 }); }
    #[test] fn granted_band_top_edge_resets_bottom() { assert_eq!(granted_band(Rect { left: 0, top: 48, right: 1920, bottom: 66 }, Edge::Top, 1.0, &m()), Rect { left: 0, top: 48, right: 1920, bottom: 114 }); }

    #[test]
    fn metrics_by_size_and_shape() {
        use DockShape::{FullWidth, Pill};
        use DockSize::{L, M, S};
        for (size, h) in [(S, 52.0), (M, 60.0), (L, 70.0)] {
            assert_eq!(metrics(size, Pill), DockMetrics { height_dip: h, gap_dip: 6.0, side_margin_dip: 16.0 });
            assert_eq!(metrics(size, FullWidth), DockMetrics { height_dip: h, gap_dip: 0.0, side_margin_dip: 0.0 });
        }
    }
    #[test]
    fn geometry_top_full_width_m_100pct() {
        let r = dock_rect(FHD, Edge::Top, 1.0, 1000.0, &metrics(DockSize::M, DockShape::FullWidth));
        assert_eq!(r, Rect { left: 0, top: 0, right: 1920, bottom: 60 });
    }
    #[test]
    fn geometry_full_width_ignores_content_width_and_stacks_above_a_taskbar() {
        let mm = metrics(DockSize::M, DockShape::FullWidth);
        let clipped = Rect { bottom: 1032, ..FHD };
        assert_eq!(dock_rect(FHD, Edge::Bottom, 1.0, 100.0, &mm), Rect { left: 0, top: 1020, right: 1920, bottom: 1080 });
        assert_eq!(dock_rect(clipped, Edge::Bottom, 1.0, 9999.0, &mm), Rect { left: 0, top: 972, right: 1920, bottom: 1032 });
    }
    #[test]
    fn geometry_bottom_l_150pct_band() {
        // (70 + 6) * 1.5 = 114
        assert_eq!(appbar_rect(FHD, Edge::Bottom, 1.5, &metrics(DockSize::L, DockShape::Pill)).top, 1080 - 114);
        assert_eq!(appbar_rect(FHD, Edge::Bottom, 1.5, &metrics(DockSize::L, DockShape::Pill)).top, 966);
    }
    #[test]
    fn geometry_top_s_pill() {
        let r = dock_rect(FHD, Edge::Top, 1.0, 800.0, &metrics(DockSize::S, DockShape::Pill));
        assert_eq!((r.top, r.bottom), (6, 58));
        assert_eq!((r.left, r.right), (560, 1360));
    }
    #[test]
    fn the_dock_fills_its_band_at_every_size_shape_and_scale() {
        for size in [DockSize::S, DockSize::M, DockSize::L] {
            for shape in [DockShape::Pill, DockShape::FullWidth] {
                for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                    let mm = metrics(size, shape);
                    let label = format!("{size:?} {shape:?} {scale}");
                    // The dock spans the band's thickness from the edge: gap + height == band.
                    let bottom = dock_rect(FHD, Edge::Bottom, scale, 900.0, &mm);
                    assert_eq!(bottom.top, appbar_rect(FHD, Edge::Bottom, scale, &mm).top, "{label}");
                    let top = dock_rect(FHD, Edge::Top, scale, 900.0, &mm);
                    assert_eq!(top.bottom, appbar_rect(FHD, Edge::Top, scale, &mm).bottom, "{label}");
                }
            }
        }
    }
    #[test]
    fn full_width_band_has_no_gap() {
        assert_eq!(appbar_rect(FHD, Edge::Bottom, 1.0, &metrics(DockSize::M, DockShape::FullWidth)).top, 1020);
        assert_eq!(appbar_rect(FHD, Edge::Top, 1.0, &metrics(DockSize::M, DockShape::FullWidth)).bottom, 60);
    }
    #[test]
    fn offset_y_moves_vertically_in_physical_px() {
        let docked = dock_rect(FHD, Edge::Bottom, 1.0, 1000.0, &m());
        assert_eq!(offset_y(docked, -100.0, 1.0), Rect { left: 460, top: 914, right: 1460, bottom: 974 });
        assert_eq!(offset_y(docked, -100.0, 1.5), Rect { top: 864, bottom: 924, ..docked });
        assert_eq!(offset_y(docked, 0.0, 1.5), docked);
    }
}
