//! The tray button (v2 spec §5.10): opens Windows' own hidden-icons panel above the dock's tray
//! tile. Recipe from the tray spike.
//!
//! While the dock hides the taskbar ("Hide completely"), Explorer's trays are `SW_HIDE`d and UI
//! Automation sees nothing under them. So a click, on the shell message thread (which hosts the
//! taskbar guard):
//! 1. suspends the guard ([`taskbar::suspend_guard`]),
//! 2. moves `Shell_TrayWnd` below its monitor unless it already sits there,
//! 3. `SW_SHOWNA`s it, finds the chevron (the first `SystemTray.NormalButton`, preferring one named
//!    "… Hidden Icons") with UI Automation and invokes it,
//! 4. `SW_HIDE`s it at once and puts it back where it was, then resumes the guard.
//!
//! Steps 2–4 are scope-guarded: an error or a panic still hides the tray and resumes the guard
//! ([`press_chevron`]). Windows' panel (`TopLevelWindowForOverflowXamlIsland`, Explorer's) opens
//! ~30 ms later; a WinEvent hook on Explorer's window shows and hides moves it next to the tile
//! when it shows. A click while it is open presses the chevron again, which closes it. In
//! Auto-hide mode the tray is visible and is pressed as it is. If the chevron can't be found
//! (the hidden-icon menu is turned off, or Windows changed), Taskbar settings open instead.
//!
//! Nothing here is cached: Explorer's HWNDs and pid change on every restart.

use std::cell::RefCell;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use tauri::{AppHandle, Manager};
use windows::core::{w, Interface, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationInvokePattern, SetWinEventHook, TreeScope_Descendants,
    UnhookWinEvent, HWINEVENTHOOK, UIA_ClassNamePropertyId, UIA_InvokePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowW, GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, KillTimer,
    SetTimer, SetWindowPos, ShowWindow, EVENT_OBJECT_HIDE, EVENT_OBJECT_SHOW, OBJID_WINDOW, SWP_ASYNCWINDOWPOS,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNA, WINEVENT_OUTOFCONTEXT,
};

use super::geometry::{Edge, Rect};
use super::{ms_settings, msgwindow, taskbar};
use crate::config::Config;
use crate::popover::{anchor_to_screen, popover_position, AnchorRect};

/// Windows' hidden-icons panel. `FindWindow` misses it (another window band): use [`find_panel`].
const PANEL_CLASS: &str = "TopLevelWindowForOverflowXamlIsland";
/// The chevron's UI Automation class. Other tray buttons (the input indicator) share it.
const CHEVRON_CLASS: &str = "SystemTray.NormalButton";
/// Between the tile and the panel (DIPs).
const GAP_DIP: f64 = 8.0;
/// A tray whose top is this close to its monitor's bottom already sits off-screen (auto-hide).
const OFFSCREEN_SLACK: i32 = 4;
/// UI Automation needs a moment after the show (the spike found the chevron 64–67 ms later):
/// retry the search this often, for at most this long.
const FIND_RETRY: Duration = Duration::from_millis(15);
const FIND_BUDGET: Duration = Duration::from_millis(250);
/// Caps on one UI Automation call, so a hung Explorer can't keep the tray shown for long.
const UIA_CONNECTION_TIMEOUT_MS: u32 = 300;
const UIA_TRANSACTION_TIMEOUT_MS: u32 = 500;
/// How long to wait for the panel to show after a press before giving up on placing it.
const PANEL_WAIT_MS: u32 = 1000;
/// A panel that hid this recently was closed by the press of the click being handled (Windows
/// closes it on an outside press): the click leaves it closed instead of reopening it.
const PRESS_CLOSED: Duration = Duration::from_millis(400);

/// Top-left corner (screen px) for Windows' panel of size `panel`, centered on the tray `tile`,
/// `gap` away from it (above for a bottom dock, below for a top dock), kept inside `monitor`.
pub fn panel_position(tile: Rect, panel: (i32, i32), monitor: Rect, edge: Edge, gap: i32) -> (i32, i32) {
    // The popovers' rule, with the monitor as the bounds.
    popover_position(tile, panel, monitor, gap, edge)
}

/// What a click on the tray tile does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClickPlan {
    Open,
    /// The panel is open: press the chevron again, which closes it.
    Close,
    /// The press of this very click closed the panel ([`PRESS_CLOSED`]).
    Leave,
}

/// `hidden_ago`: how long ago the panel last hid, if it did since the last click.
fn click_plan(panel_visible: bool, hidden_ago: Option<Duration>) -> ClickPlan {
    match hidden_ago {
        _ if panel_visible => ClickPlan::Close,
        Some(ago) if ago <= PRESS_CLOSED => ClickPlan::Leave,
        _ => ClickPlan::Open,
    }
}

/// Index of the chevron among the tray's [`CHEVRON_CLASS`] buttons (their names, in tree order):
/// the first named like "Show Hidden Icons", else the first (localized Windows).
fn pick_chevron(names: &[String]) -> Option<usize> {
    names.iter().position(|n| n.to_lowercase().contains("hidden icons")).or((!names.is_empty()).then_some(0))
}

/// The chevron couldn't be found: the hidden-icon menu is off, or Windows changed its tree.
#[derive(Debug)]
struct NoChevron;

impl std::fmt::Display for NoChevron {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no {CHEVRON_CLASS} under Shell_TrayWnd")
    }
}

impl std::error::Error for NoChevron {}

/// One press of Explorer's chevron, step by step: the Win32 / UI Automation side, faked in tests.
trait ChevronSteps {
    /// `Shell_TrayWnd`, found afresh (it changes on every Explorer restart).
    fn tray(&self) -> anyhow::Result<isize>;
    fn tray_visible(&self, tray: isize) -> bool;
    /// Moves the tray below its monitor unless it already sits there; returns where it was if
    /// it moved, so [`ChevronSteps::hide`] can put it back.
    fn ensure_offscreen(&self, tray: isize) -> anyhow::Result<Option<Rect>>;
    fn show(&self, tray: isize);
    /// `SW_HIDE`, then back to `moved_from` (while hidden) if [`ChevronSteps::ensure_offscreen`] moved it.
    fn hide(&self, tray: isize, moved_from: Option<Rect>);
    /// Finds the chevron with UI Automation and invokes it.
    fn invoke_chevron(&self, tray: isize) -> anyhow::Result<()>;
}

/// Presses the chevron. A hidden tray is shown for the press only, with the guard suspended;
/// both are undone on every path, an error or a panic included (drops run while unwinding: the
/// tray is hidden and put back first, then the guard resumes).
fn press_chevron(steps: &impl ChevronSteps) -> anyhow::Result<()> {
    let tray = steps.tray()?;
    if steps.tray_visible(tray) {
        // Auto-hide mode, or a taskbar we never hid: the chevron is reachable as it is.
        return steps.invoke_chevron(tray);
    }
    let _suspension = taskbar::suspend_guard();
    debug_assert!(taskbar::guard_suspended(), "the guard must not re-hide the tray mid-press");
    let moved_from = steps.ensure_offscreen(tray)?;
    steps.show(tray);
    let _hide = OnDrop(|| steps.hide(tray, moved_from));
    steps.invoke_chevron(tray)
}

/// The real steps.
struct Win32Steps;

impl ChevronSteps for Win32Steps {
    fn tray(&self) -> anyhow::Result<isize> {
        let tray = unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) }.context("no Shell_TrayWnd (Explorer not running?)")?;
        Ok(tray.0 as isize)
    }

    fn tray_visible(&self, tray: isize) -> bool {
        unsafe { IsWindowVisible(HWND(tray as _)) }.as_bool()
    }

    fn ensure_offscreen(&self, tray: isize) -> anyhow::Result<Option<Rect>> {
        let h = HWND(tray as _);
        let mut r = RECT::default();
        unsafe { GetWindowRect(h, &mut r) }.context("GetWindowRect(Shell_TrayWnd)")?;
        let rect = Rect::from(r);
        let monitor = monitor_of(h).context("no monitor for Shell_TrayWnd")?;
        // The live check reads this line: where the tray was before the brief show.
        tracing::info!("tray: Shell_TrayWnd at {rect:?} before the show (monitor bottom {})", monitor.bottom);
        if rect.top >= monitor.bottom - OFFSCREEN_SLACK {
            return Ok(None);
        }
        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
        unsafe { SetWindowPos(h, None, rect.left, monitor.bottom, 0, 0, flags) }.context("moving Shell_TrayWnd off-screen")?;
        Ok(Some(rect))
    }

    fn show(&self, tray: isize) {
        let _ = unsafe { ShowWindow(HWND(tray as _), SW_SHOWNA) };
    }

    fn hide(&self, tray: isize, moved_from: Option<Rect>) {
        let h = HWND(tray as _);
        let _ = unsafe { ShowWindow(h, SW_HIDE) };
        if let Some(r) = moved_from {
            let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
            if let Err(e) = unsafe { SetWindowPos(h, None, r.left, r.top, 0, 0, flags) } {
                tracing::warn!("tray: putting Shell_TrayWnd back at {r:?}: {e}");
            }
        }
    }

    fn invoke_chevron(&self, tray: isize) -> anyhow::Result<()> {
        let uia: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.context("creating UI Automation")?;
        if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
            let _ = unsafe { uia2.SetConnectionTimeout(UIA_CONNECTION_TIMEOUT_MS) };
            let _ = unsafe { uia2.SetTransactionTimeout(UIA_TRANSACTION_TIMEOUT_MS) };
        }
        let class = unsafe { uia.CreatePropertyCondition(UIA_ClassNamePropertyId, &VARIANT::from(CHEVRON_CLASS)) }?;
        let started = Instant::now();
        loop {
            let root = unsafe { uia.ElementFromHandle(HWND(tray as _)) }.context("UI Automation: Shell_TrayWnd")?;
            let found = unsafe { root.FindAll(TreeScope_Descendants, &class) }.context("UI Automation: FindAll")?;
            let n = unsafe { found.Length() }?;
            let names: Vec<String> = (0..n)
                .map(|i| unsafe { found.GetElement(i).and_then(|e| e.CurrentName()) }.map(|b| b.to_string()).unwrap_or_default())
                .collect();
            if let Some(i) = pick_chevron(&names) {
                let chevron = unsafe { found.GetElement(i as i32) }?;
                let invoke: IUIAutomationInvokePattern = unsafe { chevron.GetCurrentPatternAs(UIA_InvokePatternId) }?;
                unsafe { invoke.Invoke() }.context("UI Automation: Invoke")?;
                tracing::info!(
                    "tray: invoked {:?} ({n} tray button(s)) {} ms after the show",
                    names[i],
                    started.elapsed().as_millis()
                );
                return Ok(());
            }
            if started.elapsed() >= FIND_BUDGET {
                return Err(NoChevron.into());
            }
            std::thread::sleep(FIND_RETRY);
        }
    }
}

/// `CoInitializeEx(MTA)` for one click on the shell message thread. Multithreaded, so UI
/// Automation's cross-process calls don't pump this thread's messages (the guard hook, the job
/// queue) re-entrantly in the middle of the press.
struct Mta(bool);

impl Mta {
    fn init() -> Self {
        Mta(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Mta {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Runs `f` when dropped (on unwinding too).
struct OnDrop<F: FnMut()>(F);

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Where to put the panel when it shows.
#[derive(Clone, Copy, Debug)]
struct Target {
    tile: Rect,
    monitor: Rect,
    edge: Edge,
    gap: i32,
}

/// The panel watch, on the shell message thread only (the hook and timer callbacks run there).
#[derive(Default)]
struct Watch {
    /// The `EVENT_OBJECT_SHOW..HIDE` hook on Explorer's process, 0 = none. It stays while the
    /// panel is open, to see it close.
    hook: isize,
    /// The give-up timer for a panel that never shows, 0 = none.
    timer: usize,
    /// Set from the press until the panel shows and is placed.
    target: Option<Target>,
    /// When the panel last hid on its own (an outside press); consumed by the next click.
    hidden_at: Option<Instant>,
    /// A click is closing the panel: its hide isn't the panel closing on its own.
    closing: bool,
}

thread_local! {
    static WATCH: RefCell<Watch> = RefCell::new(Watch::default());
}

/// The tray tile was clicked (`anchor`: its rect in dock-window CSS px): opens Windows'
/// hidden-icons panel next to it, or closes it when it is open.
#[tauri::command]
pub fn tray_click(app: AppHandle, anchor: AnchorRect) {
    let placed = || -> anyhow::Result<(Rect, Edge, i32)> {
        let dock = app.get_webview_window("dock").context("dock window missing")?;
        let origin = dock.inner_position()?;
        let scale = dock.scale_factor()?;
        let edge = Edge::from(app.state::<Mutex<Config>>().lock().unwrap_or_else(PoisonError::into_inner).edge);
        Ok((anchor_to_screen(anchor, (origin.x, origin.y), scale), edge, (GAP_DIP * scale).round() as i32))
    };
    match placed() {
        Ok((tile, edge, gap)) => {
            let app = app.clone();
            msgwindow::run_on_msg_thread(Box::new(move || on_click(&app, tile, edge, gap)));
        }
        Err(e) => tracing::warn!("tray_click: {e:#}"),
    }
}

/// One click, on the shell message thread.
fn on_click(app: &AppHandle, tile: Rect, edge: Edge, gap: i32) {
    let _com = Mta::init();
    let steps = Win32Steps;
    let pid = steps.tray().map(window_pid).unwrap_or(0);
    let visible = pid != 0 && find_panel(pid).is_some_and(|p| unsafe { IsWindowVisible(HWND(p as _)) }.as_bool());
    let hidden_ago = WATCH.with(|w| w.borrow_mut().hidden_at.take()).map(|at| at.elapsed());
    match click_plan(visible, hidden_ago) {
        ClickPlan::Leave => tracing::info!("tray: the press closed the panel; leaving it closed"),
        ClickPlan::Close => {
            WATCH.with(|w| w.borrow_mut().closing = true);
            if let Err(e) = press_chevron(&steps) {
                WATCH.with(|w| w.borrow_mut().closing = false);
                tracing::warn!("tray: closing the hidden-icons panel: {e:#}");
            }
        }
        ClickPlan::Open => {
            if pid != 0 {
                watch_panel(pid, Target { tile, monitor: monitor_at(tile).unwrap_or(tile), edge, gap });
            }
            if let Err(e) = press_chevron(&steps) {
                stop_watching();
                tracing::warn!("tray: couldn't open Windows' hidden-icons panel ({e:#}); opening Taskbar settings instead");
                open_taskbar_settings(app);
            }
        }
    }
}

/// The fallback: Windows' Taskbar settings page (where the hidden-icon menu is turned on).
fn open_taskbar_settings(app: &AppHandle) {
    // ShellExecuteEx wants the main thread's COM apartment (see `ms_settings::open_settings`).
    let opened = app.run_on_main_thread(|| {
        if let Err(e) = ms_settings::open_settings("ms-settings:taskbar".into()) {
            tracing::warn!("tray: opening Taskbar settings: {e}");
        }
    });
    if let Err(e) = opened {
        tracing::warn!("tray: opening Taskbar settings: {e}");
    }
}

/// Hooks Explorer's (`pid`) window shows and hides until the panel shows (then it is placed at
/// `target`) and hides again, or [`PANEL_WAIT_MS`] pass without it showing.
fn watch_panel(pid: u32, target: Target) {
    stop_watching();
    let hook = unsafe { SetWinEventHook(EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE, None, Some(panel_event), pid, 0, WINEVENT_OUTOFCONTEXT) };
    if hook.is_invalid() {
        tracing::warn!("tray: SetWinEventHook failed; the panel opens where Windows puts it");
        return;
    }
    let timer = unsafe { SetTimer(None, 0, PANEL_WAIT_MS, Some(panel_wait_over)) };
    WATCH.with(|w| {
        let mut w = w.borrow_mut();
        w.hook = hook.0 as isize;
        w.timer = timer;
        w.target = Some(target);
        w.closing = false;
    });
}

/// Removes the hook and the timer.
fn stop_watching() {
    let (hook, timer) = WATCH.with(|w| {
        let mut w = w.borrow_mut();
        w.target = None;
        (std::mem::take(&mut w.hook), std::mem::take(&mut w.timer))
    });
    stop_timer(timer);
    if hook != 0 {
        let _ = unsafe { UnhookWinEvent(HWINEVENTHOOK(hook as _)) };
    }
}

fn stop_timer(timer: usize) {
    if timer != 0 {
        let _ = unsafe { KillTimer(None, timer) };
    }
}

/// The give-up timer: a panel that never showed isn't waited for any longer. One that showed
/// keeps the hook, to see it close.
unsafe extern "system" fn panel_wait_over(_hwnd: HWND, _msg: u32, _id: usize, _time: u32) {
    let (timer, never_showed) = WATCH.with(|w| {
        let mut w = w.borrow_mut();
        (std::mem::take(&mut w.timer), w.target.is_some())
    });
    stop_timer(timer);
    if never_showed {
        tracing::warn!("tray: the hidden-icons panel didn't show within {PANEL_WAIT_MS} ms");
        stop_watching();
    }
}

/// Explorer showed or hid a window: places the panel when it shows, notes when it hides.
unsafe extern "system" fn panel_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 || !has_class(hwnd, PANEL_CLASS) {
        return;
    }
    match event {
        EVENT_OBJECT_SHOW => {
            let (target, timer) = WATCH.with(|w| {
                let mut w = w.borrow_mut();
                (w.target.take(), std::mem::take(&mut w.timer))
            });
            stop_timer(timer);
            if let Some(target) = target {
                place_panel(hwnd, target);
            }
        }
        EVENT_OBJECT_HIDE => {
            WATCH.with(|w| {
                let mut w = w.borrow_mut();
                if !std::mem::take(&mut w.closing) {
                    w.hidden_at = Some(Instant::now());
                }
            });
            stop_watching();
        }
        _ => {}
    }
}

/// Moves the panel to [`panel_position`]. Async, so a busy Explorer never stalls this thread.
fn place_panel(panel: HWND, t: Target) {
    let mut r = RECT::default();
    if unsafe { GetWindowRect(panel, &mut r) }.is_err() {
        return;
    }
    let shown = Rect::from(r);
    let (x, y) = panel_position(t.tile, (shown.width(), shown.height()), t.monitor, t.edge, t.gap);
    let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    match unsafe { SetWindowPos(panel, None, x, y, 0, 0, flags) } {
        Ok(()) => tracing::info!("tray: panel shown at {shown:?}; moved to ({x}, {y}) for the tile at {:?}", t.tile),
        Err(e) => tracing::warn!("tray: moving the panel: {e}"),
    }
}

fn has_class(hwnd: HWND, class: &str) -> bool {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    n > 0 && class.encode_utf16().eq(buf[..n as usize].iter().copied())
}

fn window_pid(hwnd: isize) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(HWND(hwnd as _), Some(&mut pid)) };
    pid
}

/// Explorer's (`pid`) hidden-icons panel window, if it exists. `EnumWindows`, not `FindWindow`:
/// the panel lives in another window band, where `FindWindow` doesn't look.
fn find_panel(pid: u32) -> Option<isize> {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        // SAFETY: `l` is the `&mut (u32, isize)` passed below, alive for the whole EnumWindows call.
        let (pid, found) = unsafe { &mut *(l.0 as *mut (u32, isize)) };
        if window_pid(h.0 as isize) == *pid && has_class(h, PANEL_CLASS) {
            *found = h.0 as isize;
            return false.into();
        }
        true.into()
    }
    let mut state = (pid, 0isize);
    // Stopping early makes EnumWindows report an error; the result is in `state`.
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut state as *mut (u32, isize) as isize)) };
    Some(state.1).filter(|&h| h != 0)
}

fn monitor_info(mon: windows::Win32::Graphics::Gdi::HMONITOR) -> Option<Rect> {
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool().then(|| mi.rcMonitor.into())
}

fn monitor_of(hwnd: HWND) -> Option<Rect> {
    monitor_info(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
}

fn monitor_at(r: Rect) -> Option<Rect> {
    let center = POINT { x: r.left + r.width() / 2, y: r.top + r.height() / 2 };
    monitor_info(unsafe { MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::taskbar::{self, SUSPENSION_TEST_LOCK};
    use std::cell::RefCell;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::PoisonError;

    #[derive(Clone, Copy)]
    enum Invoke {
        Works,
        Fails,
        Panics,
    }

    /// Records each step, and whether the guard was suspended when the chevron was invoked.
    struct Fake {
        visible: bool,
        invoke: Invoke,
        calls: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(visible: bool, invoke: Invoke) -> Self {
            Fake { visible, invoke, calls: RefCell::new(Vec::new()) }
        }
        fn log(&self, s: &str) {
            self.calls.borrow_mut().push(s.to_string());
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    const MOVED_FROM: Rect = Rect { left: 0, top: 1032, right: 1920, bottom: 1080 };

    impl ChevronSteps for Fake {
        fn tray(&self) -> anyhow::Result<isize> {
            Ok(0x10146)
        }
        fn tray_visible(&self, _tray: isize) -> bool {
            self.visible
        }
        fn ensure_offscreen(&self, _tray: isize) -> anyhow::Result<Option<Rect>> {
            self.log("offscreen");
            Ok(Some(MOVED_FROM))
        }
        fn show(&self, _tray: isize) {
            self.log("show");
        }
        fn hide(&self, _tray: isize, moved_from: Option<Rect>) {
            assert_eq!(moved_from, Some(MOVED_FROM), "the tray goes back where it was");
            self.log("hide");
        }
        fn invoke_chevron(&self, _tray: isize) -> anyhow::Result<()> {
            self.log(if taskbar::guard_suspended() { "invoke (suspended)" } else { "invoke" });
            match self.invoke {
                Invoke::Works => Ok(()),
                Invoke::Fails => anyhow::bail!("UIA threw"),
                Invoke::Panics => panic!("UIA panicked"),
            }
        }
    }

    #[test]
    fn tray_op_resumes_guard_on_error_and_panic() {
        let _one_at_a_time = SUSPENSION_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let shown_and_hidden = ["offscreen", "show", "invoke (suspended)", "hide"];

        let fails = Fake::new(false, Invoke::Fails);
        assert!(press_chevron(&fails).is_err());
        assert!(!taskbar::guard_suspended(), "resumed after an error");
        assert_eq!(fails.calls(), shown_and_hidden);

        let panics = Fake::new(false, Invoke::Panics);
        assert!(catch_unwind(AssertUnwindSafe(|| press_chevron(&panics))).is_err());
        assert!(!taskbar::guard_suspended(), "resumed after a panic");
        assert_eq!(panics.calls(), shown_and_hidden, "the tray is hidden again while unwinding");

        let works = Fake::new(false, Invoke::Works);
        assert!(press_chevron(&works).is_ok());
        assert!(!taskbar::guard_suspended());
        assert_eq!(works.calls(), shown_and_hidden);
    }

    #[test]
    fn a_visible_tray_is_pressed_without_show_hide_or_suspension() {
        // Auto-hide mode (or a taskbar we never hid): the chevron is reachable as it is.
        let _one_at_a_time = SUSPENSION_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let fake = Fake::new(true, Invoke::Works);
        assert!(press_chevron(&fake).is_ok());
        assert_eq!(fake.calls(), ["invoke"]);
    }

    const FHD: Rect = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };

    #[test]
    fn panel_above_tile_bottom_edge() {
        let tile = Rect { left: 1500, top: 1020, right: 1540, bottom: 1068 };
        assert_eq!(panel_position(tile, (234, 74), FHD, Edge::Bottom, 8), (1403, 938));
    }
    #[test]
    fn panel_below_tile_top_edge() {
        let tile = Rect { left: 1500, top: 12, right: 1540, bottom: 60 };
        assert_eq!(panel_position(tile, (234, 74), FHD, Edge::Top, 8), (1403, 68));
    }
    #[test]
    fn panel_clamped_to_monitor() {
        // A tile at the far right: the panel stops `gap` inside the monitor's right edge.
        let right = Rect { left: 1880, top: 1020, right: 1910, bottom: 1068 };
        assert_eq!(panel_position(right, (234, 74), FHD, Edge::Bottom, 8), (1678, 938));
        // ...and at the far left, `gap` inside the left edge.
        let left = Rect { left: 4, top: 1020, right: 34, bottom: 1068 };
        assert_eq!(panel_position(left, (234, 74), FHD, Edge::Bottom, 8), (8, 938));
        // On the second monitor, clamped to that monitor, not to the primary.
        let second = Rect { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let tile = Rect { left: 1925, top: 1020, right: 1955, bottom: 1068 };
        assert_eq!(panel_position(tile, (234, 74), second, Edge::Bottom, 8).0, 1928);
    }

    #[test]
    fn the_chevron_is_the_hidden_icons_button_else_the_first() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(pick_chevron(&names(&["ENG", "Show Hidden Icons", "Wi-Fi"])), Some(1));
        assert_eq!(pick_chevron(&names(&["show hidden icons"])), Some(0));
        // Localized Windows: the first in tree order (the spike's finding).
        assert_eq!(pick_chevron(&names(&["Ausgeblendete Symbole einblenden", "DEU"])), Some(0));
        assert_eq!(pick_chevron(&[]), None);
    }

    #[test]
    fn a_click_opens_closes_or_leaves_the_panel() {
        let ms = Duration::from_millis;
        assert_eq!(click_plan(false, None), ClickPlan::Open);
        assert_eq!(click_plan(true, None), ClickPlan::Close);
        assert_eq!(click_plan(true, Some(ms(50))), ClickPlan::Close);
        // Windows closed it on this click's own press: leave it closed.
        assert_eq!(click_plan(false, Some(ms(120))), ClickPlan::Leave);
        assert_eq!(click_plan(false, Some(ms(400))), ClickPlan::Leave);
        // Closed a while ago (Esc, a click elsewhere): this click opens it.
        assert_eq!(click_plan(false, Some(ms(401))), ClickPlan::Open);
    }
}
