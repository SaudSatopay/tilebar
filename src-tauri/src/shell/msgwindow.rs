//! The shell message window: one hidden top-level window on a dedicated thread. It receives the
//! shell broadcasts, hosts the WinEvent hooks and fans everything out as [`ShellMsg`] to every
//! subscriber.
//!
//! It must be a hidden top-level window (`WS_POPUP`, never shown), not a message-only
//! (`HWND_MESSAGE`) one: message-only windows never receive `TaskbarCreated` (spec §14).

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock, PoisonError};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::RemoteDesktop::{WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION};
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, GetMessageW,
    PostMessageW, RegisterClassExW, RegisterWindowMessageW, EVENT_OBJECT_LOCATIONCHANGE,
    EVENT_SYSTEM_FOREGROUND, MSG, OBJID_WINDOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    WM_APP, WM_DISPLAYCHANGE, WM_ENDSESSION, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_POPUP,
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
    /// A shell-hook message (`HSHELL_*` code, `lParam`). Only after someone calls
    /// `RegisterShellHookWindow(msg_hwnd())` (Task 8).
    ShellHook(u32, isize),
    /// `WM_POWERBROADCAST` event (`PBT_*`).
    Power(u32),
    /// `WM_WTSSESSION_CHANGE` event (`WTS_*`).
    Session(u32),
    /// `WM_ENDSESSION` with the session really ending (logoff / shutdown).
    EndSession,
    /// `EVENT_SYSTEM_FOREGROUND`. Our own windows are skipped (`WINEVENT_SKIPOWNPROCESS`).
    Foreground(isize),
    /// `EVENT_OBJECT_LOCATIONCHANGE` of the current foreground window itself.
    LocationChange(isize),
}

/// Private: run one coalesced AppBar reposition (see `appbar::request_reposition`).
pub(super) const WM_REPOSITION: u32 = WM_APP + 2;
/// Private: run a boxed closure (`lParam`) on this thread (see [`run_on_msg_thread`]).
const WM_RUN: u32 = WM_APP + 3;

/// What `run_on_msg_thread` boxes again so a thin pointer fits in `lParam`.
type Job = Box<dyn FnOnce() + Send>;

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

/// Runs `f` on the message thread (which owns the WinEvent hooks). Returns at once; `f` runs
/// after the messages already queued. If the thread isn't running, `f` is dropped unrun.
pub fn run_on_msg_thread(f: Box<dyn FnOnce() + Send>) {
    let raw = Box::into_raw(Box::new(f));
    if !post(WM_RUN, raw as isize) {
        // SAFETY: the message was not queued, so ownership never left this function.
        drop(unsafe { Box::from_raw(raw) });
        tracing::warn!("run_on_msg_thread: message window not running, job dropped");
    }
}

/// Posts `msg` to the message window. False if it isn't running or the post failed.
pub(super) fn post(msg: u32, lparam: isize) -> bool {
    let hwnd = msg_hwnd();
    hwnd != 0 && unsafe { PostMessageW(Some(HWND(hwnd as _)), msg, WPARAM(0), LPARAM(lparam)) }.is_ok()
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

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_RUN => {
            // SAFETY: `run_on_msg_thread` posted a pointer from `Box::into_raw`; this is its only owner.
            let job = unsafe { Box::from_raw(lp.0 as *mut Job) };
            guarded("run_on_msg_thread job", job);
            return LRESULT(0);
        }
        WM_REPOSITION => {
            guarded("AppBar reposition", super::appbar::on_reposition_message);
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE => broadcast(ShellMsg::DisplayChanged),
        WM_POWERBROADCAST => broadcast(ShellMsg::Power(wp.0 as u32)),
        WM_WTSSESSION_CHANGE => broadcast(ShellMsg::Session(wp.0 as u32)),
        // wParam FALSE means another app cancelled the shutdown: the session goes on.
        WM_ENDSESSION if wp.0 != 0 => broadcast(ShellMsg::EndSession),
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Acquire) => broadcast(ShellMsg::TaskbarCreated),
        m if m != 0 && m == SHELLHOOK.load(Ordering::Acquire) => broadcast(ShellMsg::ShellHook(wp.0 as u32, lp.0)),
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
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
