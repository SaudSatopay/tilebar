//! The dock-drawn minimize animation (v2 spec §5.7): a DWM thumbnail of the window flies into
//! its dock icon while Windows fades the real window in place.
//!
//! Windows won't aim its own minimize flight at a third-party dock on this build (measured in a
//! spike), but answering `HSHELL_GETMINRECT` switches the flight
//! off (the window fades in place instead). So a dedicated thread, not the shell message thread
//! (which hosts the taskbar guard), owns:
//! - a hidden window registered with `RegisterShellHookWindow`, which answers GETMINRECT for a
//!   window the dock tracks, only when the dock can draw the flight right now ([`should_answer`]);
//! - a topmost, click-through, non-activating overlay over the dock's monitor, shown only while
//!   animating and excluded from screen capture, which hosts one DWM [`Thumbnail`] per flight.
//!
//! At GETMINRECT the window is already in its new state (gate run 1): iconic means it is being
//! minimized ([`transition`]). Windows keeps the real window as it was until the answer comes, so:
//! - **Minimize:** the thumbnail is registered and placed exactly over the window while the
//!   overlay is still hidden, the overlay is shown, and one frame later (DWM has composed it) the
//!   answer goes back; the real window then vanishes under its own thumbnail, which moves and
//!   shrinks into the icon over [`MINIMIZE_MS`], ease-in, fading out over its last third (one
//!   `DwmUpdateThumbnailProperties` per frame, paced by `DwmFlush`).
//! - **Restore** ([`HOLD_RESTORE`]): the thumbnail grows from the icon to the window over
//!   [`RESTORE_MS`] first, and only then is the answer sent, so the window appears as the grow
//!   ends. The hold has a hard deadline and sleep-based pacing: another app is waiting on it.
//!
//! At rest the thread blocks in `GetMessageW`. The shell message window keeps returning 0.
//!
//! **Gate first** (v2 plan D3 step 1): until the live gate has passed ([`GATE_GO`]) the thread
//! isn't even started. `TILEBAR_MINANIM_GATE=1` runs the gate: it answers and flies whatever the
//! setting says, logs per-step timings and leaves the overlay capturable so frame grabs can see
//! it. Results go in the log.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromRect, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowPlacement, GetWindowRect,
    IsIconic, IsWindow, MsgWaitForMultipleObjectsEx, HSHELL_HIGHBIT, HSHELL_WINDOWACTIVATED, HSHELL_WINDOWDESTROYED,
    MWMO_INPUTAVAILABLE, QS_ALLINPUT,
    IsWindowVisible, PeekMessageW, RegisterClassExW, RegisterShellHookWindow, RegisterWindowMessageW, SetLayeredWindowAttributes,
    SetWindowDisplayAffinity, SetWindowPos, ShowWindow, SystemParametersInfoW, ANIMATIONINFO, HSHELL_GETMINRECT, HTTRANSPARENT,
    HWND_TOPMOST, LWA_ALPHA, MSG, PM_REMOVE, SPI_GETANIMATION, SPI_GETCLIENTAREAANIMATION, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SW_SHOWNA,
    SW_HIDE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WDA_EXCLUDEFROMCAPTURE, WINDOWPLACEMENT, WM_NCHITTEST, WM_QUIT, WNDCLASSEXW,
    WPF_RESTORETOMAXIMIZED, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use super::dock_window;
use super::geometry::Rect;
use super::thumbs::{ThumbProps, Thumbnail};
use crate::apps::AppsService;
use crate::config::{Config, APP_NAME};
use crate::popover::{anchor_to_screen, AnchorRect};

/// The minimize flight's length (v2 spec §10: 250 ms).
pub const MINIMIZE_MS: u64 = 250;
/// The held restore's grow.
pub const RESTORE_MS: u64 = 200;
/// The held restore answers by this long after [`RESTORE_MS`] at the latest, whatever happens.
const RESTORE_SLACK_MS: u64 = 50;
/// Frame pacing during the held restore: a sleep, not `DwmFlush`, which can stall (display off,
/// secure desktop) while another app waits on the answer.
const HOLD_FRAME: Duration = Duration::from_millis(8);
/// How long a minimize's answer waits for DWM to compose its first frame: one 60 Hz frame, shared
/// by a burst of minimizes ([`minimize_answer_wait`]). Spent drawing the other flights, not asleep.
const FIRST_FRAME_WAIT: Duration = Duration::from_millis(17);
/// Minimizes answered within this of the previous answer belong to the same burst (Win+M).
const BURST_GAP: Duration = Duration::from_millis(50);
/// The animation loop's frame: about two updates per 60 Hz composition, so every composition sees
/// a new position. Waited with `MsgWaitForMultipleObjectsEx`, which wakes at once for a sent
/// GETMINRECT, never with `DwmFlush`, which can stall while an app waits on the answer.
const FRAME: Duration = Duration::from_millis(8);
/// How many recently active windows keep a thumbnail registered ahead of time.
const THUMB_CACHE: usize = 8;
/// A window that activated before the dock tracked it (the apps service adds a new window 40 ms
/// or more later) is re-checked this long after, up to [`RECHECKS`] times, then cached.
const RECHECK_AFTER: Duration = Duration::from_millis(100);
const RECHECKS: u8 = 3;
/// Whether the live gate passed (`spike-minrect.md`): the flight reads as "into the icon" and
/// starts within a frame of Windows' fade. Until then GETMINRECT is never answered outside the
/// gate, so Windows' own minimize animation plays, and the Settings switch is disabled ("Not
/// available yet", `SettingsView::minimize_animation_available`) and ignored by
/// `update_settings`. Go: set true (the switch becomes available). No-go: leave false and set
/// `Config::minimize_animation`'s default to false.
pub const GATE_GO: bool = false;
/// Whether the restore's GETMINRECT is answered after a grow animation (held for [`RESTORE_MS`]).
/// Gate run 1 showed that Windows keeps the window as it was until the answer arrives, without
/// hanging the app (`spike-minrect.md`). Like everything here, it only runs once [`GATE_GO`] (or
/// in the gate).
const HOLD_RESTORE: bool = true;
/// The env var that turns on the live gate (`1`).
const GATE_ENV: &str = "TILEBAR_MINANIM_GATE";
/// The key under which the apps tile reports the visible apps area (`src/widgets/apps/iconRects.ts`).
const APPS_AREA_KEY: &str = "";

/// Where a window of app `key` flies to: its icon's rect, or, for an icon scrolled out of the
/// visible `apps_area`, the icon's size moved onto the nearest visible edge of that area. An
/// unknown key lands on the area's center (callers don't animate those: [`should_answer`]).
pub fn target_rect(icons: &HashMap<String, Rect>, key: &str, apps_area: Rect) -> Rect {
    let Some(&icon) = icons.get(key) else {
        let (x, y) = (apps_area.left + apps_area.width() / 2, apps_area.top + apps_area.height() / 2);
        return Rect { left: x, top: y, right: x, bottom: y };
    };
    let left = icon.left.min(apps_area.right - icon.width()).max(apps_area.left);
    Rect { left, right: left + icon.width(), ..icon }
}

/// The thumbnail's rect at eased progress `t` (0 = `from`, 1 = `to`), each edge interpolated.
pub fn frame_rect(from: Rect, to: Rect, t: f64) -> Rect {
    let t = if t.is_nan() { 0.0 } else { t.clamp(0.0, 1.0) };
    let lerp = |a: i32, b: i32| (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round() as i32;
    Rect {
        left: lerp(from.left, to.left),
        top: lerp(from.top, to.top),
        right: lerp(from.right, to.right),
        bottom: lerp(from.bottom, to.bottom),
    }
}

/// Cubic ease-in on `t` in 0..=1 (clamped): slow start, fast finish into the icon.
pub fn ease_in(t: f64) -> f64 {
    let t = if t.is_nan() { 0.0 } else { t.clamp(0.0, 1.0) };
    t * t * t
}

/// Whether to answer `HSHELL_GETMINRECT` (switching Windows' own flight off) and draw ours: only
/// if the overlay can run right now, so a window never just fades with no animation.
pub fn should_answer(enabled: bool, dock_visible: bool, tracked: bool, has_icon: bool, anim_effects_on: bool) -> bool {
    enabled && dock_visible && tracked && has_icon && anim_effects_on
}

/// Which way a window is going when GETMINRECT arrives for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transition {
    Minimize,
    Restore,
}

/// The transition for a window that is (`iconic_now`) or isn't iconic when GETMINRECT arrives. At
/// that point the window is already in its new state (gate run 1): iconic while minimizing, not
/// iconic while restoring.
pub fn transition(iconic_now: bool) -> Transition {
    if iconic_now { Transition::Minimize } else { Transition::Restore }
}

/// The thumbnail's opacity at linear progress `t` of a minimize: opaque, then fading to 0 over
/// the last third.
pub fn fade_out(t: f64) -> u8 {
    let t = if t.is_nan() { 0.0 } else { t.clamp(0.0, 1.0) };
    if t <= 2.0 / 3.0 { 255 } else { (255.0 * (1.0 - t) * 3.0).round() as u8 }
}

/// Thumbnails of recently active tracked windows, registered ahead of time and kept invisible
/// (`DwmRegisterThumbnail` takes ~100 ms, gate run 2), most recent last, at most `cap`. Removals
/// hand the entries back, so the caller drops (unregisters) them outside the lock.
pub struct ThumbCache<T> {
    cap: usize,
    entries: VecDeque<(isize, T)>,
}

impl<T> ThumbCache<T> {
    pub const fn new(cap: usize) -> Self {
        ThumbCache { cap, entries: VecDeque::new() }
    }

    pub fn contains(&self, key: isize) -> bool {
        self.entries.iter().any(|(k, _)| *k == key)
    }

    pub fn keys(&self) -> Vec<isize> {
        self.entries.iter().map(|(k, _)| *k).collect()
    }

    /// Makes `key` the most recent; false if it isn't cached.
    pub fn touch(&mut self, key: isize) -> bool {
        match self.entries.iter().position(|(k, _)| *k == key) {
            Some(i) => {
                let e = self.entries.remove(i).expect("position is in range");
                self.entries.push_back(e);
                true
            }
            None => false,
        }
    }

    /// Adds `key` as the most recent; returns what it displaced (an older entry for `key`, and the
    /// oldest ones beyond `cap`).
    pub fn insert(&mut self, key: isize, value: T) -> Vec<T> {
        let mut out = self.retain(|k| k != key);
        self.entries.push_back((key, value));
        while self.entries.len() > self.cap {
            out.extend(self.entries.pop_front().map(|(_, v)| v));
        }
        out
    }

    /// Takes `key`'s entry out (a flight uses it; it comes back with [`ThumbCache::insert`]).
    pub fn take(&mut self, key: isize) -> Option<T> {
        let i = self.entries.iter().position(|(k, _)| *k == key)?;
        self.entries.remove(i).map(|(_, v)| v)
    }

    /// Keeps the entries `keep` accepts; returns the others.
    pub fn retain(&mut self, mut keep: impl FnMut(isize) -> bool) -> Vec<T> {
        let (kept, out): (VecDeque<_>, VecDeque<_>) = self.entries.drain(..).partition(|(k, _)| keep(*k));
        self.entries = kept;
        out.into_iter().map(|(_, v)| v).collect()
    }

    /// Empties it (stop, or the animation turned off); returns everything.
    pub fn clear(&mut self) -> Vec<T> {
        self.entries.drain(..).map(|(_, v)| v).collect()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// What to do when a window becomes active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prereg {
    /// Register its thumbnail now, off the answer path.
    Register,
    /// Already cached: only make it the most recent.
    Touch,
    /// Not a window the dock tracks (or the animation is off).
    Skip,
}

pub fn preregister_plan(enabled: bool, tracked: bool, cached: bool) -> Prereg {
    match (enabled && tracked, cached) {
        (false, _) => Prereg::Skip,
        (true, true) => Prereg::Touch,
        (true, false) => Prereg::Register,
    }
}

/// Windows to re-check because they activated before the dock tracked them: each is due
/// [`RECHECK_AFTER`] after its activation, then again, up to [`RECHECKS`] times in all.
#[derive(Debug, Default)]
pub struct Rechecks {
    /// (window, when due, tries left).
    items: Vec<(isize, Instant, u8)>,
}

impl Rechecks {
    pub fn schedule(&mut self, hwnd: isize, now: Instant) {
        self.done(hwnd);
        self.items.push((hwnd, now + RECHECK_AFTER, RECHECKS));
    }

    pub fn next_due(&self) -> Option<Instant> {
        self.items.iter().map(|&(_, due, _)| due).min()
    }

    /// The windows due at `now`; each stays scheduled for another try while it has tries left
    /// (until [`Rechecks::done`]).
    pub fn take_due(&mut self, now: Instant) -> Vec<isize> {
        let mut due = Vec::new();
        self.items.retain_mut(|(hwnd, at, left)| {
            if *at > now {
                return true;
            }
            due.push(*hwnd);
            *left -= 1;
            *at += RECHECK_AFTER;
            *left > 0
        });
        due
    }

    /// No more re-checks for `hwnd` (cached, or gone).
    pub fn done(&mut self, hwnd: isize) {
        self.items.retain(|&(h, _, _)| h != hwnd);
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

/// What the thumbnail worker needs from DWM and the apps service; faked in tests.
struct WorkerEnv<'a, T> {
    cache: &'a Mutex<ThumbCache<T>>,
    /// The animation is on (the setting, or the gate).
    enabled: &'a dyn Fn() -> bool,
    tracked: &'a dyn Fn(isize) -> bool,
    alive: &'a dyn Fn(isize) -> bool,
    /// Registers the window's thumbnail on the overlay, hidden (the ~100 ms call).
    register: &'a dyn Fn(isize) -> Option<T>,
    /// Hides a thumbnail that comes back from a flight.
    hide: &'a dyn Fn(&T),
}

fn lock<T>(m: &Mutex<ThumbCache<T>>) -> MutexGuard<'_, ThumbCache<T>> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A window became active, or the apps service has its first window list (then `hwnd` is the
/// window in front). Returns the thumbnails to drop (unregister) outside the lock.
fn worker_activated<T>(env: &WorkerEnv<'_, T>, rechecks: &mut Rechecks, hwnd: isize, now: Instant) -> Vec<T> {
    if !(env.enabled)() {
        rechecks.clear();
        return lock(env.cache).clear();
    }
    // Prune windows gone or no longer tracked, checked with the lock released (GETMINRECT only
    // `try_lock`s it).
    let keys = lock(env.cache).keys();
    let stale: Vec<isize> = keys.into_iter().filter(|&k| !(env.alive)(k) || !(env.tracked)(k)).collect();
    let mut out = if stale.is_empty() { Vec::new() } else { lock(env.cache).retain(|k| !stale.contains(&k)) };
    if hwnd == 0 || !(env.alive)(hwnd) {
        return out;
    }
    let tracked = (env.tracked)(hwnd);
    let cached = lock(env.cache).contains(hwnd);
    match preregister_plan(true, tracked, cached) {
        Prereg::Touch => {
            lock(env.cache).touch(hwnd);
            rechecks.done(hwnd);
        }
        Prereg::Register => {
            out.extend(register_into(env, hwnd));
            rechecks.done(hwnd);
        }
        // Not tracked (yet): a new window is added by the apps service 40 ms or more later.
        Prereg::Skip => rechecks.schedule(hwnd, now),
    }
    out
}

/// Registers `hwnd`'s thumbnail (no lock held) and caches it; returns what it displaced.
fn register_into<T>(env: &WorkerEnv<'_, T>, hwnd: isize) -> Vec<T> {
    match (env.register)(hwnd) {
        Some(t) => lock(env.cache).insert(hwnd, t),
        None => Vec::new(),
    }
}

/// The re-checks due at `now`: a window the dock tracks by now is registered and cached.
fn worker_rechecks_due<T>(env: &WorkerEnv<'_, T>, rechecks: &mut Rechecks, now: Instant) -> Vec<T> {
    let mut out = Vec::new();
    for hwnd in rechecks.take_due(now) {
        if !(env.alive)(hwnd) || !(env.enabled)() || lock(env.cache).contains(hwnd) {
            rechecks.done(hwnd);
        } else if (env.tracked)(hwnd) {
            out.extend(register_into(env, hwnd));
            rechecks.done(hwnd);
        }
    }
    out
}

/// A flight's thumbnail of `hwnd` is back: cached again (hidden), or dropped if the window is
/// gone, untracked, or the animation is off.
fn worker_returned<T>(env: &WorkerEnv<'_, T>, hwnd: isize, t: T) -> Vec<T> {
    if (env.alive)(hwnd) && (env.tracked)(hwnd) && (env.enabled)() {
        (env.hide)(&t);
        lock(env.cache).insert(hwnd, t)
    } else {
        vec![t]
    }
}

/// The burst a minimize's answer belongs to.
#[derive(Clone, Copy, Debug, Default)]
pub struct Burst {
    started: Option<Instant>,
    last_answer: Option<Instant>,
}

impl Burst {
    pub fn answered(&mut self, at: Instant) {
        self.last_answer = Some(at);
    }
}

/// How long to wait before answering a minimize whose first frame was just set (`now`): the full
/// [`FIRST_FRAME_WAIT`] for the first of a burst, then only what is left of that first wait, so
/// N windows minimized together (Win+M) cost one frame, not N.
pub fn minimize_answer_wait(burst: &mut Burst, now: Instant) -> Duration {
    let same_burst = burst.last_answer.is_some_and(|at| now.saturating_duration_since(at) <= BURST_GAP);
    if !same_burst || burst.started.is_none() {
        burst.started = Some(now);
    }
    let started = burst.started.unwrap_or(now);
    (started + FIRST_FRAME_WAIT).saturating_duration_since(now)
}

/// The animation loop's wait for its next frame, in whole milliseconds rounded up (the unit
/// `MsgWaitForMultipleObjectsEx` takes): until `last_draw + FRAME`, never more than a frame, 0
/// when it is due.
pub fn frame_wait_ms(last_draw: Instant, now: Instant) -> u32 {
    let left = (last_draw + FRAME).saturating_duration_since(now).min(FRAME);
    u32::try_from(left.as_micros().div_ceil(1000)).unwrap_or(0)
}

/// One thumbnail in flight.
struct Flight {
    /// Tells a held restore's flight apart from the others.
    id: u64,
    thumb: Thumbnail,
    /// Screen px.
    from: Rect,
    to: Rect,
    /// The part of the source window shown (its visible frame), window coordinates.
    source: Option<Rect>,
    start: Instant,
    duration: Duration,
    /// Minimize (shrink, ease-in, fade out) or restore (grow, ease-out, fade in).
    grow: bool,
}

impl Flight {
    /// Draws the frame for `now` on an overlay whose client origin is `origin`; false once done.
    fn draw(&self, now: Instant, origin: (i32, i32)) -> bool {
        let t = now.saturating_duration_since(self.start).as_secs_f64() / self.duration.as_secs_f64();
        if t >= 1.0 {
            return false;
        }
        let (eased, opacity) = if self.grow { (1.0 - ease_in(1.0 - t), fade_out(1.0 - t)) } else { (ease_in(t), fade_out(t)) };
        let r = frame_rect(self.from, self.to, eased);
        let dest = Rect { left: r.left - origin.0, top: r.top - origin.1, right: r.right - origin.0, bottom: r.bottom - origin.1 };
        if let Err(e) = self.thumb.set(ThumbProps { dest, source: self.source, opacity, visible: true }) {
            tracing::debug!("minanim: thumbnail update failed: {e}");
            return false;
        }
        true
    }
}

/// The thread's state. Only touched on the minanim thread; never borrowed across a Win32 call
/// that could dispatch a sent message back into [`hook_proc`].
struct Ctx {
    app: AppHandle,
    overlay: isize,
    gate: bool,
    /// The monitor the overlay is placed over (shown or not), so a show doesn't move it.
    placed: Option<Rect>,
    /// Whether the overlay is shown.
    shown: bool,
    flights: Vec<Flight>,
    next_id: u64,
    /// The thumbnail worker ([`ThumbJob`]).
    thumbs: Sender<ThumbJob>,
    burst: Burst,
}

/// Work for the thumbnail worker, which keeps [`CACHE`] and does the slow DWM calls (register,
/// unregister) off the thread that answers GETMINRECT.
enum ThumbJob {
    /// A window became active (`HSHELL_WINDOWACTIVATED` / `RUDEAPPACTIVATED`, the shell hook's
    /// foreground change for top-level windows): pre-register it if tracked.
    Activated(isize),
    Destroyed(isize),
    /// A flight is over: back into the cache (invisible), or dropped if the window is gone.
    Return(Thumbnail),
    /// The apps service has its first window list: the window in front can be cached now.
    AppsReady,
}

/// The worker's channel while it runs, for [`apps_ready`] (other threads).
static WORKER: Mutex<Option<Sender<ThumbJob>>> = Mutex::new(None);

/// The apps service has enumerated its first window list. Until then no window counts as
/// tracked, so the window in front at startup is (re)considered now. A no-op without the worker
/// (the animation is gate-pending).
pub fn apps_ready() {
    if let Some(tx) = WORKER.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
        let _ = tx.send(ThumbJob::AppsReady);
    }
}

/// The pre-registered thumbnails, on the overlay. The worker locks it (briefly, never across a DWM
/// call); the GETMINRECT path only `try_lock`s it, falling back to registering on a miss.
static CACHE: Mutex<ThumbCache<Thumbnail>> = Mutex::new(ThumbCache::new(THUMB_CACHE));

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
}

/// Not in the `windows` crate: the activation of a fullscreen app (as in `apps/mod.rs`).
const HSHELL_RUDEAPPACTIVATED: u32 = HSHELL_WINDOWACTIVATED | HSHELL_HIGHBIT;

/// The registered `SHELLHOOK` message id.
static SHELLHOOK: AtomicU32 = AtomicU32::new(0);

/// Starts the minanim thread. Without its windows the dock simply never answers GETMINRECT, and
/// Windows' own animation plays.
pub fn start(app: AppHandle) {
    let gate = std::env::var(GATE_ENV).is_ok_and(|v| v == "1");
    if gate {
        tracing::warn!("minanim: {GATE_ENV}=1: gate mode (timings logged, overlay capturable)");
    } else if !GATE_GO {
        // gate pending: no shell hook, no thread, nothing to wake on every shell broadcast.
        tracing::info!("minanim: off until the D3 gate passes");
        return;
    }
    // The worker's channel exists before the services start, so the apps service's first
    // `apps_ready` can't be lost; jobs queue until the worker runs.
    let (thumbs, jobs) = mpsc::channel();
    *WORKER.lock().unwrap_or_else(PoisonError::into_inner) = Some(thumbs.clone());
    let spawned = std::thread::Builder::new().name("minanim".into()).spawn(move || thread_main(app, gate, thumbs, jobs));
    if let Err(e) = spawned {
        WORKER.lock().unwrap_or_else(PoisonError::into_inner).take();
        tracing::error!("minanim: could not start its thread: {e}");
    }
}

fn thread_main(app: AppHandle, gate: bool, thumbs: Sender<ThumbJob>, jobs: Receiver<ThumbJob>) {
    let (hook, overlay) = match create_windows(gate) {
        Ok(w) => w,
        Err(e) => {
            WORKER.lock().unwrap_or_else(PoisonError::into_inner).take();
            tracing::error!("minanim: {e:#}; minimize animation off");
            return;
        }
    };
    let worker_app = app.clone();
    if let Err(e) = std::thread::Builder::new().name("minanim-thumbs".into()).spawn(move || thumbs_worker(worker_app, overlay, gate, jobs)) {
        tracing::warn!("minanim: no thumbnail worker ({e}); every flight registers its own");
    }
    CTX.with(|c| {
        *c.borrow_mut() =
            Some(Ctx { app, overlay, gate, placed: None, shown: false, flights: Vec::new(), next_id: 0, thumbs: thumbs.clone(), burst: Burst::default() })
    });
    prewarm_overlay(overlay);
    // The window in front now gets its thumbnail ready too.
    let _ = thumbs.send(ThumbJob::Activated(unsafe { GetForegroundWindow() }.0 as isize));
    if !unsafe { RegisterShellHookWindow(HWND(hook as _)) }.as_bool() {
        tracing::error!("minanim: RegisterShellHookWindow failed; minimize animation off");
        stop();
        return;
    }
    tracing::info!("minanim: ready (hook 0x{hook:X}, overlay 0x{overlay:X})");
    let mut msg = MSG::default();
    let mut last_draw = Instant::now();
    loop {
        if animating() {
            // Wait for the next frame, or less if a message comes: a sent GETMINRECT wakes the
            // wait at once and is answered by the PeekMessageW below, never behind a frame.
            let wait = frame_wait_ms(last_draw, Instant::now());
            if wait > 0 {
                let _ = unsafe { MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
            }
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == WM_QUIT {
                    stop();
                    return;
                }
                unsafe { DispatchMessageW(&msg) };
            }
            if frame_wait_ms(last_draw, Instant::now()) == 0 {
                draw_frame();
                last_draw = Instant::now();
            }
        } else {
            // At rest: block until a message comes. GetMessageW returns 0 on WM_QUIT, -1 on error.
            if unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 <= 0 {
                stop();
                return;
            }
            unsafe { DispatchMessageW(&msg) };
            last_draw = Instant::now();
        }
    }
}

/// The thread is ending: drops the flights and closes the worker's channel, which then drops
/// every cached thumbnail.
fn stop() {
    WORKER.lock().unwrap_or_else(PoisonError::into_inner).take();
    let ctx = CTX.with(|c| c.borrow_mut().take());
    drop(ctx);
}

/// The thumbnail worker: pre-registers (invisible) the thumbnail of each tracked window that
/// becomes active, re-checks a window that activated before the dock tracked it, caches the window
/// in front once the apps service has its first window list, keeps the [`THUMB_CACHE`] most
/// recent, drops those of destroyed or untracked windows, takes flights' thumbnails back, and
/// empties the cache when the animation is off and when it stops (the channel closes). At rest it
/// blocks on the channel; re-checks only bound the wait while some are pending.
fn thumbs_worker(app: AppHandle, overlay: isize, gate: bool, jobs: Receiver<ThumbJob>) {
    let tracked = |hwnd: isize| app.try_state::<Arc<AppsService>>().is_some_and(|a| a.try_item_key_of(hwnd).is_some());
    let enabled = || gate || app.state::<Mutex<Config>>().lock().unwrap_or_else(PoisonError::into_inner).minimize_animation;
    let register = |hwnd: isize| match Thumbnail::register(HWND(overlay as _), HWND(hwnd as _)) {
        Ok(t) => {
            hide_thumb(&t);
            tracing::debug!("minanim: pre-registered 0x{hwnd:X}");
            Some(t)
        }
        Err(e) => {
            tracing::debug!("minanim: pre-registering 0x{hwnd:X}: {e}");
            None
        }
    };
    let env = WorkerEnv { cache: &CACHE, enabled: &enabled, tracked: &tracked, alive: &alive, register: &register, hide: &hide_thumb };
    let mut rechecks = Rechecks::default();
    loop {
        let job = match rechecks.next_due() {
            Some(due) => match jobs.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(job) => Some(job),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match jobs.recv() {
                Ok(job) => Some(job),
                Err(_) => break,
            },
        };
        let now = Instant::now();
        let mut dropped = match job {
            Some(ThumbJob::Activated(hwnd)) => worker_activated(&env, &mut rechecks, hwnd, now),
            Some(ThumbJob::AppsReady) => worker_activated(&env, &mut rechecks, unsafe { GetForegroundWindow() }.0 as isize, now),
            Some(ThumbJob::Destroyed(hwnd)) => {
                rechecks.done(hwnd);
                lock(&CACHE).take(hwnd).into_iter().collect()
            }
            Some(ThumbJob::Return(t)) => worker_returned(&env, t.source(), t),
            None => Vec::new(),
        };
        // Due re-checks also run between jobs, so a busy channel can't starve them.
        if rechecks.next_due().is_some_and(|due| due <= Instant::now()) {
            dropped.extend(worker_rechecks_due(&env, &mut rechecks, Instant::now()));
        }
        // Unregistered here, outside the lock.
        drop(dropped);
    }
    let all = lock(&CACHE).clear();
    drop(all);
}

fn alive(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { IsWindow(Some(HWND(hwnd as _))) }.as_bool()
}

/// Keeps a cached thumbnail registered but not drawn.
fn hide_thumb(t: &Thumbnail) {
    let _ = t.set(ThumbProps { dest: Rect { left: 0, top: 0, right: 1, bottom: 1 }, source: None, opacity: 0, visible: false });
}

fn animating() -> bool {
    CTX.with(|c| c.borrow().as_ref().is_some_and(|c| !c.flights.is_empty()))
}

/// The hook window (hidden top-level popup, never shown) and the overlay.
fn create_windows(gate: bool) -> anyhow::Result<(isize, isize)> {
    unsafe {
        SHELLHOOK.store(RegisterWindowMessageW(windows::core::w!("SHELLHOOK")), Ordering::Release);
        let hook_class = HSTRING::from(format!("{APP_NAME}.MinAnimHook"));
        let overlay_class = HSTRING::from(format!("{APP_NAME}.MinAnimOverlay"));
        for (class, proc_) in [(&hook_class, hook_proc as WndProc), (&overlay_class, overlay_proc as WndProc)] {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(proc_),
                lpszClassName: PCWSTR(class.as_ptr()),
                ..Default::default()
            };
            if RegisterClassExW(&wc) == 0 {
                anyhow::bail!("RegisterClassExW: {}", windows::core::Error::from_thread());
            }
        }
        let hook = CreateWindowExW(WS_EX_TOOLWINDOW, &hook_class, &hook_class, WS_POPUP, 0, 0, 0, 0, None, None, None, None)?;
        let ex = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP;
        let overlay = CreateWindowExW(ex, &overlay_class, &overlay_class, WS_POPUP, 0, 0, 0, 0, None, None, None, None)?;
        // A layered window shows nothing until its attributes are set; with no redirection bitmap
        // only the thumbnails are visible. A failure is logged on its own: the gate would show it.
        if let Err(e) = SetLayeredWindowAttributes(overlay, COLORREF(0), 255, LWA_ALPHA) {
            tracing::error!("minanim: SetLayeredWindowAttributes on the overlay: {e}");
        }
        // Out of screenshots and the glass's backdrop capture. The gate leaves it in, so GDI frame
        // grabs can see the flight.
        if !gate && let Err(e) = SetWindowDisplayAffinity(overlay, WDA_EXCLUDEFROMCAPTURE) {
            tracing::warn!("minanim: SetWindowDisplayAffinity: {e}");
        }
        Ok((hook.0 as isize, overlay.0 as isize))
    }
}

type WndProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Answers `HSHELL_GETMINRECT` (with 1) when the dock draws the flight; everything else, and a
/// GETMINRECT it leaves alone, goes to `DefWindowProcW` (0: Windows' own animation).
unsafe extern "system" fn hook_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let shellhook = SHELLHOOK.load(Ordering::Acquire);
    if shellhook != 0 && msg == shellhook {
        match wp.0 as u32 {
            HSHELL_GETMINRECT => {
                // Another app's thread waits on this answer: never unwind into it.
                if catch_unwind(AssertUnwindSafe(|| on_getminrect(lp))).unwrap_or(false) {
                    return LRESULT(1);
                }
            }
            // Posted, with the HWND in lParam: hand them to the thumbnail worker.
            HSHELL_WINDOWACTIVATED | HSHELL_RUDEAPPACTIVATED => send_thumb_job(ThumbJob::Activated(lp.0)),
            HSHELL_WINDOWDESTROYED => send_thumb_job(ThumbJob::Destroyed(lp.0)),
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn send_thumb_job(job: ThumbJob) {
    CTX.with(|c| {
        if let Some(c) = c.borrow().as_ref() {
            let _ = c.thumbs.send(job);
        }
    });
}

/// The window GETMINRECT is about: the HWND at the start of the `SHELLHOOKINFO` that `lp` points
/// to. Read with `ReadProcessMemory` on ourselves, so a pointer that isn't valid here (the
/// message comes from another process) is refused instead of crashing the dock.
fn minrect_hwnd(lp: LPARAM) -> Option<isize> {
    let mut hwnd: isize = 0;
    let mut read = 0usize;
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            lp.0 as *const core::ffi::c_void,
            (&mut hwnd as *mut isize).cast(),
            size_of::<isize>(),
            Some(&mut read),
        )
    };
    if ok.is_err() || read != size_of::<isize>() {
        tracing::debug!("minanim: GETMINRECT with an unreadable SHELLHOOKINFO");
        return None;
    }
    (hwnd != 0 && unsafe { IsWindow(Some(HWND(hwnd as _))) }.as_bool()).then_some(hwnd)
}

/// Decides and, when it answers, starts the flight (a minimize) or plays it before returning (a
/// held restore). Returns whether it answered.
fn on_getminrect(lp: LPARAM) -> bool {
    let arrived = Instant::now();
    let Some((app, overlay, gate)) = CTX.with(|c| c.borrow().as_ref().map(|c| (c.app.clone(), c.overlay, c.gate))) else {
        return false;
    };
    if !(GATE_GO || gate) {
        return false;
    }
    let Some(hwnd) = minrect_hwnd(lp) else { return false };
    let kind = transition(unsafe { IsIconic(HWND(hwnd as _)) }.as_bool());
    if kind == Transition::Restore && !(HOLD_RESTORE || gate) {
        return false;
    }
    let Some(plan) = plan_flight(&app, hwnd, kind, gate) else { return false };
    let planned = Instant::now();
    // Pre-registered when the window was last active, normally; registering here costs ~100 ms.
    let cached = CACHE.try_lock().ok().and_then(|mut c| c.take(hwnd));
    let was_cached = cached.is_some();
    let thumb = match cached.map_or_else(|| Thumbnail::register(HWND(overlay as _), HWND(hwnd as _)), Ok) {
        Ok(t) => t,
        Err(e) => {
            // E.g. an elevated window: Windows' own animation plays.
            tracing::debug!("minanim: no thumbnail for 0x{hwnd:X}: {e}");
            return false;
        }
    };
    let registered = Instant::now();
    let thumb_step = if was_cached { "thumbnail cached" } else { "thumbnail registered" };
    let origin = (plan.monitor.left, plan.monitor.top);
    let duration = Duration::from_millis(if kind == Transition::Restore { RESTORE_MS } else { MINIMIZE_MS });
    let id = CTX
        .with(|c| {
            c.borrow_mut().as_mut().map(|c| {
                c.next_id += 1;
                c.next_id
            })
        })
        .unwrap_or(0);
    let grow = kind == Transition::Restore;
    let flight = Flight { id, thumb, from: plan.from, to: plan.to, source: plan.source, start: Instant::now(), duration, grow };
    // The first frame is set while the overlay may still be hidden, then the overlay is shown:
    // nothing waits for DWM before it.
    flight.draw(Instant::now(), origin);
    let first_frame = Instant::now();
    show_overlay(overlay, plan.monitor);
    let shown = Instant::now();
    CTX.with(|c| {
        if let Some(c) = c.borrow_mut().as_mut() {
            c.flights.push(flight);
        }
    });
    let us = |t: Instant, since: Instant| t.saturating_duration_since(since).as_micros();
    if kind == Transition::Minimize {
        // Answer once the first frame is on screen: the real window vanishes under its thumbnail.
        // A burst shares one wait, and the other flights keep moving meanwhile.
        let now = Instant::now();
        let wait = CTX.with(|c| c.borrow_mut().as_mut().map_or(FIRST_FRAME_WAIT, |c| minimize_answer_wait(&mut c.burst, now)));
        draw_for(wait);
        CTX.with(|c| {
            if let Some(c) = c.borrow_mut().as_mut() {
                c.burst.answered(Instant::now());
            }
        });
        if gate {
            tracing::info!(
                "minanim gate: GETMINRECT 0x{hwnd:X} minimize {:?} -> {:?}: plan {} us, {thumb_step} {} us, first frame {} us, \
                 overlay shown {} us, waited {} us, answered {} us after arrival",
                plan.from,
                plan.to,
                us(planned, arrived),
                us(registered, planned),
                us(first_frame, registered),
                us(shown, first_frame),
                wait.as_micros(),
                arrived.elapsed().as_micros()
            );
        }
    } else {
        hold_restore(id, duration);
        if gate {
            tracing::info!(
                "minanim gate: GETMINRECT 0x{hwnd:X} restore {:?} -> {:?}: plan {} us, {thumb_step} {} us, first frame {} us, \
                 overlay shown {} us; answered {} ms after arrival",
                plan.from,
                plan.to,
                us(planned, arrived),
                us(registered, planned),
                us(first_frame, registered),
                us(shown, first_frame),
                arrived.elapsed().as_millis()
            );
        }
    }
    true
}

/// The held restore: draws every flight (this one and any minimize in progress) until flight `id`
/// is done, then returns so the answer goes out. Bounded by a hard deadline, paced by a sleep.
fn hold_restore(id: u64, duration: Duration) {
    let deadline = Instant::now() + duration + Duration::from_millis(RESTORE_SLACK_MS);
    loop {
        draw_frame();
        let alive = CTX.with(|c| c.borrow().as_ref().is_some_and(|c| c.flights.iter().any(|f| f.id == id)));
        if !alive {
            return;
        }
        if Instant::now() >= deadline {
            tracing::warn!("minanim: the held restore ran past its deadline; answering now");
            remove_flight(id);
            return;
        }
        std::thread::sleep(HOLD_FRAME);
    }
}

/// Keeps drawing every flight for `d` (≤ a frame), in short sleeps: the wait before a minimize's
/// answer, during which the other flights must not freeze.
fn draw_for(d: Duration) {
    let until = Instant::now() + d;
    loop {
        draw_frame();
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(4)));
    }
}

fn remove_flight(id: u64) {
    let (removed, empty, overlay) = CTX.with(|c| {
        let mut c = c.borrow_mut();
        let Some(c) = c.as_mut() else { return (None, false, 0) };
        let removed = c.flights.iter().position(|f| f.id == id).map(|i| c.flights.remove(i));
        (removed, c.flights.is_empty(), c.overlay)
    });
    if let Some(f) = removed {
        send_thumb_job(ThumbJob::Return(f.thumb));
    }
    if empty {
        hide_overlay(overlay);
    }
}

/// Where a flight goes, in screen px.
struct Plan {
    from: Rect,
    to: Rect,
    source: Option<Rect>,
    /// The dock's monitor, which the overlay covers.
    monitor: Rect,
}

/// Everything [`should_answer`] needs, then the flight's ends. Never waits on a lock: this runs
/// inside another app's minimize, which waits for the answer.
fn plan_flight(app: &AppHandle, hwnd: isize, kind: Transition, gate: bool) -> Option<Plan> {
    let enabled = gate || app.state::<Mutex<Config>>().try_lock().is_ok_and(|c| c.minimize_animation);
    let dock = dock_window::hwnd();
    let dock_visible = !dock.is_invalid() && unsafe { IsWindowVisible(dock) }.as_bool();
    let apps = app.try_state::<Arc<AppsService>>()?;
    let key = apps.try_item_key_of(hwnd);
    let icons = apps.try_icon_rects().unwrap_or_default();
    let same_monitor = !dock.is_invalid() && monitor_handle(HWND(hwnd as _)) == monitor_handle(dock);
    // "An icon to fly to": known, with the apps area, on the dock's monitor.
    let has_icon = same_monitor && icons.contains_key(APPS_AREA_KEY) && key.as_ref().is_some_and(|k| icons.contains_key(k));
    if !should_answer(enabled, dock_visible, key.is_some(), has_icon, animation_effects_on()) {
        tracing::debug!(
            "minanim: 0x{hwnd:X} not answered (enabled {enabled}, dock visible {dock_visible}, tracked {}, icon {has_icon})",
            key.is_some()
        );
        return None;
    }
    let key = key?;
    let mut dr = RECT::default();
    unsafe { GetWindowRect(dock, &mut dr) }.ok()?;
    let dpi = unsafe { GetDpiForWindow(dock) };
    let scale = if dpi == 0 { 1.0 } else { f64::from(dpi) / 96.0 };
    let to_screen = |a: AnchorRect| anchor_to_screen(a, (dr.left, dr.top), scale);
    let area = to_screen(*icons.get(APPS_AREA_KEY)?);
    let screen_icons: HashMap<String, Rect> =
        icons.iter().filter(|(k, _)| k.as_str() != APPS_AREA_KEY).map(|(k, a)| (k.clone(), to_screen(*a))).collect();
    let icon = target_rect(&screen_icons, &key, area);
    let monitor = monitor_rect(monitor_handle(dock))?;
    match kind {
        // Already iconic: its own rect is the minimized caption, so it flies from where it
        // was shown (its placement), the whole window's image.
        Transition::Minimize => Some(Plan { from: restored_rect(hwnd)?, to: icon, source: None, monitor }),
        // Already restored (but not shown until the answer): it grows into its visible frame.
        Transition::Restore => match frame_bounds(hwnd) {
            Some(frame) => Some(Plan { from: icon, to: frame, source: source_crop(hwnd, frame), monitor }),
            None => Some(Plan { from: icon, to: restored_rect(hwnd)?, source: None, monitor }),
        },
    }
}

/// Windows' "Animation effects" and "animate windows when minimizing and maximizing".
fn animation_effects_on() -> bool {
    let mut client = windows::core::BOOL(0);
    let mut anim = ANIMATIONINFO { cbSize: size_of::<ANIMATIONINFO>() as u32, iMinAnimate: 0 };
    let none = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
    unsafe {
        let client_ok = SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&mut client as *mut windows::core::BOOL).cast()), none).is_ok();
        let anim_ok = SystemParametersInfoW(SPI_GETANIMATION, anim.cbSize, Some((&mut anim as *mut ANIMATIONINFO).cast()), none).is_ok();
        client_ok && anim_ok && client.as_bool() && anim.iMinAnimate != 0
    }
}

fn monitor_handle(hwnd: HWND) -> HMONITOR {
    unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }
}

fn monitor_info(mon: HMONITOR) -> Option<MONITORINFO> {
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool().then_some(mi)
}

fn monitor_rect(mon: HMONITOR) -> Option<Rect> {
    monitor_info(mon).map(|mi| mi.rcMonitor.into())
}

/// The window's visible frame on screen (no invisible resize borders).
fn frame_bounds(hwnd: isize) -> Option<Rect> {
    let mut r = RECT::default();
    unsafe { DwmGetWindowAttribute(HWND(hwnd as _), DWMWA_EXTENDED_FRAME_BOUNDS, (&mut r as *mut RECT).cast(), size_of::<RECT>() as u32) }
        .ok()?;
    let r = Rect::from(r);
    (r.width() > 0 && r.height() > 0).then_some(r)
}

/// `frame` in the window's own coordinates: the part of it the thumbnail shows.
fn source_crop(hwnd: isize, frame: Rect) -> Option<Rect> {
    let mut wr = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as _), &mut wr) }.ok()?;
    Some(Rect { left: frame.left - wr.left, top: frame.top - wr.top, right: frame.right - wr.left, bottom: frame.bottom - wr.top })
}

/// Where a minimized window was (and will reappear): its monitor's work area if it restores
/// maximized, else its normal rect (workspace coordinates, offset by the work area's origin).
/// Approximate on a monitor whose work area doesn't start at its top-left corner.
fn restored_rect(hwnd: isize) -> Option<Rect> {
    let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    unsafe { GetWindowPlacement(HWND(hwnd as _), &mut wp) }.ok()?;
    let normal = wp.rcNormalPosition;
    let mi = monitor_info(unsafe { MonitorFromRect(&normal, MONITOR_DEFAULTTONEAREST) })?;
    let work = Rect::from(mi.rcWork);
    if wp.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0 {
        return Some(work);
    }
    let (dx, dy) = (mi.rcWork.left - mi.rcMonitor.left, mi.rcWork.top - mi.rcMonitor.top);
    Some(Rect { left: normal.left + dx, top: normal.top + dy, right: normal.right + dx, bottom: normal.bottom + dy })
}

/// Places the overlay (hidden) over the dock's monitor and shows and hides it once, so neither the
/// first placement nor a first show lands inside a GETMINRECT.
fn prewarm_overlay(overlay: isize) {
    let dock = dock_window::hwnd();
    let mon = if dock.is_invalid() {
        unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
    } else {
        monitor_handle(dock)
    };
    let Some(monitor) = monitor_rect(mon) else { return };
    let h = HWND(overlay as _);
    let flags = SWP_NOACTIVATE;
    if let Err(e) = unsafe { SetWindowPos(h, Some(HWND_TOPMOST), monitor.left, monitor.top, monitor.width(), monitor.height(), flags) } {
        tracing::warn!("minanim: placing the overlay: {e}");
        return;
    }
    unsafe {
        let _ = ShowWindow(h, SW_SHOWNA);
        let _ = ShowWindow(h, SW_HIDE);
    }
    CTX.with(|c| {
        if let Some(c) = c.borrow_mut().as_mut() {
            c.placed = Some(monitor);
        }
    });
}

/// Shows the overlay over `monitor`, topmost (above the dock), unless it is already shown. It
/// moves only if it was placed over another monitor.
fn show_overlay(overlay: isize, monitor: Rect) {
    let (shown, placed) = CTX.with(|c| c.borrow().as_ref().map_or((false, None), |c| (c.shown, c.placed)));
    if shown {
        return;
    }
    let h = HWND(overlay as _);
    let result = if placed == Some(monitor) {
        unsafe { SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW) }
    } else {
        let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
        unsafe { SetWindowPos(h, Some(HWND_TOPMOST), monitor.left, monitor.top, monitor.width(), monitor.height(), flags) }
    };
    if let Err(e) = result {
        tracing::warn!("minanim: showing the overlay: {e}");
    }
    CTX.with(|c| {
        if let Some(c) = c.borrow_mut().as_mut() {
            c.shown = true;
            c.placed = Some(monitor);
        }
    });
}

fn hide_overlay(overlay: isize) {
    let _ = unsafe { ShowWindow(HWND(overlay as _), SW_HIDE) };
    CTX.with(|c| {
        if let Some(c) = c.borrow_mut().as_mut() {
            c.shown = false;
        }
    });
}

/// Draws every flight's frame; drops (unregisters) the finished ones and hides the overlay when
/// none is left.
fn draw_frame() {
    let Some((flights, overlay, placed)) =
        CTX.with(|c| c.borrow_mut().as_mut().map(|c| (std::mem::take(&mut c.flights), c.overlay, c.placed)))
    else {
        return;
    };
    let origin = placed.map_or((0, 0), |m| (m.left, m.top));
    let now = Instant::now();
    let (alive, done): (Vec<Flight>, Vec<Flight>) = flights.into_iter().partition(|f| f.draw(now, origin));
    let mut flights = alive;
    for f in done {
        send_thumb_job(ThumbJob::Return(f.thumb));
    }
    let empty = CTX.with(|c| {
        let mut c = c.borrow_mut();
        let Some(c) = c.as_mut() else { return true };
        // Flights added while drawing (none today) stay after the ones already flying.
        flights.append(&mut c.flights);
        c.flights = flights;
        c.flights.is_empty()
    });
    if empty {
        hide_overlay(overlay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect { left: 400, top: 1014, right: 900, bottom: 1074 };
    fn icon(left: i32) -> Rect {
        Rect { left, top: 1028, right: left + 32, bottom: 1060 }
    }

    #[test]
    fn target_rect_scrolled_out_maps_to_edge() {
        let icons = HashMap::from([
            ("left".to_string(), icon(100)),
            ("right".to_string(), icon(1000)),
            ("half".to_string(), icon(880)),
            ("shown".to_string(), icon(500)),
        ]);
        // Scrolled out to the left: onto the area's left edge, same size and height.
        assert_eq!(target_rect(&icons, "left", AREA), icon(400));
        // Scrolled out to the right: onto the right edge.
        assert_eq!(target_rect(&icons, "right", AREA), icon(868));
        // Half cut off: pulled fully inside.
        assert_eq!(target_rect(&icons, "half", AREA), icon(868));
        // Visible: the icon itself.
        assert_eq!(target_rect(&icons, "shown", AREA), icon(500));
    }
    #[test]
    fn target_rect_unknown_key_is_the_area_center() {
        assert_eq!(target_rect(&HashMap::new(), "x", AREA), Rect { left: 650, top: 1044, right: 650, bottom: 1044 });
    }

    #[test]
    fn frame_rect_endpoints() {
        let from = Rect { left: 700, top: 300, right: 1300, bottom: 700 };
        let to = icon(500);
        assert_eq!(frame_rect(from, to, 0.0), from);
        assert_eq!(frame_rect(from, to, 1.0), to);
        assert_eq!(frame_rect(from, to, 0.5), Rect { left: 600, top: 664, right: 916, bottom: 880 });
        // Out-of-range progress is clamped.
        assert_eq!(frame_rect(from, to, -1.0), from);
        assert_eq!(frame_rect(from, to, 2.0), to);
    }

    #[test]
    fn ease_in_monotonic() {
        assert_eq!(ease_in(0.0), 0.0);
        assert_eq!(ease_in(1.0), 1.0);
        assert!((ease_in(0.5) - 0.125).abs() < 1e-12, "cubic");
        let samples: Vec<f64> = (0..=100).map(|i| ease_in(f64::from(i) / 100.0)).collect();
        assert!(samples.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(ease_in(-0.5), 0.0);
        assert_eq!(ease_in(1.5), 1.0);
    }

    #[test]
    fn should_answer_only_when_everything_holds() {
        assert!(should_answer(true, true, true, true, true));
        assert!(!should_answer(false, true, true, true, true), "turned off in Settings");
        assert!(!should_answer(true, true, false, true, true), "a window the dock doesn't track");
    }
    #[test]
    fn should_answer_false_when_hidden_for_fullscreen() {
        assert!(!should_answer(true, false, true, true, true));
    }
    #[test]
    fn should_answer_false_without_icon() {
        assert!(!should_answer(true, true, true, false, true));
    }
    #[test]
    fn should_answer_false_when_animation_effects_off() {
        assert!(!should_answer(true, true, true, true, false));
    }

    /// A cache entry standing in for a `Thumbnail` (which needs DWM).
    #[derive(Debug, PartialEq)]
    struct Entry(isize);

    #[test]
    fn foreground_window_thumbnail_is_preregistered() {
        let mut cache = ThumbCache::new(THUMB_CACHE);
        // A tracked window becomes active: register its thumbnail now (the worker, off the answer path).
        assert_eq!(preregister_plan(true, true, cache.contains(7)), Prereg::Register);
        assert!(cache.insert(7, Entry(7)).is_empty());
        // Active again later: already there, only made the most recent.
        assert_eq!(preregister_plan(true, true, cache.contains(7)), Prereg::Touch);
        // Untracked windows (the desktop, a tool window) and a disabled animation: nothing.
        assert_eq!(preregister_plan(true, false, false), Prereg::Skip);
        assert_eq!(preregister_plan(false, true, false), Prereg::Skip);
        // GETMINRECT takes it instead of registering (~100 ms).
        assert_eq!(cache.take(7), Some(Entry(7)));
        assert!(!cache.contains(7), "in flight");
        // The flight is over: back in the cache for the restore.
        assert!(cache.insert(7, Entry(7)).is_empty());
        assert_eq!(cache.take(7), Some(Entry(7)));
        assert_eq!(cache.take(8), None, "a miss: register at GETMINRECT");
    }

    #[test]
    fn lru_evicts_oldest_and_destroyed() {
        let mut cache = ThumbCache::new(8);
        for k in 1..=8 {
            assert!(cache.insert(k, Entry(k)).is_empty());
        }
        // A ninth evicts the least recently active.
        assert_eq!(cache.insert(9, Entry(9)), vec![Entry(1)]);
        // Active again: no longer the oldest.
        assert!(cache.touch(2));
        assert_eq!(cache.insert(10, Entry(10)), vec![Entry(3)]);
        assert_eq!(cache.len(), 8);
        // Destroyed (HSHELL_WINDOWDESTROYED): handed back to be unregistered.
        assert_eq!(cache.take(5), Some(Entry(5)));
        // No longer tracked or gone: pruned.
        assert_eq!(cache.retain(|k| k != 6 && k != 7), vec![Entry(6), Entry(7)]);
        assert_eq!(cache.keys(), vec![4, 8, 9, 2, 10]);
        // Re-inserting a key replaces its entry rather than duplicating it.
        assert_eq!(cache.insert(4, Entry(4)), vec![Entry(4)]);
        assert_eq!(cache.keys(), vec![8, 9, 2, 10, 4]);
    }

    #[test]
    fn cache_cleared_on_stop() {
        let mut cache = ThumbCache::new(8);
        for k in 1..=3 {
            cache.insert(k, Entry(k));
        }
        assert_eq!(cache.clear(), vec![Entry(1), Entry(2), Entry(3)], "every thumbnail handed back to be unregistered");
        assert_eq!(cache.len(), 0);
        assert!(!cache.contains(1));
    }

    use std::cell::RefCell;

    /// A worker environment over fakes: `tracked` and the registrations are inspectable.
    struct Fakes {
        cache: Mutex<ThumbCache<Entry>>,
        tracked: RefCell<Vec<isize>>,
        registered: RefCell<Vec<isize>>,
    }

    impl Fakes {
        fn new() -> Self {
            Fakes { cache: Mutex::new(ThumbCache::new(THUMB_CACHE)), tracked: RefCell::default(), registered: RefCell::default() }
        }
        fn with_env<R>(&self, f: impl FnOnce(&WorkerEnv<'_, Entry>) -> R) -> R {
            let tracked = |h: isize| self.tracked.borrow().contains(&h);
            let register = |h: isize| {
                self.registered.borrow_mut().push(h);
                Some(Entry(h))
            };
            let env = WorkerEnv { cache: &self.cache, enabled: &|| true, tracked: &tracked, alive: &|_| true, register: &register, hide: &|_| {} };
            f(&env)
        }
    }

    #[test]
    fn untracked_activation_is_rechecked_and_cached() {
        let ms = Duration::from_millis;
        let fakes = Fakes::new();
        let mut rechecks = Rechecks::default();
        let t0 = Instant::now();
        // A new app's window activates before the apps service tracks it: nothing to register yet.
        fakes.with_env(|env| worker_activated(env, &mut rechecks, 7, t0));
        assert!(fakes.registered.borrow().is_empty());
        assert_eq!(rechecks.next_due(), Some(t0 + RECHECK_AFTER));
        // Not due yet.
        fakes.with_env(|env| worker_rechecks_due(env, &mut rechecks, t0 + ms(50)));
        assert!(fakes.registered.borrow().is_empty());
        // The apps service tracks it meanwhile; the re-check registers and caches it.
        fakes.tracked.borrow_mut().push(7);
        fakes.with_env(|env| worker_rechecks_due(env, &mut rechecks, t0 + RECHECK_AFTER));
        assert_eq!(*fakes.registered.borrow(), vec![7]);
        assert!(lock(&fakes.cache).contains(7));
        assert_eq!(rechecks.next_due(), None, "done: no more re-checks");
        // A window that never becomes tracked (a tool window) is re-checked RECHECKS times, then forgotten.
        fakes.with_env(|env| worker_activated(env, &mut rechecks, 9, t0));
        for i in 1..=u32::from(RECHECKS) {
            assert!(rechecks.next_due().is_some(), "try {i}");
            fakes.with_env(|env| worker_rechecks_due(env, &mut rechecks, t0 + RECHECK_AFTER * i));
        }
        assert_eq!(rechecks.next_due(), None);
        assert!(!lock(&fakes.cache).contains(9));
        assert_eq!(*fakes.registered.borrow(), vec![7]);
    }

    #[test]
    fn startup_foreground_is_cached_after_first_enumeration() {
        let fakes = Fakes::new();
        let mut rechecks = Rechecks::default();
        let t0 = Instant::now();
        // At start the apps service hasn't enumerated yet: the window in front isn't tracked.
        fakes.with_env(|env| worker_activated(env, &mut rechecks, 42, t0));
        assert!(fakes.registered.borrow().is_empty());
        // Its first window list arrives (AppsReady → the window in front again): cached, and its
        // pending re-checks are dropped.
        fakes.tracked.borrow_mut().push(42);
        fakes.with_env(|env| worker_activated(env, &mut rechecks, 42, t0 + Duration::from_millis(600)));
        assert_eq!(*fakes.registered.borrow(), vec![42]);
        assert!(lock(&fakes.cache).contains(42));
        assert_eq!(rechecks.next_due(), None);
        // The apps service's signal reaches the worker as AppsReady.
        let (tx, rx) = mpsc::channel();
        *WORKER.lock().unwrap() = Some(tx);
        apps_ready();
        *WORKER.lock().unwrap() = None;
        assert!(matches!(rx.try_recv(), Ok(ThumbJob::AppsReady)));
        // Without a worker (gate pending) it does nothing.
        apps_ready();
    }

    #[test]
    fn burst_of_minimizes_does_not_serialize_17ms_each() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut burst = Burst::default();
        // Win+M: five windows, each GETMINRECT arriving right after the previous answer.
        let mut now = t0;
        let mut total = Duration::ZERO;
        for _ in 0..5 {
            let wait = minimize_answer_wait(&mut burst, now);
            total += wait;
            now += wait;
            burst.answered(now);
            now += ms(1);
        }
        assert_eq!(total, FIRST_FRAME_WAIT, "one frame for the whole burst, not 5 × 17 ms");
        // A lone minimize later: its own full wait.
        assert_eq!(minimize_answer_wait(&mut burst, now + ms(500)), FIRST_FRAME_WAIT);
    }

    #[test]
    fn the_loop_never_waits_more_than_a_frame() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(frame_wait_ms(t0, t0), 8);
        assert_eq!(frame_wait_ms(t0, t0 + Duration::from_micros(3500)), 5, "rounded up");
        assert_eq!(frame_wait_ms(t0, t0 + ms(8)), 0, "due");
        assert_eq!(frame_wait_ms(t0, t0 + ms(40)), 0, "overdue: draw now");
        assert_eq!(frame_wait_ms(t0 + ms(100), t0), 8, "never more than one frame");
    }

    #[test]
    fn iconic_at_getminrect_means_minimize() {
        // Gate run 1: at GETMINRECT the window is already in its new state.
        assert_eq!(transition(true), Transition::Minimize);
        assert_eq!(transition(false), Transition::Restore);
    }

    #[test]
    fn the_thumbnail_fades_over_the_last_third() {
        assert_eq!(fade_out(0.0), 255);
        assert_eq!(fade_out(0.5), 255);
        assert_eq!(fade_out(2.0 / 3.0), 255);
        // Linear over the last third: at 0.75, a quarter of the way down (255 × 0.75 = 191.25).
        assert_eq!(fade_out(0.75), 191);
        assert_eq!(fade_out(1.0), 0);
        assert_eq!(fade_out(1.5), 0);
        assert_eq!(fade_out(-1.0), 255);
    }
}
