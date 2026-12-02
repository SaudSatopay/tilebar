//! The tray button (v2 spec §5.10): opens Windows' own hidden-icons panel above the dock's tray
//! tile. Recipe from the tray spike.
//!
//! While the dock hides the taskbar ("Hide completely"), Explorer's trays are `SW_HIDE`d and UI
//! Automation sees nothing under them. So a click, on the shell message thread (which hosts the
//! taskbar guard):
//! 1. readies UI Automation (created once, kept) before anything is shown,
//! 2. takes the taskbar op lock, so a quit or restore waits for the press instead of landing in
//!    the middle of it, and notes the hidden state it found,
//! 3. moves `Shell_TrayWnd` below the virtual screen, suspends the guard
//!    ([`taskbar::suspend_guard`]) and shows the tray (`SW_SHOWNA`),
//! 4. finds the chevron (the first `SystemTray.NormalButton`, preferring one named "… Hidden
//!    Icons") and invokes it, all within [`PRESS_CAP`] of the show,
//! 5. hides the tray again only if the taskbar is still in the hidden state it found (no restore
//!    ran meanwhile), puts it back where it was, then resumes the guard.
//!
//! Step 5 is scope-guarded, so an error or a panic runs it too ([`press_chevron`]). Every call on
//! Explorer's windows is asynchronous (`ShowWindowAsync`, `SWP_ASYNCWINDOWPOS`): a hung Explorer
//! can't freeze the shell message thread with the guard suspended. Windows' panel
//! (`TopLevelWindowForOverflowXamlIsland`, Explorer's) opens ~30 ms later; a WinEvent hook on
//! Explorer's window shows and hides moves it next to the tile when it shows. A click while it is
//! open presses the chevron again, which closes it. In Auto-hide mode the tray is visible and is
//! pressed as it is. If the chevron can't be found in time (the hidden-icon menu is turned off,
//! Windows changed, Explorer is slow), Taskbar settings open instead; a missing chevron is
//! remembered for [`NO_CHEVRON_MEMORY`], so repeated clicks don't flash the tray each time.
//!
//! Explorer's HWNDs and pid are never cached: they change on every restart.

use std::cell::{Cell, RefCell};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use tauri::{AppHandle, Manager};
use windows::core::{w, Interface, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationCondition, IUIAutomationElementArray, IUIAutomationInvokePattern,
    SetWinEventHook, TreeScope_Children, TreeScope_Descendants, UnhookWinEvent, HWINEVENTHOOK, UIA_ClassNamePropertyId,
    UIA_InvokePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowW, GetClassNameW, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, IsHungAppWindow,
    IsWindowVisible, KillTimer, SetTimer, SetWindowPos, ShowWindowAsync, EVENT_OBJECT_HIDE, EVENT_OBJECT_SHOW, OBJID_WINDOW,
    SM_CYVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNA,
    WINEVENT_OUTOFCONTEXT,
};

use super::geometry::{Edge, Rect};
use super::taskbar::HiddenState;
use super::{ms_settings, msgwindow, taskbar};
use crate::config::Config;
use crate::popover::{anchor_to_screen, popover_position, AnchorRect};

/// Windows' hidden-icons panel. `FindWindow` misses it (another window band): use [`find_panel`].
const PANEL_CLASS: &str = "TopLevelWindowForOverflowXamlIsland";
/// The chevron's UI Automation class. Other tray buttons (the input indicator) share it.
const CHEVRON_CLASS: &str = "SystemTray.NormalButton";
/// Between the tile and the panel (DIPs).
const GAP_DIP: f64 = 8.0;
/// The longest the tray stays shown (and the guard suspended) for one press: show → find →
/// invoke. Past it the press gives up, and Taskbar settings open instead.
const PRESS_CAP: Duration = Duration::from_millis(150);
/// UI Automation needs a moment after the show (the spike found the chevron 64–67 ms later):
/// the search is retried this often within [`PRESS_CAP`].
const FIND_RETRY: Duration = Duration::from_millis(15);
/// Each UI Automation call is capped by the press time left, but never below this.
const UIA_MIN_TIMEOUT_MS: u32 = 10;
/// After a press found no chevron, clicks go straight to Taskbar settings for this long.
const NO_CHEVRON_MEMORY: Duration = Duration::from_secs(10);
/// How long to wait for the panel to show after a press before giving up on placing it.
const PANEL_WAIT_MS: u32 = 1000;
/// A panel that hid this recently was closed by the press of the click being handled (Windows
/// closes it on an outside press): the click leaves it closed instead of reopening it.
const PRESS_CLOSED: Duration = Duration::from_millis(400);
/// A click this soon after the last press ended is dropped: that press's hide may still be on its
/// way to Explorer, so the tray could look visible and the click take the wrong path.
const CLICK_DEBOUNCE: Duration = Duration::from_millis(300);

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

/// What one chevron search saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    /// The button to press (index among the tray's [`CHEVRON_CLASS`] buttons).
    Chevron(usize),
    /// The search completed and found no button at all.
    NoButtons,
    /// A button's name couldn't be read (a timeout) and no readable one is the chevron: it might
    /// be the unreadable one, so nothing is pressed.
    Unsure,
}

/// The chevron among the tray's [`CHEVRON_CLASS`] buttons, by their names in tree order (`None`:
/// the name couldn't be read): the first named like "Show Hidden Icons"; else, only if every name
/// was read, the first button (localized Windows, the spike's finding). An unread name never lets
/// another button be pressed.
fn pick_chevron(names: &[Option<String>]) -> Pick {
    let named = names.iter().position(|n| n.as_deref().is_some_and(|n| n.to_lowercase().contains("hidden icons")));
    match named {
        Some(i) => Pick::Chevron(i),
        None if names.is_empty() => Pick::NoButtons,
        None if names.iter().any(Option::is_none) => Pick::Unsure,
        None => Pick::Chevron(0),
    }
}

/// Whether a press that gave up after `last` (the last search's pick; `None`: a call in it failed
/// or timed out) found the chevron really missing, which is remembered: the search completed, the
/// tray's tree was `populated`, and there was no button. A timeout or a cold tree is not.
fn really_missing(last: Option<Pick>, populated: bool) -> bool {
    last == Some(Pick::NoButtons) && populated
}

/// The plan for a click at `now`, or `None` when it is dropped ([`debounced`]). The panel's
/// recorded hide (`hidden_at`) is consumed either way, so a dropped click can't leave it behind to
/// turn the next real click into a [`ClickPlan::Leave`].
fn click_after(last_press: Option<Instant>, hidden_at: &mut Option<Instant>, panel_visible: bool, now: Instant) -> Option<ClickPlan> {
    let hidden_ago = hidden_at.take().map(|at| now.saturating_duration_since(at));
    (!debounced(last_press, now)).then(|| click_plan(panel_visible, hidden_ago))
}

/// Whether a click at `now` is dropped because the last press ended less than
/// [`CLICK_DEBOUNCE`] ago.
fn debounced(last_press: Option<Instant>, now: Instant) -> bool {
    last_press.is_some_and(|at| now.saturating_duration_since(at) < CLICK_DEBOUNCE)
}

/// The next step of the chevron search, given the press time `left` and whether this attempt
/// `found` it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    Invoke,
    /// Search again after [`FIND_RETRY`].
    Retry,
    /// Out of time: hide the tray, resume the guard, open Taskbar settings.
    GiveUp,
}

fn attempt_plan(left: Duration, found: bool) -> Attempt {
    match found {
        true if !left.is_zero() => Attempt::Invoke,
        false if left > FIND_RETRY => Attempt::Retry,
        _ => Attempt::GiveUp,
    }
}

/// Whether a press for Explorer `pid` at `now` can go straight to Taskbar settings: that
/// Explorer's chevron was missing less than [`NO_CHEVRON_MEMORY`] ago.
fn chevron_known_missing(missing: Option<(u32, Instant)>, pid: u32, now: Instant) -> bool {
    missing.is_some_and(|(p, at)| p == pid && now.saturating_duration_since(at) < NO_CHEVRON_MEMORY)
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
    /// Everything that can be readied before the tray is shown (UI Automation and its search
    /// condition); refuses when Explorer's tray thread is hung.
    fn prepare(&self, tray: isize) -> anyhow::Result<()>;
    /// [`taskbar::hidden_state`].
    fn hidden_state(&self) -> Option<HiddenState>;
    /// [`taskbar::still_hidden`].
    fn still_hidden(&self, found: HiddenState) -> bool;
    /// Moves the tray below the virtual screen unless it already sits there; returns where it
    /// was if it moved, for [`ChevronSteps::put_back`].
    fn move_offscreen(&self, tray: isize) -> anyhow::Result<Option<Rect>>;
    fn show(&self, tray: isize);
    fn hide(&self, tray: isize);
    fn put_back(&self, tray: isize, to: Rect);
    /// Finds the chevron with UI Automation and invokes it, before `deadline`.
    fn invoke_chevron(&self, tray: isize, deadline: Instant) -> anyhow::Result<()>;
}

/// Presses the chevron. UI Automation is readied first, outside the op lock and before anything
/// is shown. Then, holding the op lock (a quit or restore waits for the press, ≤ [`PRESS_CAP`]):
/// a visible tray (Auto-hide mode) is pressed as it is; a hidden one is moved off-screen, shown
/// with the guard suspended, pressed within [`PRESS_CAP`] of the show, and cleaned up on every
/// path, a panic included (drops run while unwinding, in reverse order: the tray is hidden and put
/// back, the guard resumes, then the lock is released).
///
/// The cleanup hides the tray again only if the taskbar is still in the hidden state the press
/// found ([`taskbar::still_hidden`]). A restore that ran anyway (the panic hook, or
/// `WM_ENDSESSION`, which don't wait for the lock forever) showed the trays for good, and hiding
/// one again would leave the user without a taskbar after the dock quits.
fn press_chevron(steps: &impl ChevronSteps) -> anyhow::Result<()> {
    let tray = steps.tray()?;
    steps.prepare(tray)?;
    let _ops = taskbar::lock_ops();
    if steps.tray_visible(tray) {
        return steps.invoke_chevron(tray, Instant::now() + PRESS_CAP);
    }
    let found = steps.hidden_state().context("Shell_TrayWnd is hidden, but not by the dock")?;
    let moved_from = steps.move_offscreen(tray)?;
    let suspension = taskbar::suspend_guard();
    debug_assert!(taskbar::guard_suspended(), "the guard must not re-hide the tray mid-press");
    let deadline = Instant::now() + PRESS_CAP;
    steps.show(tray);
    let _cleanup = OnDrop(|| {
        if steps.still_hidden(found) {
            steps.hide(tray);
            // Its hide is posted: the resume needn't hide (and log) it again.
            suspension.hides(tray);
        }
        if let Some(r) = moved_from {
            steps.put_back(tray, r);
        }
    });
    steps.invoke_chevron(tray, deadline)
}

/// UI Automation for the press, created once on the shell message thread and kept there.
#[derive(Clone)]
struct Uia {
    automation: IUIAutomation,
    /// Per-call timeouts (`IUIAutomation2`, Windows 8+).
    timeouts: Option<IUIAutomation2>,
    /// `ClassName == SystemTray.NormalButton`.
    chevron_class: IUIAutomationCondition,
    /// Matches anything: is the tray's tree populated at all?
    any: IUIAutomationCondition,
}

impl Uia {
    fn new() -> anyhow::Result<Self> {
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.context("creating UI Automation")?;
        let timeouts = automation.cast::<IUIAutomation2>().ok();
        let chevron_class = unsafe { automation.CreatePropertyCondition(UIA_ClassNamePropertyId, &VARIANT::from(CHEVRON_CLASS)) }?;
        let any = unsafe { automation.CreateTrueCondition() }?;
        Ok(Uia { automation, timeouts, chevron_class, any })
    }

    /// Caps the next UI Automation call at the press time left before `deadline`; `None` once
    /// there is none. Called before every cross-process call, so no single call can run past it.
    fn limit_until(&self, deadline: Instant) -> Option<()> {
        let left = deadline.saturating_duration_since(Instant::now());
        (!left.is_zero()).then(|| self.limit(left))
    }

    /// Caps the next UI Automation calls at `left`.
    fn limit(&self, left: Duration) {
        if let Some(t) = &self.timeouts {
            let ms = u32::try_from(left.as_millis()).unwrap_or(u32::MAX).max(UIA_MIN_TIMEOUT_MS);
            let _ = unsafe { t.SetConnectionTimeout(ms) };
            let _ = unsafe { t.SetTransactionTimeout(ms) };
        }
    }
}

thread_local! {
    /// [`Uia`], once created (shell message thread only).
    static UIA: RefCell<Option<Uia>> = const { RefCell::new(None) };
    /// Whether this thread has joined the MTA (it then stays in it for the app's life, so the
    /// kept [`Uia`] stays valid).
    static MTA: Cell<bool> = const { Cell::new(false) };
}

/// Joins the multithreaded apartment once, so UI Automation's cross-process calls don't pump
/// this thread's messages (the guard hook, the job queue) re-entrantly in the middle of a press.
fn ensure_mta() {
    if MTA.with(Cell::get) {
        return;
    }
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr.is_err() {
        // RPC_E_CHANGED_MODE: something made this an STA; UI Automation still works but pumps.
        tracing::warn!("tray: the shell message thread isn't in the MTA ({hr:?}); UI Automation may pump messages mid-press");
    }
    MTA.with(|m| m.set(true));
}

/// The bottom of the virtual screen: below every monitor.
fn virtual_screen_bottom() -> i32 {
    unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) + GetSystemMetrics(SM_CYVIRTUALSCREEN) }
}

/// The real steps. Calls on Explorer's windows are asynchronous; posted to its thread, they run
/// in the order sent (move, then show; hide, then move back).
struct Win32Steps;

impl ChevronSteps for Win32Steps {
    fn tray(&self) -> anyhow::Result<isize> {
        let tray = unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) }.context("no Shell_TrayWnd (Explorer not running?)")?;
        Ok(tray.0 as isize)
    }

    fn tray_visible(&self, tray: isize) -> bool {
        unsafe { IsWindowVisible(HWND(tray as _)) }.as_bool()
    }

    fn prepare(&self, tray: isize) -> anyhow::Result<()> {
        if unsafe { IsHungAppWindow(HWND(tray as _)) }.as_bool() {
            anyhow::bail!("Explorer's taskbar isn't responding");
        }
        ensure_mta();
        if UIA.with(|u| u.borrow().is_some()) {
            return Ok(());
        }
        let uia = Uia::new()?;
        UIA.with(|u| *u.borrow_mut() = Some(uia));
        Ok(())
    }

    fn hidden_state(&self) -> Option<HiddenState> {
        taskbar::hidden_state()
    }

    fn still_hidden(&self, found: HiddenState) -> bool {
        taskbar::still_hidden(found)
    }

    fn move_offscreen(&self, tray: isize) -> anyhow::Result<Option<Rect>> {
        let h = HWND(tray as _);
        let mut r = RECT::default();
        unsafe { GetWindowRect(h, &mut r) }.context("GetWindowRect(Shell_TrayWnd)")?;
        let rect = Rect::from(r);
        let below = virtual_screen_bottom();
        // The live check reads this line: where the tray was before the brief show.
        tracing::info!("tray: Shell_TrayWnd at {rect:?} before the show (virtual screen bottom {below})");
        if rect.top >= below {
            return Ok(None);
        }
        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        unsafe { SetWindowPos(h, None, rect.left, below, 0, 0, flags) }.context("moving Shell_TrayWnd off-screen")?;
        Ok(Some(rect))
    }

    fn show(&self, tray: isize) {
        let _ = unsafe { ShowWindowAsync(HWND(tray as _), SW_SHOWNA) };
    }

    fn hide(&self, tray: isize) {
        let _ = unsafe { ShowWindowAsync(HWND(tray as _), SW_HIDE) };
    }

    fn put_back(&self, tray: isize, to: Rect) {
        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        if let Err(e) = unsafe { SetWindowPos(HWND(tray as _), None, to.left, to.top, 0, 0, flags) } {
            tracing::warn!("tray: putting Shell_TrayWnd back at {to:?}: {e}");
        }
    }

    fn invoke_chevron(&self, tray: isize, deadline: Instant) -> anyhow::Result<()> {
        let uia = UIA.with(|u| u.borrow().clone()).context("UI Automation isn't ready")?;
        let started = Instant::now();
        loop {
            // One search, each call capped at the time left (`?` on the cap: out of time).
            let search = || -> Option<(Pick, IUIAutomationElementArray, Vec<Option<String>>, bool)> {
                uia.limit_until(deadline)?;
                let root = unsafe { uia.automation.ElementFromHandle(HWND(tray as _)) }.ok()?;
                uia.limit_until(deadline)?;
                let found = unsafe { root.FindAll(TreeScope_Descendants, &uia.chevron_class) }.ok()?;
                let n = unsafe { found.Length() }.ok()?;
                let names: Vec<Option<String>> = (0..n)
                    .map(|i| {
                        uia.limit_until(deadline)?;
                        unsafe { found.GetElement(i).and_then(|e| e.CurrentName()) }.ok().map(|b| b.to_string())
                    })
                    .collect();
                let pick = pick_chevron(&names);
                let populated = pick == Pick::NoButtons
                    && uia.limit_until(deadline).is_some()
                    && unsafe { root.FindFirst(TreeScope_Children, &uia.any) }.is_ok();
                Some((pick, found, names, populated))
            };
            let result = search();
            let last = result.as_ref().map(|r| r.0);
            let populated = result.as_ref().is_some_and(|r| r.3);
            let left = deadline.saturating_duration_since(Instant::now());
            match (attempt_plan(left, matches!(last, Some(Pick::Chevron(_)))), result) {
                (Attempt::Invoke, Some((Pick::Chevron(i), found, names, _))) => {
                    uia.limit_until(deadline).context("out of time before the invoke")?;
                    let element = unsafe { found.GetElement(i as i32) }?;
                    let invoke: IUIAutomationInvokePattern = unsafe { element.GetCurrentPatternAs(UIA_InvokePatternId) }?;
                    unsafe { invoke.Invoke() }.context("UI Automation: Invoke")?;
                    tracing::info!(
                        "tray: invoked {:?} ({} tray button(s)) {} ms after the show",
                        names[i].as_deref().unwrap_or("?"),
                        names.len(),
                        started.elapsed().as_millis()
                    );
                    return Ok(());
                }
                (Attempt::Retry, _) => std::thread::sleep(FIND_RETRY),
                _ if really_missing(last, populated) => return Err(NoChevron.into()),
                _ => anyhow::bail!(
                    "no chevron within {} ms (last search: {last:?}); not remembered as missing",
                    started.elapsed().as_millis()
                ),
            }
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
    /// The Explorer (pid) whose chevron a press last couldn't find, and when.
    no_chevron: Option<(u32, Instant)>,
    /// When the last press ended ([`CLICK_DEBOUNCE`]).
    last_press: Option<Instant>,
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
    let steps = Win32Steps;
    let pid = steps.tray().map(window_pid).unwrap_or(0);
    let visible = pid != 0 && find_panel(pid).is_some_and(|p| unsafe { IsWindowVisible(HWND(p as _)) }.as_bool());
    let plan = WATCH.with(|w| {
        let mut w = w.borrow_mut();
        let last_press = w.last_press;
        click_after(last_press, &mut w.hidden_at, visible, Instant::now())
    });
    let Some(plan) = plan else {
        tracing::debug!("tray: click right after a press; dropped");
        return;
    };
    match plan {
        ClickPlan::Leave => tracing::info!("tray: the press closed the panel; leaving it closed"),
        ClickPlan::Close => {
            WATCH.with(|w| w.borrow_mut().closing = true);
            let pressed = press_chevron(&steps);
            WATCH.with(|w| w.borrow_mut().last_press = Some(Instant::now()));
            if let Err(e) = pressed {
                WATCH.with(|w| w.borrow_mut().closing = false);
                tracing::warn!("tray: closing the hidden-icons panel: {e:#}");
            }
        }
        ClickPlan::Open => {
            if WATCH.with(|w| chevron_known_missing(w.borrow().no_chevron, pid, Instant::now())) {
                tracing::info!("tray: no chevron on this taskbar a moment ago; opening Taskbar settings without pressing");
                open_taskbar_settings(app);
                return;
            }
            if pid != 0 {
                watch_panel(pid, Target { tile, monitor: monitor_at(tile).unwrap_or(tile), edge, gap });
            }
            let pressed = press_chevron(&steps);
            WATCH.with(|w| w.borrow_mut().last_press = Some(Instant::now()));
            if let Err(e) = pressed {
                stop_watching();
                if e.downcast_ref::<NoChevron>().is_some() {
                    WATCH.with(|w| w.borrow_mut().no_chevron = Some((pid, Instant::now())));
                }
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

fn monitor_at(r: Rect) -> Option<Rect> {
    let center = POINT { x: r.left + r.width() / 2, y: r.top + r.height() / 2 };
    monitor_info(unsafe { MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::taskbar::{self, SUSPENSION_TEST_LOCK};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, PoisonError};
    use std::thread::JoinHandle;

    #[derive(Clone, Copy)]
    enum Invoke {
        Works,
        Fails,
        Panics,
        /// A restore (quit, the panic hook, `WM_ENDSESSION`) completes during the press.
        Restores,
        RestoresThenPanics,
        /// A quit on another thread starts during the press (it takes the op lock).
        QuitsMidPress,
    }

    /// Records each step (shared with a "quit" thread), and whether the guard was suspended when
    /// the chevron was invoked.
    struct Fake {
        visible: bool,
        invoke: Invoke,
        restored: AtomicBool,
        log: Arc<Mutex<Vec<String>>>,
        quit: Mutex<Option<JoinHandle<()>>>,
    }

    impl Fake {
        fn new(visible: bool, invoke: Invoke) -> Self {
            Fake { visible, invoke, restored: AtomicBool::new(false), log: Arc::default(), quit: Mutex::new(None) }
        }
        fn log(&self, s: &str) {
            self.log.lock().unwrap().push(s.to_string());
        }
        fn calls(&self) -> Vec<String> {
            if let Some(quit) = self.quit.lock().unwrap().take() {
                quit.join().unwrap();
            }
            self.log.lock().unwrap().clone()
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
        fn prepare(&self, _tray: isize) -> anyhow::Result<()> {
            self.log("prepare");
            Ok(())
        }
        fn hidden_state(&self) -> Option<HiddenState> {
            Some(HiddenState::for_test())
        }
        fn still_hidden(&self, _found: HiddenState) -> bool {
            !self.restored.load(Ordering::SeqCst)
        }
        fn move_offscreen(&self, _tray: isize) -> anyhow::Result<Option<Rect>> {
            self.log("offscreen");
            Ok(Some(MOVED_FROM))
        }
        fn show(&self, _tray: isize) {
            self.log("show");
        }
        fn hide(&self, _tray: isize) {
            self.log("hide");
        }
        fn put_back(&self, _tray: isize, to: Rect) {
            assert_eq!(to, MOVED_FROM, "the tray goes back where it was");
            self.log("put back");
        }
        fn invoke_chevron(&self, _tray: isize, deadline: Instant) -> anyhow::Result<()> {
            assert!(deadline <= Instant::now() + PRESS_CAP, "the search is capped at PRESS_CAP");
            self.log(if taskbar::guard_suspended() { "invoke (suspended)" } else { "invoke" });
            match self.invoke {
                Invoke::Works => Ok(()),
                Invoke::Fails => anyhow::bail!("UIA threw"),
                Invoke::Panics => panic!("UIA panicked"),
                Invoke::Restores => {
                    self.restored.store(true, Ordering::SeqCst);
                    Ok(())
                }
                Invoke::RestoresThenPanics => {
                    self.restored.store(true, Ordering::SeqCst);
                    panic!("UIA panicked; the panic hook restored the taskbar first");
                }
                Invoke::QuitsMidPress => {
                    let log = self.log.clone();
                    *self.quit.lock().unwrap() = Some(std::thread::spawn(move || {
                        let _ops = taskbar::lock_ops();
                        log.lock().unwrap().push("quit".into());
                    }));
                    std::thread::sleep(Duration::from_millis(50));
                    self.log("invoke done");
                    Ok(())
                }
            }
        }
    }

    #[test]
    fn tray_op_resumes_guard_on_error_and_panic() {
        let _one_at_a_time = SUSPENSION_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let shown_and_hidden = ["prepare", "offscreen", "show", "invoke (suspended)", "hide", "put back"];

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
    fn tray_cleanup_never_rehides_after_restore() {
        let _one_at_a_time = SUSPENSION_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        // The tray is put back where it was, but not hidden: the restore showed it for good.
        let put_back_only = ["prepare", "offscreen", "show", "invoke (suspended)", "put back"];

        let restores = Fake::new(false, Invoke::Restores);
        assert!(press_chevron(&restores).is_ok());
        assert_eq!(restores.calls(), put_back_only);
        assert!(!taskbar::guard_suspended());

        let panics = Fake::new(false, Invoke::RestoresThenPanics);
        assert!(catch_unwind(AssertUnwindSafe(|| press_chevron(&panics))).is_err());
        assert_eq!(panics.calls(), put_back_only, "not re-hidden while unwinding either");
        assert!(!taskbar::guard_suspended());
    }

    #[test]
    fn tray_press_and_quit_serialize() {
        let _one_at_a_time = SUSPENSION_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let fake = Fake::new(false, Invoke::QuitsMidPress);
        assert!(press_chevron(&fake).is_ok());
        // The quit started mid-press but ran only after the press had hidden and put back the tray.
        assert_eq!(fake.calls(), ["prepare", "offscreen", "show", "invoke (suspended)", "invoke done", "hide", "put back", "quit"]);
    }

    #[test]
    fn a_visible_tray_is_pressed_without_show_hide_or_suspension() {
        // Auto-hide mode (or a taskbar we never hid): the chevron is reachable as it is.
        let _one_at_a_time = SUSPENSION_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let fake = Fake::new(true, Invoke::Works);
        assert!(press_chevron(&fake).is_ok());
        assert_eq!(fake.calls(), ["prepare", "invoke"]);
    }

    #[test]
    fn the_press_is_capped_at_150_ms() {
        let ms = Duration::from_millis;
        assert_eq!(PRESS_CAP, ms(150));
        assert_eq!(attempt_plan(ms(100), true), Attempt::Invoke);
        assert_eq!(attempt_plan(ms(1), true), Attempt::Invoke);
        assert_eq!(attempt_plan(ms(0), true), Attempt::GiveUp, "found, but past the cap");
        assert_eq!(attempt_plan(ms(100), false), Attempt::Retry);
        assert_eq!(attempt_plan(ms(16), false), Attempt::Retry);
        assert_eq!(attempt_plan(ms(15), false), Attempt::GiveUp, "no time left for another search");
        assert_eq!(attempt_plan(ms(0), false), Attempt::GiveUp);
    }

    #[test]
    fn a_missing_chevron_skips_the_press_for_a_while_on_the_same_explorer() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let missing = Some((42, t0));
        assert!(chevron_known_missing(missing, 42, t0 + s(3)));
        assert!(!chevron_known_missing(missing, 42, t0 + s(11)), "remembered for 10 s only");
        assert!(!chevron_known_missing(missing, 43, t0 + s(3)), "Explorer restarted: try again");
        assert!(!chevron_known_missing(None, 42, t0));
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

    fn names(v: &[Option<&str>]) -> Vec<Option<String>> {
        v.iter().map(|n| n.map(str::to_string)).collect()
    }

    #[test]
    fn the_chevron_is_the_hidden_icons_button_else_the_first() {
        assert_eq!(pick_chevron(&names(&[Some("ENG"), Some("Show Hidden Icons"), Some("Wi-Fi")])), Pick::Chevron(1));
        assert_eq!(pick_chevron(&names(&[Some("show hidden icons")])), Pick::Chevron(0));
        // Localized Windows: the first in tree order (the spike's finding).
        assert_eq!(pick_chevron(&names(&[Some("Ausgeblendete Symbole einblenden"), Some("DEU")])), Pick::Chevron(0));
        assert_eq!(pick_chevron(&[]), Pick::NoButtons);
    }

    #[test]
    fn a_name_that_times_out_never_presses_another_button() {
        // The unreadable one might be the chevron: press nothing.
        assert_eq!(pick_chevron(&names(&[None, Some("ENG")])), Pick::Unsure);
        assert_eq!(pick_chevron(&names(&[Some("ENG"), None])), Pick::Unsure);
        assert_eq!(pick_chevron(&names(&[None])), Pick::Unsure);
        // A readable "Hidden Icons" still wins.
        assert_eq!(pick_chevron(&names(&[None, Some("Show Hidden Icons")])), Pick::Chevron(1));
        // Unsure isn't something to invoke: the search retries, then gives up.
        assert_eq!(attempt_plan(Duration::from_millis(100), matches!(Pick::Unsure, Pick::Chevron(_))), Attempt::Retry);
    }

    #[test]
    fn chevron_missing_is_remembered_only_after_a_real_not_found() {
        assert!(really_missing(Some(Pick::NoButtons), true), "searched a populated tree: no button");
        assert!(!really_missing(Some(Pick::NoButtons), false), "a cold tree, not populated yet");
        assert!(!really_missing(None, true), "the last search timed out or failed");
        assert!(!really_missing(Some(Pick::Unsure), true), "a name timed out");
    }

    #[test]
    fn a_dropped_click_does_not_swallow_the_next_one() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        // A press opened the panel (ended at t0). A second click's press closes it at t0 + 140
        // (Windows' outside-press dismissal), and the click itself is dropped by the debounce.
        let mut hidden_at = Some(t0 + ms(140));
        assert_eq!(click_after(Some(t0), &mut hidden_at, false, t0 + ms(150)), None);
        assert_eq!(hidden_at, None, "the hide is consumed by the dropped click");
        // The next real click (past the debounce, within 400 ms of that hide) opens the panel.
        assert_eq!(click_after(Some(t0), &mut hidden_at, false, t0 + ms(420)), Some(ClickPlan::Open));
        // Undebounced, the hide still means "this click's press closed it".
        let mut hidden_at = Some(t0 + ms(1000));
        assert_eq!(click_after(Some(t0), &mut hidden_at, false, t0 + ms(1100)), Some(ClickPlan::Leave));
        assert_eq!(click_after(Some(t0), &mut None, true, t0 + ms(1100)), Some(ClickPlan::Close));
    }

    #[test]
    fn a_click_right_after_a_press_is_dropped() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        assert!(debounced(Some(t0), t0 + ms(50)), "the last press's hide may still be in flight");
        assert!(debounced(Some(t0), t0 + ms(299)));
        assert!(!debounced(Some(t0), t0 + ms(300)));
        assert!(!debounced(None, t0));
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
