//! Hover window previews (v2 spec §5.8): live DWM thumbnails of an app's windows in a card row
//! above its dock icon.
//!
//! The dock's apps tile decides when (500 ms hover, switch at once, close 300 ms after the pointer
//! leaves; `src/previews/hover.ts`) and calls [`show_previews`]. Rust sizes and places the
//! `preview` window from [`card_layout`] and tells it what to render (`preview:windows`). The
//! webview reports where each card's thumbnail box landed ([`set_preview_slots`]); Rust registers
//! one [`Thumbnail`] per window there and shows the window on the first report, so it never shows
//! stale cards. [`hide_previews`] drops every thumbnail.
//!
//! Like the dock, the preview window never takes activation (`"focusable": false`, so tao applies
//! `WS_EX_NOACTIVATE`) and is shown and hidden with raw `ShowWindow` (`SW_SHOWNA` / `SW_HIDE`),
//! never Tauri's `show()`. Every command here is synchronous, so they all run on the main thread,
//! which owns the window: they are serialized, and the window calls never wait on another thread.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context;
use serde::Serialize;
use tauri::{App, AppHandle, Emitter, Manager, WebviewWindow};
use ts_rs::TS;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowPlacement, SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNA, WINDOWPLACEMENT,
};

use crate::apps::{actions, enumerate, AppsService};
use crate::config::Config;
use crate::emit::SnapshotStore;
use crate::popover::{self, anchor_to_screen, popover_position, AnchorRect};
use crate::shell::geometry::{Edge, Rect};
use crate::shell::thumbs::{fit, Thumbnail};

/// What the preview window shows ([`PreviewWindows`]), with a snapshot. The dock listens too.
pub const EVENT: &str = "preview:windows";
const LABEL: &str = "preview";
/// Between the icon and the preview, and the preview's margin from the work-area edges (DIPs).
const GAP_DIP: f64 = 8.0;

/// Payload of `preview:windows`: what the preview window shows. An empty `key` (and no windows)
/// means it is hidden.
#[derive(Serialize, Clone, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct PreviewWindows {
    pub key: String,
    pub windows: Vec<PreviewWindow>,
}

/// One window in the hover previews.
#[derive(Serialize, Clone, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct PreviewWindow {
    pub hwnd: isize,
    pub title: String,
    pub minimized: bool,
}

/// At most this many window cards; more windows add a "+N" box.
pub const MAX_CARDS: usize = 6;
/// Thumbnail box at full size (CSS px).
pub const THUMB_W: f64 = 200.0;
pub const THUMB_H: f64 = 124.0;
/// Between cards.
pub const GAP: f64 = 8.0;
/// Around the card row, inside the preview window.
pub const PAD: f64 = 8.0;
/// Inside a card, around its title row and thumbnail.
pub const CARD_PAD: f64 = 6.0;
/// A card's title row (the title and its × button).
pub const TITLE_H: f64 = 24.0;
/// The "+N" box's width.
pub const MORE_W: f64 = 48.0;
/// The thumbnails never shrink below this fraction of [`THUMB_W`]; a row that still doesn't fit
/// is pinned to the work area's left edge.
const MIN_THUMB_SCALE: f64 = 0.4;

/// One box of the card row, in preview-window CSS px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// 0 for a window card; N for the "+N" box after the sixth card.
    pub more: usize,
}

/// The card row for `n` windows in at most `max_w` CSS px: up to [`MAX_CARDS`] cards with
/// [`THUMB_W`] × [`THUMB_H`] thumbnails, [`GAP`] apart, then a "+N" box for the rest. When the row
/// would be wider than `max_w`, the thumbnails shrink (keeping their ratio) until it fits.
pub fn card_layout(n: usize, max_w: f64) -> Vec<CardBox> {
    if n == 0 {
        return Vec::new();
    }
    let cards = n.min(MAX_CARDS);
    let more = n - cards;
    let count = cards as f64;
    // Everything but the thumbnails: padding, gaps, card padding and the "+N" box.
    let fixed = 2.0 * PAD + GAP * (count - 1.0) + count * 2.0 * CARD_PAD + if more > 0 { GAP + MORE_W } else { 0.0 };
    let scale = ((max_w - fixed) / (count * THUMB_W)).clamp(MIN_THUMB_SCALE, 1.0);
    let width = THUMB_W * scale + 2.0 * CARD_PAD;
    let height = 2.0 * CARD_PAD + TITLE_H + THUMB_H * scale;
    let mut row: Vec<CardBox> =
        (0..cards).map(|i| CardBox { x: PAD + i as f64 * (width + GAP), y: PAD, width, height, more: 0 }).collect();
    if more > 0 {
        row.push(CardBox { x: PAD + count * (width + GAP), y: PAD, width: MORE_W, height, more });
    }
    row
}

/// The window size (CSS px) that holds `row` with [`PAD`] around it.
pub fn row_size(row: &[CardBox]) -> (f64, f64) {
    let right = row.iter().map(|c| c.x + c.width).fold(0.0, f64::max);
    let bottom = row.iter().map(|c| c.y + c.height).fold(0.0, f64::max);
    (right + PAD, bottom + PAD)
}

/// Whether a slot report is for the cards on show: the same windows in the same order. A report
/// for cards rendered before the last [`show_previews`] is stale and ignored.
fn slots_match(cards: &[isize], slots: &[(isize, AnchorRect)]) -> bool {
    cards.len() == slots.len() && cards.iter().zip(slots).all(|(c, (h, _))| c == h)
}

/// `r` (preview-window CSS px) in physical px of its client area.
fn to_physical(r: AnchorRect, scale: f64) -> Rect {
    let px = |v: f64| (v * scale).round() as i32;
    Rect { left: px(r.x), top: px(r.y), right: px(r.x + r.width), bottom: px(r.y + r.height) }
}

/// The app on show and its windows; `None` while hidden.
struct Shown {
    /// Windows with a card, in order.
    cards: Vec<isize>,
    /// Every window of the app when shown (the "+N" ones too): the only HWNDs the actions accept.
    all: Vec<isize>,
    /// The preview window's scale (its monitor's DPI / 96).
    scale: f64,
    /// Waiting for the first slot report before showing.
    pending: bool,
}

struct State {
    shown: Option<Shown>,
    /// One per card that has been placed, dropped (unregistered) with its card.
    thumbs: Vec<Thumbnail>,
}

static STATE: Mutex<State> = Mutex::new(State { shown: None, thumbs: Vec::new() });

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn window(app: &AppHandle) -> anyhow::Result<WebviewWindow> {
    app.get_webview_window(LABEL).context("preview window missing")
}

/// Keeps the preview window out of Alt+Tab (the popover's subclass). Runs on the main thread.
pub fn setup(app: &App) {
    match window(app.handle()) {
        Ok(w) => {
            if let Err(e) = popover::keep_out_of_alt_tab(&w) {
                tracing::error!("preview: no HWND to keep out of Alt+Tab: {e}");
            }
        }
        Err(e) => tracing::error!("{e:#}"),
    }
}

fn publish(app: &AppHandle, payload: &PreviewWindows) {
    match serde_json::to_value(payload) {
        Ok(json) => app.state::<SnapshotStore>().set(EVENT, json),
        Err(e) => tracing::warn!("preview: serializing {EVENT}: {e}"),
    }
    if let Err(e) = app.emit(EVENT, payload) {
        tracing::warn!("preview: emitting {EVENT}: {e}");
    }
}

/// Opens the previews of app `key` above `anchor` (its icon, dock-window CSS px), or switches
/// them to it. With previews turned off (`config.previews`) or no windows, it closes them instead.
#[tauri::command]
pub fn show_previews(app: AppHandle, key: String, anchor: AnchorRect) {
    if let Err(e) = show(&app, key, anchor) {
        tracing::warn!("show_previews: {e:#}");
        hide(&app);
    }
}

fn show(app: &AppHandle, key: String, anchor: AnchorRect) -> anyhow::Result<()> {
    let (enabled, edge) = {
        let cfg = app.state::<Mutex<Config>>();
        let cfg = cfg.lock().unwrap_or_else(PoisonError::into_inner);
        (cfg.previews, Edge::from(cfg.edge))
    };
    let windows = match app.try_state::<Arc<AppsService>>() {
        Some(apps) if enabled => apps.windows_for(&key),
        _ => Vec::new(),
    };
    if windows.is_empty() {
        hide(app);
        return Ok(());
    }
    let dock = app.get_webview_window("dock").context("dock window missing")?;
    let origin = dock.inner_position()?;
    let scale = dock.scale_factor()?;
    let anchor = anchor_to_screen(anchor, (origin.x, origin.y), scale);
    let center = (anchor.left + anchor.width() / 2, anchor.top + anchor.height() / 2);
    let work = popover::work_area_at(center).context("no monitor at the icon")?;
    let row = card_layout(windows.len(), f64::from(work.width()) / scale - 2.0 * GAP_DIP);
    let (w, h) = row_size(&row);
    let size = ((w * scale).ceil() as i32, (h * scale).ceil() as i32);
    let (x, y) = popover_position(anchor, size, work, (GAP_DIP * scale).round() as i32, edge);
    let payload = PreviewWindows {
        key,
        windows: windows
            .iter()
            .map(|&(hwnd, minimized)| PreviewWindow { hwnd, title: enumerate::window_title(hwnd), minimized })
            .collect(),
    };
    let hwnd = window(app)?.hwnd()?;
    {
        let mut st = state();
        let visible = st.shown.as_ref().is_some_and(|s| !s.pending);
        let cards: Vec<isize> = windows.iter().take(MAX_CARDS).map(|w| w.0).collect();
        // Windows that keep their card keep their thumbnail (a refresh, or the same app again).
        st.thumbs.retain(|t| cards.contains(&t.source()));
        st.shown = Some(Shown { cards, all: windows.iter().map(|w| w.0).collect(), scale, pending: !visible });
    }
    // Placed now, shown on the first slot report for these cards.
    if let Err(e) = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, size.0, size.1, SWP_NOACTIVATE) } {
        tracing::warn!("preview: SetWindowPos failed: {e}");
    }
    publish(app, &payload);
    Ok(())
}

/// The webview's thumbnail boxes for the cards on show: `(hwnd, rect)`, rects in preview-window
/// CSS px. Registers or moves each window's thumbnail, and shows the window on the first report.
#[tauri::command]
pub fn set_preview_slots(app: AppHandle, slots: Vec<(isize, AnchorRect)>) {
    let Ok(dest) = window(&app).and_then(|w| Ok(w.hwnd()?)) else { return };
    let show_now = {
        let mut guard = state();
        let st = &mut *guard;
        let Some(shown) = st.shown.as_mut() else { return };
        if !slots_match(&shown.cards, &slots) {
            return;
        }
        for &(hwnd, rect) in &slots {
            let at = match st.thumbs.iter().position(|t| t.source() == hwnd) {
                Some(i) => i,
                None => match Thumbnail::register(dest, HWND(hwnd as _)) {
                    Ok(t) => {
                        st.thumbs.push(t);
                        st.thumbs.len() - 1
                    }
                    Err(e) => {
                        // Gone meanwhile, or a window DWM won't draw: its card stays empty.
                        tracing::debug!("preview: no thumbnail for 0x{hwnd:X}: {e}");
                        continue;
                    }
                },
            };
            let thumb = &st.thumbs[at];
            if let Err(e) = thumb.set_dest(fit(source_size(thumb, hwnd), to_physical(rect, shown.scale)), true) {
                tracing::debug!("preview: placing the thumbnail of 0x{hwnd:X}: {e}");
            }
        }
        std::mem::replace(&mut shown.pending, false)
    };
    if show_now {
        let _ = unsafe { ShowWindow(dest, SW_SHOWNA) };
    }
}

/// The size to fit a thumbnail by: DWM's, except for a minimized window, whose own rect is just
/// its minimized caption: then the size it restores to.
fn source_size(thumb: &Thumbnail, hwnd: isize) -> Option<(i32, i32)> {
    if enumerate::is_minimized(hwnd) {
        let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        if unsafe { GetWindowPlacement(HWND(hwnd as _), &mut wp) }.is_ok() {
            let r = Rect::from(wp.rcNormalPosition);
            if r.width() > 0 && r.height() > 0 {
                return Some((r.width(), r.height()));
            }
        }
    }
    thumb.source_size()
}

/// Closes the previews. A no-op when they are closed.
#[tauri::command]
pub fn hide_previews(app: AppHandle) {
    hide(&app);
}

/// Drops every thumbnail, hides the window and tells both windows (`preview:windows` with no key).
fn hide(app: &AppHandle) {
    let was_shown = {
        let mut st = state();
        st.thumbs.clear();
        st.shown.take().is_some()
    };
    if !was_shown {
        return;
    }
    if let Ok(hwnd) = window(app).and_then(|w| Ok(w.hwnd()?)) {
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
    publish(app, &PreviewWindows { key: String::new(), windows: Vec::new() });
}

/// Whether `hwnd` is one of the windows on show: the actions take no other HWND from the webview.
fn on_show(hwnd: isize) -> bool {
    state().shown.as_ref().is_some_and(|s| s.all.contains(&hwnd))
}

/// A card was clicked: closes the previews and brings that window to the front (restoring it if
/// minimized), as an app click does.
#[tauri::command]
pub fn preview_activate(app: AppHandle, hwnd: isize) {
    let known = on_show(hwnd);
    hide(&app);
    if known {
        actions::on_activation_thread(move || actions::activate(hwnd));
    } else {
        tracing::warn!("preview_activate: 0x{hwnd:X} is not on show; ignored");
    }
}

/// A card's ×: asks that window to close (`WM_CLOSE`; the app may still prompt). The dock shows
/// the previews again once the app's window count changes.
#[tauri::command]
pub fn preview_close(hwnd: isize) {
    if on_show(hwnd) {
        actions::close(hwnd);
    } else {
        tracing::warn!("preview_close: 0x{hwnd:X} is not on show; ignored");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn card_layout_caps_at_six() {
        let row = card_layout(9, 4000.0);
        assert_eq!(row.len(), 7, "six cards and a +N box");
        assert!(row[..6].iter().all(|c| c.more == 0));
        assert_eq!(row[6].more, 3);
        assert_eq!(card_layout(6, 4000.0).len(), 6, "exactly six: no +N box");
        assert!(card_layout(6, 4000.0).iter().all(|c| c.more == 0));
        assert!(card_layout(0, 4000.0).is_empty());
        // The +N box sits a gap after the last card, as tall as the cards.
        let last = row[5];
        assert!(close(row[6].x, last.x + last.width + GAP));
        assert!(close(row[6].width, MORE_W) && close(row[6].height, last.height));
    }

    #[test]
    fn card_layout_widths() {
        // Room to spare: full-size cards (200 + 2 × 6 = 212 wide, 6 + 24 + 124 + 6 = 160 tall),
        // 8 apart, inside 8 px of padding.
        let row = card_layout(3, 1904.0);
        let xs: Vec<f64> = row.iter().map(|c| c.x).collect();
        assert_eq!(xs, vec![8.0, 228.0, 448.0]);
        assert!(row.iter().all(|c| close(c.width, 212.0) && close(c.height, 160.0) && close(c.y, 8.0)));
        // Too narrow for six full cards: the thumbnails shrink so the row fills `max_w` exactly.
        let row = card_layout(6, 800.0);
        let last = row[5];
        assert!(close(last.x + last.width + PAD, 800.0));
        // 800 - (2 × 8 padding + 5 × 8 gaps + 6 × 12 card padding) = 672 for six thumbnails.
        assert!(close(row[0].width, 672.0 / 6.0 + 2.0 * CARD_PAD));
        assert!(close(row[0].height, 2.0 * CARD_PAD + TITLE_H + THUMB_H * 112.0 / THUMB_W));
        assert!(row.windows(2).all(|w| close(w[1].x, w[0].x + w[0].width + GAP)));
    }

    #[test]
    fn the_window_fits_the_row_with_padding() {
        // Three full cards: 8 + 3 × 212 + 2 × 8 + 8 wide, 8 + 160 + 8 tall.
        assert_eq!(row_size(&card_layout(3, 1904.0)), (668.0, 176.0));
        assert_eq!(row_size(&[]), (PAD, PAD));
    }

    #[test]
    fn only_a_report_for_the_cards_on_show_counts() {
        let r = AnchorRect { x: 14.0, y: 38.0, width: 200.0, height: 124.0 };
        assert!(slots_match(&[1, 2], &[(1, r), (2, r)]));
        assert!(!slots_match(&[1, 2], &[(2, r), (1, r)]), "another order: stale");
        assert!(!slots_match(&[1, 2], &[(1, r)]), "another app's cards");
        assert!(!slots_match(&[1, 2], &[]));
    }

    #[test]
    fn slots_convert_to_physical_px() {
        let r = AnchorRect { x: 14.0, y: 38.0, width: 200.0, height: 124.0 };
        assert_eq!(to_physical(r, 1.0), Rect { left: 14, top: 38, right: 214, bottom: 162 });
        assert_eq!(to_physical(r, 1.5), Rect { left: 21, top: 57, right: 321, bottom: 243 });
    }

    #[test]
    fn preview_payload_wire_format() {
        let p = PreviewWindows { key: "k".into(), windows: vec![PreviewWindow { hwnd: 0x1234, title: "T".into(), minimized: true }] };
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            serde_json::json!({ "key": "k", "windows": [{ "hwnd": 4660, "title": "T", "minimized": true }] })
        );
    }
}
