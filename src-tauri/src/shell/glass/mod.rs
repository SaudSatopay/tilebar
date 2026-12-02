//! Refracting glass behind the dock (v2 spec §5.1), lifted from the glass spike.
//!
//! A D3D11 glass is rendered inside the dock's own HWND, below the WebView2 (`render`), from a
//! Windows.Graphics.Capture session on the dock's monitor (`capture`). The dock is excluded from
//! capture (`WDA_EXCLUDEFROMCAPTURE`), so the capture shows what is behind it. Only frames whose
//! dirty rects touch the dock are copied, and `scheduler` decides when to render: never at rest,
//! and under Task B1's hold rule while the backdrop moves.
//!
//! Threads: one glass worker thread (MTA) owns the scheduler, the capture session and every
//! (re)build; the capture callback only copies crops and wakes it. The CSS tint (v1) stays the
//! fallback: the glass replaces it only while `dock:glass {active: true}`, which is sent after the
//! first frame is presented and withdrawn on any failure, stop or rebuild.
//!
//! Lifecycle ([`setup`] and the hooks below): runs only for the Glass style and while "Show dock in
//! screenshots" is off; pauses (closes the capture session) while the dock is hidden for
//! fullscreen, the session is locked, the display is off or the PC sleeps; rebuilds on a display
//! change, a DPI change and a lost device, and retries a few times after a failure.

pub mod capture;
pub mod render;
pub mod scheduler;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context};
use serde::Serialize;
use tauri::{AppHandle, Manager};
use ts_rs::TS;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};

use super::dock_window;
use super::geometry::Rect;
use super::msgwindow::{self, ShellMsg};
use crate::appearance;
use crate::config::{Config, DockEdge, DockShape, DockStyle};
use crate::emit::{ChangeEmitter, SnapshotStore};
use crate::popover::{anchor_to_screen, AnchorRect};
use capture::{frame_touches_dock, Capture, NoDirtyRegions, OnFrame};
use render::{DeviceRemovedWatch, Geometry, GlassShape, Renderer, Tint, MAX_TILES};
use scheduler::{Action, Failure, GlassScheduler, Recovery, POLICY};

pub const EVENT: &str = "dock:glass";

/// Payload of `dock:glass` (with a snapshot): whether the glass is drawing behind the dock, and
/// the size (dock-window CSS px) it last presented at. While active the dock drops its CSS tint
/// wherever the glass has drawn (`data-glass="on"`, `--glass-width/height`); inactive brings the
/// whole v1 tint back.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, TS)]
#[ts(export)]
pub struct GlassState {
    pub active: bool,
    pub width: f64,
    pub height: f64,
}

impl GlassState {
    pub const INACTIVE: GlassState = GlassState { active: false, width: 0.0, height: 0.0 };

    /// Active, presented for a dock window at `dock` (physical px) at `scale`.
    pub fn presented(dock: Rect, scale: f64) -> GlassState {
        let css = |px: i32| (f64::from(px) / scale * 100.0).round() / 100.0;
        GlassState { active: true, width: css(dock.width()), height: css(dock.height()) }
    }
}

// ------------------------------------------------------------------------------------- worker

enum Cmd {
    Pause,
    Resume,
    /// Tile rects in dock-window CSS px (`set_glass_tiles`).
    Tiles(Vec<AnchorRect>),
    #[expect(dead_code, reason = "tint variants (clear, deeper, midnight) are 'later' (v2 spec §2 item 1)")]
    Tint(Tint),
    /// The dock's shape or edge changed (`dock:appearance`): the outline to draw.
    Shape(GlassShape),
    /// The dock window moved or resized.
    Moved,
    /// Rebuild device, renderer and capture (display or DPI change, lost device).
    Recreate,
    /// Debug: stop rendering and let captures see the dock (`WDA_NONE`), or back.
    Freeze(bool),
    /// The device of build `n` was removed (`DeviceRemovedWatch`), maybe with nothing rendering.
    DeviceRemoved(u64),
    /// Build `n`'s capture delivers frames of another size than its monitor.
    FrameSizeMismatch(u64),
    Stop,
}

#[derive(Default)]
struct Inbox {
    cmds: VecDeque<Cmd>,
    /// A touching frame was copied since the worker last looked.
    touched: bool,
}

struct Shared {
    inbox: Mutex<Inbox>,
    wake: Condvar,
    gpu: Mutex<Option<Renderer>>,
    /// Copy the next frame whatever its dirty rects say: no crop yet, or the dock moved.
    need_src: AtomicBool,
    /// This build's capture already reported a frame-size mismatch.
    mismatch_reported: AtomicBool,
}

impl Shared {
    fn inbox(&self) -> MutexGuard<'_, Inbox> {
        self.inbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn gpu(&self) -> MutexGuard<'_, Option<Renderer>> {
        self.gpu.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn post(&self, cmd: Cmd) {
        self.inbox().cmds.push_back(cmd);
        self.wake.notify_one();
    }

    fn touched(&self) {
        self.inbox().touched = true;
        self.wake.notify_one();
    }

    /// Blocks until a command or a touching frame arrives, or `until` passes. No wake-ups at rest.
    fn wait(&self, until: Option<Instant>) -> (Vec<Cmd>, bool) {
        let mut inbox = self.inbox();
        while inbox.cmds.is_empty() && !inbox.touched {
            match until {
                None => inbox = self.wake.wait(inbox).unwrap_or_else(PoisonError::into_inner),
                Some(t) => {
                    let now = Instant::now();
                    if now >= t {
                        break;
                    }
                    inbox = self.wake.wait_timeout(inbox, t - now).unwrap_or_else(PoisonError::into_inner).0;
                }
            }
        }
        (inbox.cmds.drain(..).collect(), std::mem::take(&mut inbox.touched))
    }
}

/// What a failure means for [`Recovery`].
fn failure_kind(e: &anyhow::Error) -> Failure {
    if e.downcast_ref::<NoDirtyRegions>().is_some() {
        Failure::Unsupported
    } else if render::is_device_lost(e) {
        Failure::DeviceLost
    } else {
        Failure::Other
    }
}

/// How long the dock shows the tint before the glass detaches, so the tint (an IPC event, a React
/// commit and a WebView2 frame away) is on screen first (review M3). About 4 frames at 60 Hz.
const TINT_LEAD: Duration = Duration::from_millis(64);

/// Set once the capture can't report dirty regions: the glass never runs again (fix round 1, I3).
static UNSUPPORTED: AtomicBool = AtomicBool::new(false);

/// The capture callback for build `generation`: copy the crop of frames that touch the dock and
/// wake the worker.
fn frame_callback(shared: Arc<Shared>, generation: u64) -> Arc<OnFrame> {
    Arc::new(move |tex: &ID3D11Texture2D, size: (i32, i32), dirty: &[Rect]| {
        let mut gpu = shared.gpu();
        // A callback still in flight from an older build must not touch the new device (M6).
        let Some(r) = gpu.as_mut().filter(|r| r.generation() == generation) else { return };
        let g = r.geometry();
        if size != g.monitor_size {
            // A resolution change landed before the display-change rebuild, or the frames never
            // match (DPI virtualisation): a failure, with backoff (I4).
            drop(gpu);
            if !shared.mismatch_reported.swap(true, Ordering::AcqRel) {
                shared.post(Cmd::FrameSizeMismatch(generation));
            }
            return;
        }
        let forced = shared.need_src.load(Ordering::Acquire);
        if !forced && !frame_touches_dock(dirty, g.dock, g.margin) {
            return;
        }
        if let Err(e) = r.copy_crop(tex) {
            tracing::warn!("glass: copying the crop failed: {e:#}");
            return;
        }
        shared.need_src.store(false, Ordering::Release);
        drop(gpu);
        shared.touched();
    })
}

struct Worker {
    /// The dock HWND, as an integer (HWND isn't `Send`).
    dock: isize,
    shared: Arc<Shared>,
    sched: GlassScheduler,
    recovery: Recovery,
    /// Bumped at every build; capture callbacks and device-removed signals carry it.
    generation: u64,
    /// The device, monitor (HMONITOR as an integer) and dock DPI of the current build (`None`:
    /// not built).
    built: Option<(ID3D11Device, isize, u32)>,
    capture: Option<Capture>,
    watch: Option<DeviceRemovedWatch>,
    paused: bool,
    frozen: bool,
    /// The current build has presented (`dock:glass` is active).
    presented: bool,
    /// `dock:glass` was just withdrawn: wait [`TINT_LEAD`] before detaching the glass.
    withdrew: bool,
    tiles: Vec<AnchorRect>,
    tint: Tint,
    shape: GlassShape,
    deadline: Option<Instant>,
    rebuild_at: Option<Instant>,
    /// Just built: the visual has no image yet, so the first crop renders at once instead of
    /// waiting for the hold rule.
    urgent: bool,
}

impl Worker {
    fn hwnd(&self) -> HWND {
        HWND(self.dock as _)
    }

    fn run(mut self) {
        // SAFETY: once per thread; WinRT capture and DComp want an MTA here.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        self.rebuild_at = Some(Instant::now());
        loop {
            let wake_at = [self.deadline, self.rebuild_at].into_iter().flatten().min();
            let (cmds, touched) = self.shared.wait(wake_at);
            let now = Instant::now();
            let mut moved = false;
            for cmd in cmds {
                match cmd {
                    Cmd::Stop => {
                        self.teardown();
                        exclude(self.hwnd(), false);
                        return;
                    }
                    Cmd::Pause => self.paused = true,
                    Cmd::Resume => {
                        self.paused = false;
                        // A failure left nothing to resume: an unlock or a fullscreen exit tries
                        // again (a new ladder if it had given up).
                        if self.built.is_none() && self.rebuild_at.is_none() && self.recovery.on_external() {
                            self.rebuild_at = Some(now);
                        }
                    }
                    Cmd::Tiles(t) => {
                        self.tiles = t;
                        self.content_changed(now);
                    }
                    Cmd::Tint(t) => {
                        self.tint = t;
                        self.content_changed(now);
                    }
                    Cmd::Shape(s) => {
                        if std::mem::replace(&mut self.shape, s) != s {
                            self.content_changed(now);
                        }
                    }
                    Cmd::Moved => moved = true,
                    // A display change or a wake: rebuild now. The ladder carries on unless it had
                    // given up.
                    Cmd::Recreate => {
                        if self.recovery.on_external() {
                            self.teardown();
                            self.rebuild_at = Some(now);
                        }
                    }
                    Cmd::DeviceRemoved(g) if g == self.generation && self.built.is_some() => {
                        let lost = windows::core::Error::from(DXGI_ERROR_DEVICE_REMOVED);
                        self.fail(anyhow::Error::from(lost).context("the GPU signalled device removal"), now);
                    }
                    Cmd::FrameSizeMismatch(g) if g == self.generation && self.built.is_some() => {
                        self.fail(anyhow!("the capture's frames don't match the monitor's size"), now);
                    }
                    // Signals from an older build.
                    Cmd::DeviceRemoved(_) | Cmd::FrameSizeMismatch(_) => {}
                    Cmd::Freeze(on) => {
                        self.frozen = on;
                        exclude(self.hwnd(), !on);
                        tracing::info!("glass: {}", if on { "frozen (WDA_NONE)" } else { "unfrozen" });
                    }
                }
            }
            if moved && self.rebuild_at.is_none() {
                self.follow_dock(now);
            }
            if self.rebuild_at.is_some_and(|t| t <= now) {
                self.rebuild_at = None;
                self.build(now);
            }
            self.reconcile_capture(now);
            if touched && self.urgent {
                // Stays urgent if no crop has arrived yet.
                self.urgent = !self.render(now);
                if !self.urgent {
                    self.sched.note_render(now);
                }
            } else if touched {
                let a = self.sched.on_frame(now, true);
                self.act(a, now);
            }
            if self.deadline.is_some_and(|t| t <= now) {
                self.deadline = None;
                let a = self.sched.on_tick(now);
                self.act(a, now);
            }
        }
    }

    /// Builds device, renderer, device-removed watch and exclusion; the capture follows in
    /// `reconcile_capture`.
    fn build(&mut self, now: Instant) {
        self.teardown();
        self.generation += 1;
        let generation = self.generation;
        let built = (|| -> anyhow::Result<_> {
            let (monitor, monitor_rect) = monitor_of(self.hwnd()).context("no monitor for the dock")?;
            let geom = Geometry::new(window_rect(self.hwnd())?, monitor_rect).context("the dock is not on its monitor")?;
            let (dev, ctx) = render::create_device(monitor_rect)?;
            let renderer = Renderer::new(dev.clone(), ctx, self.hwnd(), geom, generation)?;
            Ok((dev, monitor, renderer))
        })();
        match built {
            Ok((dev, monitor, renderer)) => {
                // Before the capture starts, so no frame ever shows the dock itself.
                exclude(self.hwnd(), !self.frozen);
                *self.shared.gpu() = Some(renderer);
                let shared = self.shared.clone();
                let on_removed = Box::new(move || shared.post(Cmd::DeviceRemoved(generation)));
                self.watch = match DeviceRemovedWatch::new(&dev, on_removed) {
                    Ok(w) => Some(w),
                    Err(e) => {
                        tracing::warn!("glass: no device-removed signal ({e:#}); a lost device shows at the next render");
                        None
                    }
                };
                self.built = Some((dev, monitor.0 as isize, dpi_of(self.hwnd())));
                self.shared.need_src.store(true, Ordering::Release);
                self.shared.mismatch_reported.store(false, Ordering::Release);
                self.urgent = true;
                tracing::info!("glass: built for the dock at {:?}", window_rect(self.hwnd()).ok());
                let a = self.sched.on_recreated();
                self.act(a, now);
            }
            Err(e) => self.fail(e, now),
        }
    }

    /// Withdraws `dock:glass` (the whole tint comes back); true if it was active.
    fn withdraw(&mut self) -> bool {
        if !self.presented {
            return false;
        }
        self.presented = false;
        emit_state(GlassState::INACTIVE);
        true
    }

    /// Withdraws `dock:glass`, then drops capture, watch and renderer (which detaches the glass).
    fn teardown(&mut self) {
        let withdrew = self.withdraw() | std::mem::take(&mut self.withdrew);
        self.capture = None;
        self.watch = None;
        if withdrew && self.shared.gpu().is_some() {
            std::thread::sleep(TINT_LEAD);
        }
        *self.shared.gpu() = None;
        self.built = None;
        self.deadline = None;
        self.urgent = false;
    }

    /// The capture runs while built, not paused and not frozen.
    fn reconcile_capture(&mut self, now: Instant) {
        let want = !self.paused && !self.frozen && self.built.is_some();
        if want && self.capture.is_none() {
            let Some((dev, monitor, _)) = &self.built else { return };
            self.shared.need_src.store(true, Ordering::Release);
            let on_frame = frame_callback(self.shared.clone(), self.generation);
            match Capture::start(dev, HMONITOR(*monitor as _), on_frame) {
                Ok(c) => {
                    self.capture = Some(c);
                    tracing::info!("glass: capture started");
                }
                Err(e) => self.fail(e.context("starting the capture"), now),
            }
        } else if !want && self.capture.is_some() {
            self.capture = None;
            tracing::info!("glass: capture closed (paused)");
        }
    }

    /// The dock moved or resized: follow it, or rebuild after a DPI or monitor change.
    fn follow_dock(&mut self, now: Instant) {
        let Some((_, monitor, dpi)) = &self.built else { return };
        let (monitor, dpi) = (*monitor, *dpi);
        let current = monitor_of(self.hwnd());
        if dpi_of(self.hwnd()) != dpi || current.map(|m| m.0.0 as isize) != Some(monitor) {
            tracing::info!("glass: the dock changed DPI or monitor; rebuilding");
            self.teardown();
            self.rebuild_at = Some(now);
            return;
        }
        let Some(geom) = current.and_then(|(_, m)| Geometry::new(window_rect(self.hwnd()).ok()?, m)) else { return };
        let resized = {
            let mut gpu = self.shared.gpu();
            let Some(r) = gpu.as_mut() else { return };
            let old = r.geometry();
            if old == geom {
                return;
            }
            let size_changed = (old.dock.width(), old.dock.height()) != (geom.dock.width(), geom.dock.height());
            r.resize(geom).map(|()| size_changed)
        };
        match resized {
            Ok(size_changed) => {
                // A fresh crop for the new place, rendered under the hold rule (a pure move keeps
                // its image: M2).
                self.shared.need_src.store(true, Ordering::Release);
                // A new size: re-render the last crop at it right away. Meanwhile the CSS tints
                // whatever lies past the size the glass last presented at (I5).
                if size_changed && self.render(now) {
                    self.sched.note_render(now);
                }
            }
            Err(e) => self.fail(e.context("following the dock"), now),
        }
    }

    /// Tiles, tint or shape changed: re-render from the crop we have.
    fn content_changed(&mut self, now: Instant) {
        if self.shared.gpu().as_ref().is_some_and(Renderer::has_crop) {
            let a = self.sched.on_frame(now, true);
            self.act(a, now);
        }
    }

    fn act(&mut self, action: Action, now: Instant) {
        match action {
            Action::Nothing | Action::Resume => {}
            Action::ArmTimer(d) => self.deadline = Some(now + d),
            Action::Render => {
                self.render(now);
            }
            Action::FallBackToTint => {
                if self.withdraw() {
                    self.withdrew = true;
                }
            }
        }
    }

    /// Renders the current crop and reports the size it presented at; false when there is no
    /// crop yet (the forced next frame brings one).
    fn render(&mut self, now: Instant) -> bool {
        let scale = f64::from(dpi_of(self.hwnd())) / 96.0;
        let tiles: Vec<Rect> = self.tiles.iter().take(MAX_TILES).map(|a| anchor_to_screen(*a, (0, 0), scale)).collect();
        let result = {
            let mut gpu = self.shared.gpu();
            match gpu.as_mut() {
                Some(r) if r.has_crop() => r.render(&self.tint, &tiles, self.shape).map(|()| r.geometry()),
                _ => return false,
            }
        };
        match result {
            Ok(geom) => {
                emit_state(GlassState::presented(geom.dock, scale));
                if !self.presented {
                    self.presented = true;
                    self.recovery.on_presented(now);
                    tracing::info!("glass: first frame presented");
                }
            }
            Err(e) => self.fail(e.context("rendering"), now),
        }
        true
    }

    /// Any capture or GPU failure: back to the CSS tint at once, drop everything, and rebuild on
    /// [`Recovery`]'s schedule (1 s, 5 s, 30 s, then give up).
    fn fail(&mut self, e: anyhow::Error, now: Instant) {
        let kind = failure_kind(&e);
        let a = self.sched.on_failure();
        self.act(a, now);
        self.teardown();
        let delay = self.recovery.on_failure(now, kind);
        self.rebuild_at = delay.map(|d| now + d);
        if self.recovery.gave_up() {
            // Given up on the tint: let screenshots see the dock again (M9). A build re-excludes.
            exclude(self.hwnd(), false);
        }
        match (kind, delay) {
            (Failure::Unsupported, _) => {
                if !UNSUPPORTED.swap(true, Ordering::AcqRel) {
                    tracing::warn!("glass: {e:#}; the dock keeps the CSS tint");
                }
            }
            (_, Some(d)) => tracing::warn!("glass: {e:#}; using the CSS tint, retrying in {} ms", d.as_millis()),
            (_, None) => tracing::warn!("glass: {e:#}; giving up until the display, style, session or power changes"),
        }
    }
}

/// The running glass: a handle to its worker thread.
pub struct GlassHandle {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl GlassHandle {
    /// Closes the capture session; the glass keeps its last image.
    pub fn pause(&self) {
        self.shared.post(Cmd::Pause);
    }

    /// Reopens the capture session (and rebuilds if a failure left nothing to resume).
    pub fn resume(&self) {
        self.shared.post(Cmd::Resume);
    }

    /// The tile rects in dock-window CSS px, for the softer blur under tiles. Kept in CSS px so a
    /// DPI change needs no new report.
    pub fn set_tiles(&self, tiles: Vec<AnchorRect>) {
        self.shared.post(Cmd::Tiles(tiles));
    }

    #[expect(dead_code, reason = "tint variants (clear, deeper, midnight) are 'later' (v2 spec §2 item 1)")]
    pub fn set_tint(&self, tint: Tint) {
        self.shared.post(Cmd::Tint(tint));
    }

    /// The dock's shape and edge: the full-width bar's glass is square and unlit on the screen
    /// edge's side (v2 spec §5.5).
    pub fn set_shape(&self, shape: GlassShape) {
        self.shared.post(Cmd::Shape(shape));
    }

    /// The dock window moved or resized.
    pub fn dock_moved(&self) {
        self.shared.post(Cmd::Moved);
    }

    /// Rebuild device, renderer and capture.
    pub fn recreate(&self) {
        self.shared.post(Cmd::Recreate);
    }

    /// Debug: stop rendering and let captures see the dock (`WDA_NONE`), or go back.
    pub fn freeze(&self, on: bool) {
        self.shared.post(Cmd::Freeze(on));
    }

    /// Stops the worker: the capture closes, the glass detaches, the exclusion is lifted and
    /// `dock:glass` goes inactive. Returns once the worker has finished.
    pub fn stop(mut self) {
        self.join();
    }

    fn join(&mut self) {
        if let Some(t) = self.thread.take() {
            self.shared.post(Cmd::Stop);
            if t.join().is_err() {
                tracing::error!("glass: the worker panicked");
            }
        }
    }
}

impl Drop for GlassHandle {
    fn drop(&mut self) {
        self.join();
    }
}

/// Starts the glass behind `dock` (on `monitor`): a worker thread builds the device, renderer and
/// capture, and `dock:glass` turns active once the first frame is presented. Failures fall back
/// to the CSS tint inside the worker; only a thread that can't start is an error.
pub fn start(dock: HWND, monitor: HMONITOR) -> anyhow::Result<GlassHandle> {
    let shared = Arc::new(Shared {
        inbox: Mutex::new(Inbox::default()),
        wake: Condvar::new(),
        gpu: Mutex::new(None),
        need_src: AtomicBool::new(true),
        mismatch_reported: AtomicBool::new(false),
    });
    let worker = Worker {
        dock: dock.0 as isize,
        shared: shared.clone(),
        sched: GlassScheduler::new(POLICY),
        recovery: Recovery::new(),
        generation: 0,
        built: None,
        capture: None,
        watch: None,
        paused: false,
        frozen: false,
        presented: false,
        withdrew: false,
        tiles: Vec::new(),
        tint: Tint::GLASS,
        shape: GlassShape::default(),
        deadline: None,
        rebuild_at: None,
        urgent: false,
    };
    let _ = monitor; // the worker re-reads the dock's monitor at every build
    let thread = std::thread::Builder::new().name("glass".into()).spawn(move || worker.run())?;
    Ok(GlassHandle { shared, thread: Some(thread) })
}

// ---------------------------------------------------------------------------------- helpers

fn window_rect(hwnd: HWND) -> anyhow::Result<Rect> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r) }.context("GetWindowRect")?;
    Ok(r.into())
}

fn monitor_of(hwnd: HWND) -> Option<(HMONITOR, Rect)> {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(mon, &mut mi).as_bool().then(|| (mon, mi.rcMonitor.into()))
    }
}

fn dpi_of(hwnd: HWND) -> u32 {
    match unsafe { GetDpiForWindow(hwnd) } {
        0 => 96,
        dpi => dpi,
    }
}

/// Hides the dock from every capture (so ours sees what is behind it), or shows it again.
fn exclude(dock: HWND, on: bool) {
    let affinity = if on { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
    if let Err(e) = unsafe { SetWindowDisplayAffinity(dock, affinity) } {
        tracing::warn!("glass: SetWindowDisplayAffinity({}) failed: {e}", if on { "exclude" } else { "none" });
    }
}

static EMITTER: OnceLock<ChangeEmitter<GlassState>> = OnceLock::new();

fn emit_state(state: GlassState) {
    if let Some(e) = EMITTER.get() {
        e.emit(state);
    }
}

// ------------------------------------------------------------------------------- lifecycle

/// Why the capture is paused (bits); it runs only while none is set.
mod pause {
    pub const FULLSCREEN: u8 = 1;
    pub const LOCKED: u8 = 2;
    pub const DISPLAY_OFF: u8 = 4;
    pub const ASLEEP: u8 = 8;
}

/// `WTS_SESSION_LOCK` / `WTS_SESSION_UNLOCK`.
const WTS_SESSION_LOCK: u32 = 0x7;
const WTS_SESSION_UNLOCK: u32 = 0x8;
/// `PBT_APMSUSPEND`, `PBT_APMRESUMESUSPEND`, `PBT_APMRESUMEAUTOMATIC`.
const PBT_APMSUSPEND: u32 = 0x4;
const PBT_APMRESUMESUSPEND: u32 = 0x7;
const PBT_APMRESUMEAUTOMATIC: u32 = 0x12;

/// Whether the glass runs for this style and screenshot setting: only the Glass style, and not
/// while the dock must show in screenshots (it can't capture behind itself without the
/// exclusion, v2 spec §5.1 step 7).
pub fn wanted(style: DockStyle, in_screenshots: bool) -> bool {
    style == DockStyle::Glass && !in_screenshots
}

/// What a shell message means for the glass.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ShellEffect {
    /// Set (`true`) or clear a pause reason.
    Pause(u8, bool),
    /// Clear a pause reason and rebuild (the device may not survive sleep).
    Wake(u8),
    Rebuild,
}

/// `ShellMsg::IconSizeChanged` (S / M / L) is ignored: the dock window resizes and the glass
/// follows it ([`dock_moved`]) without rebuilding its device.
pub(crate) fn shell_effect(msg: &ShellMsg) -> Option<ShellEffect> {
    match *msg {
        ShellMsg::DisplayChanged => Some(ShellEffect::Rebuild),
        ShellMsg::Session(WTS_SESSION_LOCK) => Some(ShellEffect::Pause(pause::LOCKED, true)),
        ShellMsg::Session(WTS_SESSION_UNLOCK) => Some(ShellEffect::Pause(pause::LOCKED, false)),
        ShellMsg::Power(PBT_APMSUSPEND) => Some(ShellEffect::Pause(pause::ASLEEP, true)),
        ShellMsg::Power(PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC) => Some(ShellEffect::Wake(pause::ASLEEP)),
        ShellMsg::DisplayState(state) => Some(ShellEffect::Pause(pause::DISPLAY_OFF, state == msgwindow::DISPLAY_OFF)),
        _ => None,
    }
}

struct Controller {
    handle: Option<GlassHandle>,
    /// [`setup`] ran: the dock is shown.
    ready: bool,
    style: DockStyle,
    in_screenshots: bool,
    paused: u8,
    frozen: bool,
    tiles: Vec<AnchorRect>,
    shape: GlassShape,
}

static CONTROLLER: Mutex<Controller> = Mutex::new(Controller {
    handle: None,
    ready: false,
    style: DockStyle::Glass,
    in_screenshots: false,
    paused: 0,
    frozen: false,
    tiles: Vec::new(),
    shape: GlassShape { shape: DockShape::Pill, edge: DockEdge::Bottom },
});

/// Never held across a join or a wait on another thread (the dock's subclass takes it).
fn controller() -> MutexGuard<'static, Controller> {
    CONTROLLER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts or stops the glass to match the style and the screenshot setting.
/// Serializes [`reconcile`] across its stop and start, so a stopping worker's last
/// `WDA_NONE` can't land after a new worker's exclusion (M4). Never taken by the dock subclass.
static LIFECYCLE: Mutex<()> = Mutex::new(());

fn reconcile() {
    let _lifecycle = LIFECYCLE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut c = controller();
    let want = c.ready && wanted(c.style, c.in_screenshots) && !UNSUPPORTED.load(Ordering::Acquire);
    if want && c.handle.is_none() {
        let dock = dock_window::hwnd();
        if dock.is_invalid() {
            return;
        }
        let monitor = unsafe { MonitorFromWindow(dock, MONITOR_DEFAULTTONEAREST) };
        match start(dock, monitor) {
            Ok(h) => {
                if c.paused != 0 {
                    h.pause();
                }
                if c.frozen {
                    h.freeze(true);
                }
                h.set_tiles(c.tiles.clone());
                h.set_shape(c.shape);
                c.handle = Some(h);
                tracing::info!("glass: started");
            }
            Err(e) => tracing::warn!("glass: can't start ({e:#}); using the CSS tint"),
        }
    } else if !want && c.handle.is_some() {
        let why = if c.style != DockStyle::Glass {
            format!("for the {:?} style", c.style)
        } else if c.in_screenshots {
            "to show the dock in screenshots".into()
        } else {
            "for good (no dirty regions)".into()
        };
        let handle = c.handle.take();
        drop(c);
        tracing::info!("glass: stopped {why}");
        if let Some(h) = handle {
            h.stop();
        }
    }
}

fn set_paused(reason: u8, on: bool) {
    let mut guard = controller();
    let c = &mut *guard;
    let before = c.paused;
    if on { c.paused |= reason } else { c.paused &= !reason }
    if let Some(h) = &c.handle {
        match (before == 0, c.paused == 0) {
            (true, false) => h.pause(),
            (false, true) => h.resume(),
            _ => {}
        }
    }
}

/// Starts the glass (after the dock is first shown) and follows the style, the session, power
/// and display changes from then on.
pub fn setup(app: &AppHandle) {
    let _ = EMITTER.set(ChangeEmitter::new(app.clone(), EVENT, app.state::<SnapshotStore>().inner().clone()));
    emit_state(GlassState::INACTIVE);
    // Subscribe before reading the config, so no change falls in between (M10).
    let styles = appearance::subscribe();
    let shell = msgwindow::subscribe();
    // The config lock is released before the controller is taken: the controller stays a leaf
    // lock (the dock subclass takes it on the UI thread).
    let (style, in_screenshots, shape) = {
        let cfg = app.state::<Mutex<Config>>();
        let cfg = cfg.lock().unwrap_or_else(PoisonError::into_inner);
        (cfg.style, cfg.glass_in_screenshots, GlassShape { shape: cfg.shape, edge: cfg.edge })
    };
    {
        let mut c = controller();
        c.ready = true;
        c.style = style;
        c.in_screenshots = in_screenshots;
        c.shape = shape;
    }
    reconcile();
    #[cfg(debug_assertions)]
    spawn_freeze_window();
    let spawned = std::thread::Builder::new().name("glass-style".into()).spawn(move || {
        for a in styles {
            if appearance_changed(&a) {
                reconcile();
            }
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("glass: no style listener: {e}");
    }
    let spawned = std::thread::Builder::new().name("glass-shell".into()).spawn(move || {
        for msg in shell {
            match shell_effect(&msg) {
                Some(ShellEffect::Pause(reason, on)) => set_paused(reason, on),
                Some(ShellEffect::Wake(reason)) => {
                    set_paused(reason, false);
                    if let Some(h) = &controller().handle {
                        h.recreate();
                    }
                }
                Some(ShellEffect::Rebuild) => {
                    if let Some(h) = &controller().handle {
                        h.recreate();
                    }
                }
                None => {}
            }
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("glass: no shell listener: {e}");
    }
}

/// Follows an appearance change: a new shape or edge goes to the running glass (and is kept for
/// the next start); returns whether the style changed, so the caller reconciles.
fn appearance_changed(a: &appearance::Appearance) -> bool {
    let shape = GlassShape { shape: a.shape, edge: a.edge };
    let mut c = controller();
    if std::mem::replace(&mut c.shape, shape) != shape
        && let Some(h) = &c.handle
    {
        h.set_shape(shape);
    }
    std::mem::replace(&mut c.style, a.style) != a.style
}

/// The config may have changed "Show dock in screenshots" (Settings): start or stop to match.
pub fn config_changed(app: &AppHandle) {
    let in_screenshots = {
        let cfg = app.state::<Mutex<Config>>();
        let cfg = cfg.lock().unwrap_or_else(PoisonError::into_inner);
        cfg.glass_in_screenshots
    };
    let changed = std::mem::replace(&mut controller().in_screenshots, in_screenshots) != in_screenshots;
    if changed {
        reconcile();
    }
}

/// The fullscreen watcher hid (`true`) or showed the dock.
pub fn set_dock_hidden(hidden: bool) {
    set_paused(pause::FULLSCREEN, hidden);
}

/// The dock window moved or resized (its subclass, `WM_WINDOWPOSCHANGED`). Cheap: posts to the
/// worker.
pub fn dock_moved() {
    if let Some(h) = &controller().handle {
        h.dock_moved();
    }
}

/// The dock's tile rects, in dock-window CSS px (`useGlassTiles`), for the softer blur under tiles.
#[tauri::command]
pub fn set_glass_tiles(rects: Vec<AnchorRect>) {
    let rects: Vec<AnchorRect> = rects
        .into_iter()
        .filter(|r| [r.x, r.y, r.width, r.height].iter().all(|v| v.is_finite()) && r.width > 0.0 && r.height > 0.0)
        .take(MAX_TILES)
        .collect();
    let mut c = controller();
    if c.tiles == rects {
        return;
    }
    c.tiles = rects.clone();
    if let Some(h) = &c.handle {
        h.set_tiles(rects);
    }
}

/// Debug builds only: freeze the glass and let screenshots see the dock (`on`), or go back
/// (v2 spec §5.1 step 7, for live checks).
#[tauri::command]
pub fn glass_freeze(on: bool) -> Result<(), String> {
    if !cfg!(debug_assertions) {
        return Err("glass_freeze is only available in debug builds".into());
    }
    freeze(on);
    Ok(())
}

fn freeze(on: bool) {
    let mut c = controller();
    c.frozen = on;
    if let Some(h) = &c.handle {
        h.freeze(on);
    }
}

/// Debug builds: a message-only window named `TILEBAR_GLASS_FREEZE` (v2 spec §5.1 step 7), so a
/// live check can freeze the glass from outside (`scripts/glass-freeze.ps1`): `WM_APP + 1`
/// freezes (stop rendering, `WDA_NONE`), `WM_APP + 2` unfreezes. It sleeps in `GetMessageW`.
#[cfg(debug_assertions)]
fn spawn_freeze_window() {
    use windows::core::w;
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW, HWND_MESSAGE, MSG, WINDOW_EX_STYLE,
        WINDOW_STYLE, WM_APP, WNDCLASSW,
    };

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            m if m == WM_APP + 1 || m == WM_APP + 2 => {
                // A panic must not cross the extern "system" boundary.
                let on = m == WM_APP + 1;
                if std::panic::catch_unwind(|| freeze(on)).is_err() {
                    tracing::error!("glass: freeze panicked");
                }
                LRESULT(1)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }
    let spawned = std::thread::Builder::new().name("glass-freeze".into()).spawn(|| unsafe {
        let class = w!("TILEBAR_GLASS_FREEZE");
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let created = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            class,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        );
        if let Err(e) = created {
            tracing::warn!("glass: no TILEBAR_GLASS_FREEZE window: {e}");
            return;
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("glass: no TILEBAR_GLASS_FREEZE thread: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glass_runs_only_for_the_glass_style_without_screenshots() {
        assert!(wanted(DockStyle::Glass, false));
        assert!(!wanted(DockStyle::Glass, true));
        assert!(!wanted(DockStyle::SolidBlack, false));
        assert!(!wanted(DockStyle::SolidWhite, false));
    }

    #[test]
    fn lock_display_and_sleep_pause_the_capture_and_display_changes_rebuild() {
        assert_eq!(shell_effect(&ShellMsg::Session(WTS_SESSION_LOCK)), Some(ShellEffect::Pause(pause::LOCKED, true)));
        assert_eq!(shell_effect(&ShellMsg::Session(WTS_SESSION_UNLOCK)), Some(ShellEffect::Pause(pause::LOCKED, false)));
        assert_eq!(shell_effect(&ShellMsg::DisplayState(msgwindow::DISPLAY_OFF)), Some(ShellEffect::Pause(pause::DISPLAY_OFF, true)));
        assert_eq!(shell_effect(&ShellMsg::DisplayState(1)), Some(ShellEffect::Pause(pause::DISPLAY_OFF, false)));
        // Dimmed (2) still shows the desktop.
        assert_eq!(shell_effect(&ShellMsg::DisplayState(2)), Some(ShellEffect::Pause(pause::DISPLAY_OFF, false)));
        assert_eq!(shell_effect(&ShellMsg::Power(PBT_APMSUSPEND)), Some(ShellEffect::Pause(pause::ASLEEP, true)));
        assert_eq!(shell_effect(&ShellMsg::Power(PBT_APMRESUMEAUTOMATIC)), Some(ShellEffect::Wake(pause::ASLEEP)));
        assert_eq!(shell_effect(&ShellMsg::DisplayChanged), Some(ShellEffect::Rebuild));
        assert_eq!(shell_effect(&ShellMsg::Foreground(1)), None);
    }

    #[test]
    fn failures_are_classified_for_the_backoff() {
        assert_eq!(failure_kind(&anyhow::Error::new(NoDirtyRegions).context("starting the capture")), Failure::Unsupported);
        let lost = anyhow::Error::from(windows::core::Error::from(DXGI_ERROR_DEVICE_REMOVED));
        assert_eq!(failure_kind(&lost.context("the GPU signalled device removal")), Failure::DeviceLost);
        assert_eq!(failure_kind(&anyhow!("the capture's frames don't match the monitor's size")), Failure::Other);
    }

    #[test]
    fn glass_state_carries_the_presented_size_in_css_px() {
        assert_eq!(
            serde_json::to_value(GlassState::INACTIVE).unwrap(),
            serde_json::json!({ "active": false, "width": 0.0, "height": 0.0 })
        );
        // A 1500 × 90 px dock window at 150 %.
        let s = GlassState::presented(Rect { left: 210, top: 981, right: 1710, bottom: 1071 }, 1.5);
        assert_eq!(serde_json::to_value(s).unwrap(), serde_json::json!({ "active": true, "width": 1000.0, "height": 60.0 }));
        assert_eq!(GlassState::presented(Rect { left: 0, top: 0, right: 1235, bottom: 60 }, 1.25).width, 988.0);
    }
}
