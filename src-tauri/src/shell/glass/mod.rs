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

use anyhow::Context;
use serde::Serialize;
use tauri::{AppHandle, Manager};
use ts_rs::TS;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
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
use crate::config::{Config, DockStyle};
use crate::emit::{ChangeEmitter, SnapshotStore};
use crate::popover::{anchor_to_screen, AnchorRect};
use capture::{frame_touches_dock, Capture, OnFrame};
use render::{Geometry, Renderer, Tint, MAX_TILES};
use scheduler::{Action, GlassScheduler, POLICY};

pub const EVENT: &str = "dock:glass";

/// Payload of `dock:glass` (with a snapshot): whether the glass is drawing behind the dock. While
/// true the dock drops its CSS tint (`data-glass="on"`); false brings the v1 tint back.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct GlassState {
    pub active: bool,
}

// ------------------------------------------------------------------------------------- worker

enum Cmd {
    Pause,
    Resume,
    /// Tile rects in dock-window CSS px (`set_glass_tiles`).
    Tiles(Vec<AnchorRect>),
    #[expect(dead_code, reason = "tint variants (clear, deeper, midnight) are 'later' (v2 spec §2 item 1)")]
    Tint(Tint),
    /// The dock window moved or resized.
    Moved,
    /// Rebuild device, renderer and capture (display or DPI change, lost device).
    Recreate,
    /// Debug: stop rendering and let captures see the dock (`WDA_NONE`), or back.
    Freeze(bool),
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
    /// A frame of the wrong size asked for a rebuild that hasn't run yet.
    rebuild_asked: AtomicBool,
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

/// How long to wait before the `n`th consecutive rebuild after a failure; `None`: stop retrying
/// until a display change, an unlock, a wake-up or a style change asks again.
fn retry_delay(n: u32) -> Option<Duration> {
    match n {
        1 => Some(Duration::from_secs(1)),
        2 => Some(Duration::from_secs(5)),
        3 => Some(Duration::from_secs(30)),
        _ => None,
    }
}

/// The capture callback: copy the crop of frames that touch the dock and wake the worker.
fn frame_callback(shared: Arc<Shared>) -> Arc<OnFrame> {
    Arc::new(move |tex: &ID3D11Texture2D, size: (i32, i32), dirty: Option<&[Rect]>| {
        let mut gpu = shared.gpu();
        let Some(r) = gpu.as_mut() else { return };
        let g = r.geometry();
        if size != g.monitor_size {
            // A resolution change landed before the display-change rebuild.
            drop(gpu);
            if !shared.rebuild_asked.swap(true, Ordering::AcqRel) {
                shared.post(Cmd::Recreate);
            }
            return;
        }
        let forced = shared.need_src.load(Ordering::Acquire);
        let touches = forced || dirty.is_none_or(|d| frame_touches_dock(d, g.dock, g.margin));
        if !touches {
            return;
        }
        r.copy_crop(tex);
        shared.need_src.store(false, Ordering::Release);
        drop(gpu);
        shared.touched();
    })
}

struct Worker {
    /// The dock HWND, as an integer (HWND isn't `Send`).
    dock: isize,
    shared: Arc<Shared>,
    on_frame: Arc<OnFrame>,
    sched: GlassScheduler,
    /// The device, monitor (HMONITOR as an integer) and dock DPI of the current build (`None`:
    /// not built).
    built: Option<(ID3D11Device, isize, u32)>,
    capture: Option<Capture>,
    paused: bool,
    frozen: bool,
    /// The current build has presented (`dock:glass` is active).
    presented: bool,
    tiles: Vec<AnchorRect>,
    tint: Tint,
    deadline: Option<Instant>,
    rebuild_at: Option<Instant>,
    failures: u32,
    /// The swap chain has no current image (just built or resized): render the next crop at once
    /// instead of waiting for the hold rule, so the dock is never left without glass or tint.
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
                        if self.built.is_none() && self.rebuild_at.is_none() {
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
                    Cmd::Moved => moved = true,
                    Cmd::Recreate => {
                        self.shared.rebuild_asked.store(false, Ordering::Release);
                        self.teardown();
                        self.failures = 0;
                        self.rebuild_at = Some(now);
                    }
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
                // Stays urgent if a resize dropped the crop in between.
                self.urgent = !self.render(now);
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

    /// Builds device, renderer and exclusion; the capture follows in `reconcile_capture`.
    fn build(&mut self, now: Instant) {
        self.teardown();
        let built = (|| -> anyhow::Result<_> {
            let (monitor, monitor_rect) = monitor_of(self.hwnd()).context("no monitor for the dock")?;
            let geom = Geometry::new(window_rect(self.hwnd())?, monitor_rect).context("the dock is not on its monitor")?;
            let (dev, ctx) = render::create_device(monitor_rect)?;
            let renderer = Renderer::new(dev.clone(), ctx, self.hwnd(), geom)?;
            Ok((dev, monitor, renderer))
        })();
        match built {
            Ok((dev, monitor, renderer)) => {
                // Before the capture starts, so no frame ever shows the dock itself.
                exclude(self.hwnd(), !self.frozen);
                *self.shared.gpu() = Some(renderer);
                self.built = Some((dev, monitor.0 as isize, dpi_of(self.hwnd())));
                self.shared.need_src.store(true, Ordering::Release);
                self.urgent = true;
                tracing::info!("glass: built for the dock at {:?}", window_rect(self.hwnd()).ok());
                let a = self.sched.on_recreated();
                self.act(a, now);
            }
            Err(e) => self.fail(e, now),
        }
    }

    /// Drops capture, then renderer (which detaches the glass), and withdraws `dock:glass`.
    fn teardown(&mut self) {
        self.capture = None;
        *self.shared.gpu() = None;
        self.built = None;
        self.deadline = None;
        if self.presented {
            self.presented = false;
            emit(false);
        }
    }

    /// The capture runs while built, not paused and not frozen.
    fn reconcile_capture(&mut self, now: Instant) {
        let want = !self.paused && !self.frozen && self.built.is_some();
        if want && self.capture.is_none() {
            let Some((dev, monitor, _)) = &self.built else { return };
            self.shared.need_src.store(true, Ordering::Release);
            match Capture::start(dev, HMONITOR(*monitor as _), self.on_frame.clone()) {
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
            if r.geometry() == geom {
                return;
            }
            r.resize(geom)
        };
        match resized {
            // A fresh crop for the new place, rendered as soon as it arrives (the dock's own
            // repaint delivers a frame).
            Ok(()) => {
                self.shared.need_src.store(true, Ordering::Release);
                self.urgent = true;
            }
            Err(e) => self.fail(e.context("following the dock"), now),
        }
    }

    /// Tiles or tint changed: re-render from the crop we have.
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
                if self.presented {
                    self.presented = false;
                    emit(false);
                }
            }
        }
    }

    /// Renders the current crop; false when there is none yet (the forced next frame brings one).
    fn render(&mut self, now: Instant) -> bool {
        let scale = f64::from(dpi_of(self.hwnd())) / 96.0;
        let tiles: Vec<Rect> = self.tiles.iter().take(MAX_TILES).map(|a| anchor_to_screen(*a, (0, 0), scale)).collect();
        let result = {
            let mut gpu = self.shared.gpu();
            match gpu.as_mut() {
                Some(r) if r.has_crop() => r.render(&self.tint, &tiles),
                _ => return false,
            }
        };
        match result {
            Ok(()) if !self.presented => {
                self.presented = true;
                self.failures = 0;
                emit(true);
                tracing::info!("glass: first frame presented");
            }
            Ok(()) => {}
            Err(e) => self.fail(e.context("rendering"), now),
        }
        true
    }

    /// Any capture or GPU failure: back to the CSS tint, drop everything, retry with backoff.
    fn fail(&mut self, e: anyhow::Error, now: Instant) {
        let lost = render::is_device_lost(&e);
        let a = self.sched.on_failure();
        self.act(a, now);
        self.teardown();
        self.failures += 1;
        // A lost device usually comes back at once (driver update, TDR).
        let delay = if lost && self.failures == 1 { Some(Duration::from_millis(250)) } else { retry_delay(self.failures) };
        self.rebuild_at = delay.map(|d| now + d);
        tracing::warn!(
            "glass: {e:#}; using the CSS tint{}",
            match delay {
                Some(d) => format!(", retrying in {} ms", d.as_millis()),
                None => ", until the display, session or style changes".into(),
            }
        );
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
        rebuild_asked: AtomicBool::new(false),
    });
    let worker = Worker {
        dock: dock.0 as isize,
        shared: shared.clone(),
        on_frame: frame_callback(shared.clone()),
        sched: GlassScheduler::new(POLICY),
        built: None,
        capture: None,
        paused: false,
        frozen: false,
        presented: false,
        tiles: Vec::new(),
        tint: Tint::GLASS,
        deadline: None,
        rebuild_at: None,
        failures: 0,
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

fn emit(active: bool) {
    if let Some(e) = EMITTER.get() {
        e.emit(GlassState { active });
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
enum ShellEffect {
    /// Set (`true`) or clear a pause reason.
    Pause(u8, bool),
    /// Clear a pause reason and rebuild (the device may not survive sleep).
    Wake(u8),
    Rebuild,
}

fn shell_effect(msg: &ShellMsg) -> Option<ShellEffect> {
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
}

static CONTROLLER: Mutex<Controller> = Mutex::new(Controller {
    handle: None,
    ready: false,
    style: DockStyle::Glass,
    in_screenshots: false,
    paused: 0,
    frozen: false,
    tiles: Vec::new(),
});

/// Never held across a join or a wait on another thread (the dock's subclass takes it).
fn controller() -> MutexGuard<'static, Controller> {
    CONTROLLER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts or stops the glass to match the style and the screenshot setting.
fn reconcile() {
    let mut c = controller();
    let want = c.ready && wanted(c.style, c.in_screenshots);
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
                c.handle = Some(h);
                tracing::info!("glass: started");
            }
            Err(e) => tracing::warn!("glass: can't start ({e:#}); using the CSS tint"),
        }
    } else if !want && c.handle.is_some() {
        let why = if c.style != DockStyle::Glass { format!("for the {:?} style", c.style) } else { "to show the dock in screenshots".into() };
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
    emit(false);
    {
        let cfg = app.state::<Mutex<Config>>();
        let cfg = cfg.lock().unwrap_or_else(PoisonError::into_inner);
        let mut c = controller();
        c.ready = true;
        c.style = cfg.style;
        c.in_screenshots = cfg.glass_in_screenshots;
    }
    reconcile();
    #[cfg(debug_assertions)]
    spawn_freeze_window();
    let styles = appearance::subscribe();
    let spawned = std::thread::Builder::new().name("glass-style".into()).spawn(move || {
        for a in styles {
            if std::mem::replace(&mut controller().style, a.style) != a.style {
                reconcile();
            }
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("glass: no style listener: {e}");
    }
    let shell = msgwindow::subscribe();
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
    fn failures_retry_three_times_then_wait_for_an_event() {
        assert_eq!(retry_delay(1), Some(Duration::from_secs(1)));
        assert_eq!(retry_delay(2), Some(Duration::from_secs(5)));
        assert_eq!(retry_delay(3), Some(Duration::from_secs(30)));
        assert_eq!(retry_delay(4), None);
    }

    #[test]
    fn glass_state_is_active_in_json() {
        assert_eq!(serde_json::to_value(GlassState { active: true }).unwrap(), serde_json::json!({ "active": true }));
    }
}
