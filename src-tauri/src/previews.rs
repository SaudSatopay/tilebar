//! Hover window previews (v2 spec §5.8): live DWM thumbnails of an app's windows in a card row
//! above its dock icon.
//!
//! The dock's apps tile decides when (500 ms hover, switch at once, close 300 ms after the pointer
//! leaves; `src/previews/hover.ts`) and calls [`show_previews`]. Rust sizes and places the
//! `preview` window from [`card_layout`] and tells it what to render (`preview:windows`). The
//! webview reports where each card's thumbnail box landed ([`set_preview_slots`]); Rust shows the
//! window on the first report, so it never shows stale cards, and has one [`Thumbnail`] per window
//! registered there. [`hide_previews`] drops every thumbnail.
//!
//! `DwmRegisterThumbnail` takes ~100 ms per window on this PC (D3 gate run 2), so thumbnails are
//! registered and unregistered on a dedicated `previews` worker thread, never on the main thread
//! (final review I-2): the cards show at once and each thumbnail appears when it is ready (its
//! time is logged at debug level). DWM takes a destination window owned by another thread of the
//! process, and a thumbnail is handed between threads with its ownership, as `minanim`'s cache
//! does. At rest the worker blocks on its channel.
//!
//! Lifetimes: every thumbnail is unregistered when the previews hide (every hide path), when its
//! window loses its card (a switch to another app), and at [`stop`]. A registration that finishes
//! after its show is over is dropped at once, and one still queued then is never made. A thumbnail
//! being dropped is hidden first, on the spot, so a queued unregistration can't show through the
//! next show. The decisions are generic over the thumbnail ([`on_show`], [`on_slots`],
//! [`worker_register`], [`on_hide`]), so tests run them against fakes.
//!
//! Like the dock, the preview window never takes activation (`"focusable": false`, so tao applies
//! `WS_EX_NOACTIVATE`) and is shown and hidden with raw `ShowWindow` (`SW_SHOWNA` / `SW_HIDE`),
//! never Tauri's `show()`. Every command here is synchronous, so they all run on the main thread,
//! which owns the window: they are serialized, and they never wait on the worker.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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
fn slots_match<R>(cards: &[isize], slots: &[(isize, R)]) -> bool {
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
    /// Windows whose thumbnail the worker has been asked for (queued or registering), so each
    /// is asked for once.
    requested: Vec<isize>,
    /// Each card's thumbnail box from the latest slot report (physical px, in the preview's client
    /// area): where a thumbnail goes once it is registered.
    slots: Vec<(isize, Rect)>,
}

/// The previews' thumbnails, generic over the thumbnail so tests can fake DWM.
struct State<T> {
    shown: Option<Shown>,
    /// One per card whose thumbnail is registered: `(window, thumbnail)`.
    thumbs: Vec<(isize, T)>,
    /// Bumped by every hide: a registration asked for before it is for a show that is over.
    generation: u64,
    /// [`stop`] ran: nothing shows any more.
    stopped: bool,
}

impl<T> State<T> {
    const fn new() -> Self {
        State { shown: None, thumbs: Vec::new(), generation: 0, stopped: false }
    }

    /// Whether `hwnd`'s thumbnail, asked for during show `generation`, is still wanted: no hide
    /// since, `hwnd` still has a card, and it has no thumbnail yet.
    fn wants(&self, generation: u64, hwnd: isize) -> bool {
        self.generation == generation
            && self.shown.as_ref().is_some_and(|s| s.cards.contains(&hwnd))
            && !self.thumbs.iter().any(|(h, _)| *h == hwnd)
    }
}

static STATE: Mutex<State<Thumbnail>> = Mutex::new(State::new());

fn state() -> MutexGuard<'static, State<Thumbnail>> {
    lock(&STATE)
}

fn lock<T>(m: &Mutex<State<T>>) -> MutexGuard<'_, State<T>> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// [`show_previews`]: the cards are now `cards` (of the app's `all` windows) at `scale`. Windows
/// that keep a card keep their thumbnail and any registration in flight; the other thumbnails are
/// returned, to drop. The window shows at the next slot report unless it is already visible.
fn on_show<T>(st: &mut State<T>, cards: Vec<isize>, all: Vec<isize>, scale: f64) -> Vec<T> {
    let before = st.shown.take();
    let visible = before.as_ref().is_some_and(|s| !s.pending);
    let requested = before.map(|s| s.requested).unwrap_or_default().into_iter().filter(|h| cards.contains(h)).collect();
    let (kept, dropped): (Vec<_>, Vec<_>) = std::mem::take(&mut st.thumbs).into_iter().partition(|(h, _)| cards.contains(h));
    st.thumbs = kept;
    st.shown = Some(Shown { cards, all, scale, pending: !visible, requested, slots: Vec::new() });
    dropped.into_iter().map(|(_, t)| t).collect()
}

/// What a slot report asks of the caller.
#[derive(Debug, PartialEq)]
struct SlotsReported {
    /// Windows to have the worker register, each once, for show `generation`.
    register: Vec<isize>,
    generation: u64,
    /// The first report for these cards: show the window now.
    show_now: bool,
}

/// [`set_preview_slots`]: the boxes (`(window, rect)`, physical px) for the cards on show. Moves
/// the thumbnails that exist (`place`), keeps every box for those still registering, and says
/// which windows to register and whether to show the window. `None` while hidden or for a stale
/// report (other cards).
fn on_slots<T>(st: &mut State<T>, slots: &[(isize, Rect)], place: &dyn Fn(&T, isize, Rect)) -> Option<SlotsReported> {
    let State { shown, thumbs, generation, .. } = st;
    let shown = shown.as_mut()?;
    if !slots_match(&shown.cards, slots) {
        return None;
    }
    shown.slots = slots.to_vec();
    let mut register = Vec::new();
    for &(hwnd, rect) in slots {
        match thumbs.iter().find(|(h, _)| *h == hwnd) {
            Some((_, t)) => place(t, hwnd, rect),
            None if !shown.requested.contains(&hwnd) => {
                shown.requested.push(hwnd);
                register.push(hwnd);
            }
            None => {}
        }
    }
    let show_now = std::mem::replace(&mut shown.pending, false);
    Some(SlotsReported { register, generation: *generation, show_now })
}

/// The worker: registers `hwnd`'s thumbnail for show `generation` with `register` (the slow
/// call, made with no lock held, and not at all for a show that is already over) and places it
/// at its card's latest box. Returns a thumbnail to drop at once: the show ended while it
/// registered (a hide, or a switch took its card), or the window already has one. A failed
/// registration leaves the card empty; the next slot report asks again.
fn worker_register<T>(
    state: &Mutex<State<T>>,
    generation: u64,
    hwnd: isize,
    register: &dyn Fn(isize) -> Option<T>,
    place: &dyn Fn(&T, isize, Rect),
) -> Option<T> {
    if !lock(state).wants(generation, hwnd) {
        return None;
    }
    let registered = register(hwnd);
    let mut st = lock(state);
    let wanted = st.wants(generation, hwnd);
    if st.generation == generation
        && let Some(s) = st.shown.as_mut()
    {
        s.requested.retain(|&h| h != hwnd);
    }
    let thumb = registered?;
    if !wanted {
        return Some(thumb);
    }
    let slot = st.shown.as_ref().and_then(|s| s.slots.iter().find(|(h, _)| *h == hwnd)).map(|&(_, r)| r);
    if let Some(rect) = slot {
        place(&thumb, hwnd, rect);
    }
    st.thumbs.push((hwnd, thumb));
    None
}

/// [`hide_previews`] (and [`stop`]): ends the show. Returns whether anything was on show, and
/// every thumbnail, to drop; registrations still queued or running are dropped when they finish.
fn on_hide<T>(st: &mut State<T>) -> (bool, Vec<T>) {
    st.generation += 1;
    let was_shown = st.shown.take().is_some();
    (was_shown, std::mem::take(&mut st.thumbs).into_iter().map(|(_, t)| t).collect())
}

// ------------------------------------------------------------------------------- the worker

/// Work for the `previews` worker: the slow DWM calls.
enum Job {
    /// Register `hwnd`'s thumbnail on the preview window `dest` for show `generation`.
    Register { generation: u64, dest: isize, hwnd: isize },
    /// Unregister these (already hidden).
    Drop(Vec<Thumbnail>),
}

struct Worker {
    jobs: Sender<Job>,
    /// Closed (a receive fails) once the worker has finished.
    done: Receiver<()>,
}

static WORKER: Mutex<Option<Worker>> = Mutex::new(None);

/// Starts the worker. Without it the thumbnails are registered on the main thread, as before.
fn start_worker() {
    let (jobs, rx) = mpsc::channel::<Job>();
    let (done_tx, done) = mpsc::channel::<()>();
    let spawned = std::thread::Builder::new().name("previews".into()).spawn(move || {
        for job in rx {
            run(job);
        }
        drop(done_tx);
    });
    match spawned {
        Ok(_) => *WORKER.lock().unwrap_or_else(PoisonError::into_inner) = Some(Worker { jobs, done }),
        Err(e) => tracing::warn!("preview: no worker thread ({e}); thumbnails register on the main thread"),
    }
}

/// Hands `job` to the worker, or runs it here if the worker isn't running. Never call it while
/// holding [`STATE`].
fn submit(job: Job) {
    let unsent = match WORKER.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
        Some(w) => w.jobs.send(job).err().map(|e| e.0),
        None => Some(job),
    };
    if let Some(job) = unsent {
        run(job);
    }
}

fn run(job: Job) {
    match job {
        Job::Register { generation, dest, hwnd } => {
            let register = |h: isize| {
                let started = Instant::now();
                let r = Thumbnail::register(HWND(dest as _), HWND(h as _));
                let ms = started.elapsed().as_millis();
                match r {
                    Ok(t) => {
                        tracing::debug!("preview: thumbnail of 0x{h:X} registered in {ms} ms");
                        Some(t)
                    }
                    Err(e) => {
                        // Gone meanwhile, or a window DWM won't draw: its card stays empty.
                        tracing::debug!("preview: no thumbnail for 0x{h:X} ({ms} ms): {e}");
                        None
                    }
                }
            };
            if let Some(late) = worker_register(&STATE, generation, hwnd, &register, &place) {
                tracing::debug!("preview: the thumbnail of 0x{hwnd:X} came after its preview closed; dropped");
                drop(late);
            }
        }
        Job::Drop(thumbs) => drop(thumbs),
    }
}

/// Shows `thumb` (of window `hwnd`) fitted into `rect`.
fn place(thumb: &Thumbnail, hwnd: isize, rect: Rect) {
    if let Err(e) = thumb.set_dest(fit(source_size(thumb, hwnd), rect), true) {
        tracing::debug!("preview: placing the thumbnail of 0x{hwnd:X}: {e}");
    }
}

/// Hides `thumbs` now (one cheap `DwmUpdateThumbnailProperties` each), then has the worker
/// unregister them.
fn release(thumbs: Vec<Thumbnail>) {
    if thumbs.is_empty() {
        return;
    }
    for t in &thumbs {
        let _ = t.set_dest(Rect { left: 0, top: 0, right: 1, bottom: 1 }, false);
    }
    submit(Job::Drop(thumbs));
}

/// At exit: ends any show, unregisters every thumbnail here and now, and stops the worker, waiting
/// a little for a registration in flight (which it then drops).
pub fn stop() {
    let dropped = {
        let mut st = state();
        st.stopped = true;
        on_hide(&mut st).1
    };
    drop(dropped);
    let worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(Worker { jobs, done }) = worker {
        drop(jobs);
        let _ = done.recv_timeout(Duration::from_millis(500));
    }
}

fn window(app: &AppHandle) -> anyhow::Result<WebviewWindow> {
    app.get_webview_window(LABEL).context("preview window missing")
}

/// Keeps the preview window out of Alt+Tab (the popover's subclass) and starts the thumbnail
/// worker. Runs on the main thread.
pub fn setup(app: &App) {
    start_worker();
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
    let cards: Vec<isize> = windows.iter().take(MAX_CARDS).map(|w| w.0).collect();
    let dropped = {
        let mut st = state();
        if st.stopped {
            return Ok(());
        }
        // Windows that keep their card keep their thumbnail (a refresh, or the same app again).
        on_show(&mut st, cards, windows.iter().map(|w| w.0).collect(), scale)
    };
    release(dropped);
    // Placed now, shown on the first slot report for these cards.
    if let Err(e) = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, size.0, size.1, SWP_NOACTIVATE) } {
        tracing::warn!("preview: SetWindowPos failed: {e}");
    }
    publish(app, &payload);
    Ok(())
}

/// The webview's thumbnail boxes for the cards on show: `(hwnd, rect)`, rects in preview-window
/// CSS px. Moves the thumbnails that exist, shows the window on the first report, and has the
/// worker register the missing ones (each appears in its box when ready).
#[tauri::command]
pub fn set_preview_slots(app: AppHandle, slots: Vec<(isize, AnchorRect)>) {
    let Ok(dest) = window(&app).and_then(|w| Ok(w.hwnd()?)) else { return };
    let reported = {
        let mut st = state();
        let Some(scale) = st.shown.as_ref().map(|s| s.scale) else { return };
        let slots: Vec<(isize, Rect)> = slots.iter().map(|&(hwnd, r)| (hwnd, to_physical(r, scale))).collect();
        on_slots(&mut st, &slots, &place)
    };
    let Some(r) = reported else { return };
    if r.show_now {
        let _ = unsafe { ShowWindow(dest, SW_SHOWNA) };
    }
    for hwnd in r.register {
        submit(Job::Register { generation: r.generation, dest: dest.0 as isize, hwnd });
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
    let (was_shown, dropped) = on_hide(&mut state());
    release(dropped);
    if !was_shown {
        return;
    }
    if let Ok(hwnd) = window(app).and_then(|w| Ok(w.hwnd()?)) {
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
    publish(app, &PreviewWindows { key: String::new(), windows: Vec::new() });
}

/// Whether `hwnd` is one of the windows on show: the actions take no other HWND from the webview.
fn is_on_show(hwnd: isize) -> bool {
    state().shown.as_ref().is_some_and(|s| s.all.contains(&hwnd))
}

/// A card was clicked: closes the previews and brings that window to the front (restoring it if
/// minimized), as an app click does.
#[tauri::command]
pub fn preview_activate(app: AppHandle, hwnd: isize) {
    let known = is_on_show(hwnd);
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
    if is_on_show(hwnd) {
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
        assert!(!slots_match::<AnchorRect>(&[1, 2], &[]));
    }

    #[test]
    fn slots_convert_to_physical_px() {
        let r = AnchorRect { x: 14.0, y: 38.0, width: 200.0, height: 124.0 };
        assert_eq!(to_physical(r, 1.0), Rect { left: 14, top: 38, right: 214, bottom: 162 });
        assert_eq!(to_physical(r, 1.5), Rect { left: 21, top: 57, right: 321, bottom: 243 });
    }

    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    /// A thumbnail stand-in: dropping it is unregistering it, recorded in `log`.
    struct FakeThumb {
        hwnd: isize,
        log: Rc<RefCell<Vec<isize>>>,
    }

    impl Drop for FakeThumb {
        fn drop(&mut self) {
            self.log.borrow_mut().push(self.hwnd);
        }
    }

    const BOX: Rect = Rect { left: 14, top: 38, right: 214, bottom: 162 };

    /// A state, the unregistration log, and what was placed where.
    struct Fakes {
        state: Mutex<State<FakeThumb>>,
        unregistered: Rc<RefCell<Vec<isize>>>,
        placed: RefCell<Vec<(isize, Rect)>>,
        registrations: Cell<usize>,
    }

    impl Fakes {
        fn new() -> Self {
            Fakes { state: Mutex::new(State::new()), unregistered: Rc::default(), placed: RefCell::default(), registrations: Cell::new(0) }
        }
        fn thumb(&self, hwnd: isize) -> FakeThumb {
            self.registrations.set(self.registrations.get() + 1);
            FakeThumb { hwnd, log: self.unregistered.clone() }
        }
        fn place(&self) -> impl Fn(&FakeThumb, isize, Rect) + '_ {
            |_, hwnd, rect| self.placed.borrow_mut().push((hwnd, rect))
        }
        /// Shows `cards` and reports a box for each: what the slot report asked for.
        fn show(&self, cards: &[isize]) -> SlotsReported {
            let dropped = on_show(&mut lock(&self.state), cards.to_vec(), cards.to_vec(), 1.0);
            drop(dropped);
            let slots: Vec<(isize, Rect)> = cards.iter().map(|&h| (h, BOX)).collect();
            on_slots(&mut lock(&self.state), &slots, &self.place()).expect("a report for the cards on show")
        }
        /// The worker registering `hwnd` for `generation` with nothing in the way.
        fn register(&self, generation: u64, hwnd: isize) -> Option<FakeThumb> {
            worker_register(&self.state, generation, hwnd, &|h| Some(self.thumb(h)), &self.place())
        }
        fn thumbs(&self) -> Vec<isize> {
            lock(&self.state).thumbs.iter().map(|(h, _)| *h).collect()
        }
    }

    #[test]
    fn slot_reports_show_the_cards_at_once_and_ask_for_each_thumbnail_once() {
        let f = Fakes::new();
        let r = f.show(&[1, 2, 3]);
        assert!(r.show_now, "the cards show at once, before any thumbnail");
        assert_eq!(r.register, vec![1, 2, 3], "registration goes to the worker");
        assert_eq!(f.registrations.get(), 0, "nothing registered on the caller's thread");
        // Another report while the worker is busy asks for nothing again and doesn't re-show.
        let again = on_slots(&mut lock(&f.state), &[(1, BOX), (2, BOX), (3, BOX)], &f.place()).unwrap();
        assert_eq!((again.register.len(), again.show_now), (0, false));
        // Each thumbnail lands in its card's latest box when it is ready.
        let moved = Rect { left: 20, ..BOX };
        on_slots(&mut lock(&f.state), &[(1, moved), (2, BOX), (3, BOX)], &f.place()).unwrap();
        assert!(f.register(r.generation, 1).is_none());
        assert_eq!(*f.placed.borrow(), vec![(1, moved)]);
        // Once registered, a report moves it on the spot.
        on_slots(&mut lock(&f.state), &[(1, BOX), (2, BOX), (3, BOX)], &f.place()).unwrap();
        assert_eq!(f.placed.borrow().last(), Some(&(1, BOX)));
        // A report for other cards (stale) does nothing.
        assert!(on_slots(&mut lock(&f.state), &[(9, BOX)], &f.place()).is_none());
    }

    // Final review I-2: a registration that finishes after the preview closed never shows.
    #[test]
    fn late_registration_after_hide_is_dropped() {
        let f = Fakes::new();
        let r = f.show(&[1, 2]);
        // The worker starts on window 1; the preview closes during DWM's ~100 ms.
        let hide_meanwhile = |h: isize| {
            let (was_shown, gone) = on_hide(&mut lock(&f.state));
            assert!(was_shown);
            drop(gone);
            Some(f.thumb(h))
        };
        let late = worker_register(&f.state, r.generation, 1, &hide_meanwhile, &f.place());
        assert!(late.is_some(), "handed back to be dropped at once");
        drop(late);
        assert_eq!(*f.unregistered.borrow(), vec![1], "unregistered at once");
        assert!(f.placed.borrow().is_empty(), "never placed or shown");
        assert!(f.thumbs().is_empty());
        // Window 2's queued registration isn't even made: its show is over.
        assert!(f.register(r.generation, 2).is_none());
        assert_eq!(f.registrations.get(), 1);
        // Shown again (the same app): a new generation; the old queue's work can't land in it.
        let r2 = f.show(&[1, 2]);
        assert_ne!(r2.generation, r.generation);
        assert_eq!(r2.register, vec![1, 2], "asked for again");
        assert!(f.register(r.generation, 1).is_none(), "stale: not made");
        assert_eq!(f.registrations.get(), 1);
        assert!(f.register(r2.generation, 1).is_none());
        assert_eq!(f.thumbs(), vec![1]);
        // A switch away while window 2 registers: dropped at once too.
        let switch_meanwhile = |h: isize| {
            let gone = on_show(&mut lock(&f.state), vec![7], vec![7], 1.0);
            drop(gone);
            Some(f.thumb(h))
        };
        let late = worker_register(&f.state, r2.generation, 2, &switch_meanwhile, &f.place());
        assert!(late.is_some());
        drop(late);
        assert_eq!(*f.unregistered.borrow(), vec![1, 1, 2], "window 1 lost its card, window 2 came late");
        assert!(f.thumbs().is_empty());
    }

    #[test]
    fn hide_unregisters_all() {
        let f = Fakes::new();
        let r = f.show(&[1, 2, 3]);
        for h in [1, 2, 3] {
            assert!(f.register(r.generation, h).is_none());
        }
        assert_eq!(f.thumbs(), vec![1, 2, 3]);
        let (was_shown, gone) = on_hide(&mut lock(&f.state));
        assert!(was_shown);
        assert_eq!(gone.len(), 3, "every thumbnail goes, to be hidden and unregistered");
        drop(gone);
        assert_eq!(*f.unregistered.borrow(), vec![1, 2, 3]);
        let st = lock(&f.state);
        assert!(st.shown.is_none() && st.thumbs.is_empty());
        drop(st);
        // Hiding again is a no-op.
        let (was_shown, gone) = on_hide(&mut lock(&f.state));
        assert!(!was_shown && gone.is_empty());
        // A failed registration leaves its card empty; the next report asks again.
        let r = f.show(&[4]);
        assert!(worker_register(&f.state, r.generation, 4, &|_| None, &f.place()).is_none());
        let again = on_slots(&mut lock(&f.state), &[(4, BOX)], &f.place()).unwrap();
        assert_eq!(again.register, vec![4]);
    }

    #[test]
    fn a_switch_keeps_the_thumbnails_of_windows_that_keep_their_card() {
        let f = Fakes::new();
        let r = f.show(&[1, 2]);
        for h in [1, 2] {
            f.register(r.generation, h);
        }
        // The same app refreshed with a window gone and a new one: 2 stays, 1 goes, 3 is new.
        let gone = on_show(&mut lock(&f.state), vec![2, 3], vec![2, 3], 1.0);
        assert_eq!(gone.iter().map(|t| t.hwnd).collect::<Vec<_>>(), vec![1]);
        drop(gone);
        assert_eq!(f.thumbs(), vec![2]);
        let r2 = on_slots(&mut lock(&f.state), &[(2, BOX), (3, BOX)], &f.place()).unwrap();
        assert_eq!(r2.register, vec![3], "only the new window");
        assert!(!r2.show_now, "already visible: no re-show");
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
