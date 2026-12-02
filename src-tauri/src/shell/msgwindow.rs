//! The shell message window: one hidden top-level window on a dedicated thread. It receives the
//! shell broadcasts, hosts the WinEvent hooks and fans everything out as [`ShellMsg`] to every
//! subscriber.
//!
//! It must be a hidden top-level window (`WS_POPUP`, never shown), not a message-only
//! (`HWND_MESSAGE`) one: message-only windows never receive `TaskbarCreated` (spec §14).

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock, PoisonError};

use windows::core::{w, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Power::{RegisterPowerSettingNotification, POWERBROADCAST_SETTING};
use windows::Win32::System::RemoteDesktop::{WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION};
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, GetMessageW,
    PostMessageW, RegisterClassExW, RegisterShellHookWindow, RegisterWindowMessageW, EVENT_OBJECT_LOCATIONCHANGE,
    EVENT_SYSTEM_FOREGROUND, MSG, OBJID_WINDOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    WM_APP, WM_DISPLAYCHANGE, WM_ENDSESSION, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_POPUP, DEVICE_NOTIFY_WINDOW_HANDLE, PBT_POWERSETTINGCHANGE,
};

use crate::config::APP_NAME;

#[derive(Clone, Debug)]
pub enum ShellMsg {
    /// `ABN_POSCHANGED` on the dock's AppBar callback. Arrives in bursts of 10–25.
    AppBarPosChanged,
    /// Explorer (re)created its taskbar (`TaskbarCreated`).
    TaskbarCreated,
    /// `WM_DISPLAYCHANGE`.
    DisplayChanged,
    /// The dock's size (S / M / L) changed: its icons are drawn at a new pixel size. Synthetic
    /// (never from Windows): only the apps re-extract their icons. The dock re-places itself and
    /// the glass follows the window, so unlike [`ShellMsg::DisplayChanged`] nothing rebuilds or
    /// re-enumerates (final review m-2).
    IconSizeChanged,
    /// A shell-hook message (`HSHELL_*` code, `lParam`; for window events the HWND). The
    /// window registers itself with `RegisterShellHookWindow` at startup.
    ShellHook(u32, isize),
    /// `WM_POWERBROADCAST` event (`PBT_*`).
    Power(u32),
    /// The console display turned off ([`DISPLAY_OFF`]), on (1) or dimmed (2)
    /// (`GUID_CONSOLE_DISPLAY_STATE`).
    DisplayState(u32),
    /// `WM_WTSSESSION_CHANGE` event (`WTS_*`).
    Session(u32),
    /// `WM_ENDSESSION` with the session really ending (logoff / shutdown).
    EndSession,
    /// `EVENT_SYSTEM_FOREGROUND`. Our own windows are skipped (`WINEVENT_SKIPOWNPROCESS`).
    Foreground(isize),
    /// `EVENT_OBJECT_LOCATIONCHANGE` of the current foreground window itself.
    LocationChange(isize),
}

/// [`ShellMsg::DisplayState`] when the display is off.
pub const DISPLAY_OFF: u32 = 0;
/// `GUID_CONSOLE_DISPLAY_STATE` (Win32_System_SystemServices, not enabled here).
const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);

/// Private: run one coalesced AppBar reposition (see `appbar::request_reposition`).
pub(super) const WM_REPOSITION: u32 = WM_APP + 2;
/// Private wake-up: drain [`JOBS`] (see [`run_on_msg_thread`]). It carries no payload.
const WM_RUN: u32 = WM_APP + 3;

type Job = Box<dyn FnOnce() + Send>;

/// Jobs for [`run_on_msg_thread`]. They never leave the process: `WM_RUN` is only a wake-up, so
/// a stray `WM_APP + 3` from another process (this is a findable top-level window that also
/// gets every `HWND_BROADCAST`) just drains an empty queue.
struct JobQueue(Mutex<VecDeque<Job>>);

impl JobQueue {
    const fn new() -> Self {
        JobQueue(Mutex::new(VecDeque::new()))
    }

    fn push(&self, job: Job) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push_back(job);
    }

    /// Runs every queued job in FIFO order, including ones queued meanwhile, each under
    /// [`guarded`]. The lock is released while a job runs, so a job may queue more jobs.
    fn drain(&self) {
        loop {
            let next = self.0.lock().unwrap_or_else(PoisonError::into_inner).pop_front();
            match next {
                Some(job) => guarded("run_on_msg_thread job", job),
                None => break,
            }
        }
    }
}

static JOBS: JobQueue = JobQueue::new();
static END_SESSION_HANDLER: OnceLock<fn()> = OnceLock::new();
static SUBSCRIBERS: Mutex<Vec<Sender<ShellMsg>>> = Mutex::new(Vec::new());
static MSG_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static SHELLHOOK: AtomicU32 = AtomicU32::new(0);

/// Starts the message thread and waits until its window exists. Later calls return the same
/// result without starting another thread.
pub fn start() -> anyhow::Result<isize> {
    static STARTED: OnceLock<Result<isize, String>> = OnceLock::new();
    STARTED
        .get_or_init(|| {
            let (ready_tx, ready_rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("shell-msg".into())
                .spawn(move || thread_main(ready_tx))
                .map_err(|e| format!("spawn shell-msg thread: {e}"))?;
            ready_rx.recv().map_err(|e| format!("shell-msg thread died: {e}"))?
        })
        .clone()
        .map_err(anyhow::Error::msg)
}

/// A new receiver for every [`ShellMsg`] from now on. Drain it: the channel is unbounded.
/// Dropping the receiver unsubscribes on the next broadcast.
pub fn subscribe() -> Receiver<ShellMsg> {
    let (tx, rx) = mpsc::channel();
    SUBSCRIBERS.lock().unwrap_or_else(PoisonError::into_inner).push(tx);
    rx
}

/// Sends `msg` to every live subscriber.
pub fn broadcast(msg: ShellMsg) {
    let mut subs = SUBSCRIBERS.lock().unwrap_or_else(PoisonError::into_inner);
    subs.retain(|tx| tx.send(msg.clone()).is_ok());
}

/// The message window's HWND, or 0 before [`start`].
pub fn msg_hwnd() -> isize {
    MSG_HWND.load(Ordering::Acquire)
}

/// Runs `f` on the message thread (which owns the WinEvent hooks). Returns at once; jobs run
/// in the order they were queued. If the thread isn't running, `f` is dropped unrun.
pub fn run_on_msg_thread(f: Box<dyn FnOnce() + Send>) {
    if msg_hwnd() == 0 {
        tracing::warn!("run_on_msg_thread: message window not running, job dropped");
        return;
    }
    JOBS.push(f);
    if !post(WM_RUN) {
        tracing::warn!("run_on_msg_thread: PostMessageW failed; the job runs at the next wake-up");
    }
}

/// Registers the function run inline on the message thread when the session ends
/// (`WM_ENDSESSION` with wParam TRUE), before `ShellMsg::EndSession` is broadcast. Windows may
/// end the process as soon as that message returns, so this is the one place where shutdown
/// work is sure to finish (subscribers and [`run_on_msg_thread`] jobs may never run). Keep it
/// short and never wait on a thread that could be waiting on this one. A panic is caught and
/// logged. Only the first registration counts.
pub fn set_end_session_handler(f: fn()) {
    if END_SESSION_HANDLER.set(f).is_err() {
        tracing::warn!("set_end_session_handler: a handler is already registered; ignored");
    }
}

/// Posts a payload-free `msg` to the message window. False if it isn't running or the post failed.
pub(super) fn post(msg: u32) -> bool {
    let hwnd = msg_hwnd();
    hwnd != 0 && unsafe { PostMessageW(Some(HWND(hwnd as _)), msg, WPARAM(0), LPARAM(0)) }.is_ok()
}

fn thread_main(ready: Sender<Result<isize, String>>) {
    let hwnd = match create_window() {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    MSG_HWND.store(hwnd.0 as isize, Ordering::Release);

    unsafe {
        if let Err(e) = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) {
            tracing::warn!("WTSRegisterSessionNotification failed: {e}");
        }
        // Display off / on / dimmed, as `ShellMsg::DisplayState` (the glass pauses its capture).
        if let Err(e) =
            RegisterPowerSettingNotification(HANDLE(hwnd.0), &GUID_CONSOLE_DISPLAY_STATE, DEVICE_NOTIFY_WINDOW_HANDLE)
        {
            tracing::warn!("RegisterPowerSettingNotification(display state) failed: {e}");
        }
        // Window created / destroyed / activated / redraw / flash, as `ShellMsg::ShellHook`.
        if !RegisterShellHookWindow(hwnd).as_bool() {
            tracing::warn!("RegisterShellHookWindow failed: {}", windows::core::Error::from_thread());
        }
        // Out-of-context hooks are delivered through this thread's message loop.
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        for event in [EVENT_SYSTEM_FOREGROUND, EVENT_OBJECT_LOCATIONCHANGE] {
            if SetWinEventHook(event, event, None, Some(win_event), 0, 0, flags).is_invalid() {
                tracing::warn!("SetWinEventHook(0x{event:X}) failed");
            }
        }
    }
    tracing::info!("shell message window 0x{:X} ready", hwnd.0 as isize);
    let _ = ready.send(Ok(hwnd.0 as isize));

    let mut msg = MSG::default();
    // GetMessageW returns -1 on error and 0 on WM_QUIT.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe { DispatchMessageW(&msg) };
    }
}

fn create_window() -> Result<HWND, String> {
    unsafe {
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Release);
        SHELLHOOK.store(RegisterWindowMessageW(w!("SHELLHOOK")), Ordering::Release);
        let class = HSTRING::from(format!("{APP_NAME}.ShellMsgWindow"));
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err(format!("RegisterClassExW: {}", windows::core::Error::from_thread()));
        }
        // Hidden top-level popup, never shown. No parent: HWND_MESSAGE would miss TaskbarCreated.
        CreateWindowExW(WS_EX_TOOLWINDOW, &class, &class, WS_POPUP, 0, 0, 0, 0, None, None, None, None)
            .map_err(|e| format!("CreateWindowExW: {e}"))
    }
}

/// Runs `f`, logging instead of unwinding: a panic must not cross the `extern "system"` boundary.
fn guarded(what: &str, f: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        tracing::error!("{what} panicked on the shell message thread");
    }
}

/// The `WM_ENDSESSION` arm: when the session is really ending, run the registered handler inline
/// (under [`guarded`]), then `notify` subscribers. wParam FALSE means another app cancelled the
/// shutdown and the session goes on, so nothing runs.
fn end_session(ending: bool, handler: Option<fn()>, notify: impl FnOnce()) {
    if !ending {
        return;
    }
    if let Some(handler) = handler {
        guarded("end-session handler", handler);
    }
    notify();
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_RUN => {
            JOBS.drain();
            return LRESULT(0);
        }
        WM_REPOSITION => {
            guarded("AppBar reposition", super::appbar::on_reposition_message);
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE => broadcast(ShellMsg::DisplayChanged),
        WM_POWERBROADCAST if wp.0 as u32 == PBT_POWERSETTINGCHANGE => {
            if let Some(state) = display_state(lp) {
                broadcast(ShellMsg::DisplayState(state));
            }
        }
        WM_POWERBROADCAST => broadcast(ShellMsg::Power(wp.0 as u32)),
        WM_WTSSESSION_CHANGE => broadcast(ShellMsg::Session(wp.0 as u32)),
        WM_ENDSESSION => end_session(wp.0 != 0, END_SESSION_HANDLER.get().copied(), || {
            broadcast(ShellMsg::EndSession)
        }),
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Acquire) => broadcast(ShellMsg::TaskbarCreated),
        m if m != 0 && m == SHELLHOOK.load(Ordering::Acquire) => broadcast(ShellMsg::ShellHook(wp.0 as u32, lp.0)),
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// The display state a `PBT_POWERSETTINGCHANGE` carries, if it is `GUID_CONSOLE_DISPLAY_STATE`.
fn display_state(lp: LPARAM) -> Option<u32> {
    // SAFETY: for PBT_POWERSETTINGCHANGE, lParam points to a POWERBROADCAST_SETTING the system
    // owns for the duration of the message; its Data holds DataLength bytes (a DWORD here).
    let setting = unsafe { (lp.0 as *const POWERBROADCAST_SETTING).as_ref() }?;
    if setting.PowerSetting != GUID_CONSOLE_DISPLAY_STATE || setting.DataLength < 4 {
        return None;
    }
    let data = std::ptr::addr_of!(setting.Data) as *const u32;
    // SAFETY: DataLength >= 4, checked above; the data may be unaligned.
    Some(unsafe { data.read_unaligned() })
}

unsafe extern "system" fn win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    match event {
        EVENT_OBJECT_LOCATIONCHANGE => {
            // Fires constantly (caret, cursor, every moving window): cheapest checks first.
            if id_object != OBJID_WINDOW.0 || hwnd != unsafe { GetForegroundWindow() } {
                return;
            }
            broadcast(ShellMsg::LocationChange(hwnd.0 as isize));
        }
        EVENT_SYSTEM_FOREGROUND => broadcast(ShellMsg::Foreground(hwnd.0 as isize)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Arc;

    #[test]
    fn drain_runs_queued_jobs_once_in_order_and_a_stray_wakeup_is_a_no_op() {
        let q = JobQueue::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        for i in 0..3 {
            let log = log.clone();
            q.push(Box::new(move || log.lock().unwrap().push(i)));
        }
        q.drain();
        // A WM_RUN from another process carries nothing of ours: it only drains an empty queue.
        q.drain();
        assert_eq!(*log.lock().unwrap(), vec![0, 1, 2]);
    }

    #[test]
    fn a_job_can_queue_another_and_a_panicking_job_does_not_stop_the_rest() {
        let q = Arc::new(JobQueue::new());
        let log = Arc::new(Mutex::new(Vec::new()));
        let (q2, l2) = (q.clone(), log.clone());
        q.push(Box::new(move || {
            let l3 = l2.clone();
            q2.push(Box::new(move || l3.lock().unwrap().push("nested")));
            l2.lock().unwrap().push("outer");
        }));
        q.push(Box::new(|| panic!("job panics")));
        let l4 = log.clone();
        q.push(Box::new(move || l4.lock().unwrap().push("after panic")));
        q.drain();
        assert_eq!(*log.lock().unwrap(), vec!["outer", "after panic", "nested"]);
    }

    thread_local! {
        static ORDER: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }
    fn record(what: &'static str) {
        ORDER.with(|o| o.borrow_mut().push(what));
    }
    fn recording_handler() {
        record("handler");
    }
    fn panicking_handler() {
        panic!("handler panics");
    }

    #[test]
    fn end_session_runs_the_handler_inline_before_notifying() {
        end_session(true, Some(recording_handler), || record("broadcast"));
        assert_eq!(ORDER.with(|o| o.take()), vec!["handler", "broadcast"]);
    }

    #[test]
    fn cancelled_end_session_runs_nothing() {
        end_session(false, Some(recording_handler), || record("broadcast"));
        assert!(ORDER.with(|o| o.take()).is_empty());
    }

    #[test]
    fn end_session_notifies_without_a_handler_or_after_a_panicking_one() {
        end_session(true, None, || record("broadcast"));
        end_session(true, Some(panicking_handler), || record("broadcast"));
        assert_eq!(ORDER.with(|o| o.take()), vec!["broadcast", "broadcast"]);
    }
}
