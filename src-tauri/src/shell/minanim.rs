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
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmFlush, DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromRect, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetWindowPlacement, GetWindowRect, IsIconic, IsWindow,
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
/// How long a minimize's answer waits for DWM to compose the first frame: one 60 Hz frame. A
/// sleep, for the same reason as [`HOLD_FRAME`]: the minimizing app waits on the answer.
const FIRST_FRAME_WAIT: Duration = Duration::from_millis(17);
/// Whether the live gate passed (`spike-minrect.md`): the flight reads as "into the icon" and
/// starts within a frame of Windows' fade. Until then GETMINRECT is never answered outside the
/// gate, so Windows' own minimize animation plays and the Settings switch has no effect. Go: set
/// true. No-go: leave false and set `Config::minimize_animation`'s default to false.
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
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
}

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
    let spawned = std::thread::Builder::new().name("minanim".into()).spawn(move || thread_main(app, gate));
    if let Err(e) = spawned {
        tracing::error!("minanim: could not start its thread: {e}");
    }
}

fn thread_main(app: AppHandle, gate: bool) {
    let (hook, overlay) = match create_windows(gate) {
        Ok(w) => w,
        Err(e) => {
            tracing::error!("minanim: {e:#}; minimize animation off");
            return;
        }
    };
    CTX.with(|c| *c.borrow_mut() = Some(Ctx { app, overlay, gate, placed: None, shown: false, flights: Vec::new(), next_id: 0 }));
    prewarm_overlay(overlay);
    if !unsafe { RegisterShellHookWindow(HWND(hook as _)) }.as_bool() {
        tracing::error!("minanim: RegisterShellHookWindow failed; minimize animation off");
        return;
    }
    tracing::info!("minanim: ready (hook 0x{hook:X}, overlay 0x{overlay:X})");
    let mut msg = MSG::default();
    loop {
        if animating() {
            // One frame: handle what arrived (a GETMINRECT may add a flight), draw, then wait for
            // DWM's next composition.
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == WM_QUIT {
                    return;
                }
                unsafe { DispatchMessageW(&msg) };
            }
            draw_frame();
            if unsafe { DwmFlush() }.is_err() {
                std::thread::sleep(Duration::from_millis(8));
            }
        } else {
            // At rest: block until a message comes. GetMessageW returns 0 on WM_QUIT, -1 on error.
            if unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 <= 0 {
                return;
            }
            unsafe { DispatchMessageW(&msg) };
        }
    }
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
    if shellhook != 0 && msg == shellhook && wp.0 as u32 == HSHELL_GETMINRECT {
        // Another app's thread waits on this answer: never unwind into it.
        if catch_unwind(AssertUnwindSafe(|| on_getminrect(lp))).unwrap_or(false) {
            return LRESULT(1);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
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
    let thumb = match Thumbnail::register(HWND(overlay as _), HWND(hwnd as _)) {
        Ok(t) => t,
        Err(e) => {
            // E.g. an elevated window: Windows' own animation plays.
            tracing::debug!("minanim: no thumbnail for 0x{hwnd:X}: {e}");
            return false;
        }
    };
    let registered = Instant::now();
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
        std::thread::sleep(FIRST_FRAME_WAIT);
        if gate {
            tracing::info!(
                "minanim gate: GETMINRECT 0x{hwnd:X} minimize {:?} -> {:?}: plan {} us, thumbnail {} us, first frame {} us, \
                 overlay shown {} us, composed and answered {} us after arrival",
                plan.from,
                plan.to,
                us(planned, arrived),
                us(registered, planned),
                us(first_frame, registered),
                us(shown, first_frame),
                arrived.elapsed().as_micros()
            );
        }
    } else {
        hold_restore(id, duration);
        if gate {
            tracing::info!(
                "minanim gate: GETMINRECT 0x{hwnd:X} restore {:?} -> {:?}: plan {} us, thumbnail {} us, first frame {} us, \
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

fn remove_flight(id: u64) {
    let (removed, empty, overlay) = CTX.with(|c| {
        let mut c = c.borrow_mut();
        let Some(c) = c.as_mut() else { return (None, false, 0) };
        let removed = c.flights.iter().position(|f| f.id == id).map(|i| c.flights.remove(i));
        (removed, c.flights.is_empty(), c.overlay)
    });
    drop(removed);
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
    let Some((mut flights, overlay, placed)) =
        CTX.with(|c| c.borrow_mut().as_mut().map(|c| (std::mem::take(&mut c.flights), c.overlay, c.placed)))
    else {
        return;
    };
    let origin = placed.map_or((0, 0), |m| (m.left, m.top));
    let now = Instant::now();
    flights.retain(|f| f.draw(now, origin));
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
