//! Screen Time (spec §5.5): active time per app per hour, kept in `screentime.sqlite`.
//!
//! One `screentime` thread owns the SQLite connection, the [`Tracker`] and the only timer, a 30 s
//! tick that checks for idleness (no input for 3 minutes, unless media is playing) and flushes the
//! finished segments to the store on every second tick (about a minute). Foreground changes,
//! session lock/unlock and suspend/resume arrive as shell messages from `shell::msgwindow`; there
//! are no hooks or polling of its own. Only the app's display name and seconds are stored, never a
//! window title.
//!
//! The service ignores `ServiceCtx::paused`: time in a fullscreen app is exactly what it measures.

pub mod store;
pub mod tracker;

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDate};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use self::store::{ScreenTimeToday, Store};
use self::tracker::{is_idle, Segment, Tracker, IDLE_THRESHOLD_MS};
use super::{media, Service, ServiceCtx};
use crate::apps::enumerate;
use crate::apps::icons;
use crate::apps::{ComGuard, TrackedWindow};
use crate::config::{self, LaunchTarget};
use crate::emit::ChangeEmitter;
use crate::shell::idle;
use crate::shell::msgwindow::{self, ShellMsg};

const EVENT: &str = "widget:screen-time";
const FILE: &str = "screentime.sqlite";
const TICK: Duration = Duration::from_secs(30);
const RETENTION_DAYS: u32 = 90;
/// Segments waiting for a database that keeps failing are dropped beyond this many.
const MAX_PENDING: usize = 4096;
/// Longest the quit path waits for the final flush.
const QUIT_WAIT: Duration = Duration::from_secs(2);

/// `WTS_SESSION_LOCK` / `WTS_SESSION_UNLOCK`.
const WTS_SESSION_LOCK: u32 = 0x7;
const WTS_SESSION_UNLOCK: u32 = 0x8;
/// `PBT_APMSUSPEND` / `PBT_APMRESUMEAUTOMATIC`.
const PBT_APMSUSPEND: u32 = 0x4;
const PBT_APMRESUMEAUTOMATIC: u32 = 0x12;

enum Msg {
    Shell(ShellMsg),
    /// Flush, then end the thread; the sender is told when the flush is done.
    Quit(Option<SyncSender<()>>),
}

/// The running thread's queue. Static so the quit path can reach it without managed state.
static QUEUE: Mutex<Option<Sender<Msg>>> = Mutex::new(None);

#[derive(Default)]
pub struct ScreenTimeService;

impl Service for ScreenTimeService {
    fn widget_id(&self) -> &'static str {
        "screen-time"
    }

    fn start(&self, ctx: ServiceCtx) -> anyhow::Result<()> {
        let mut queue = QUEUE.lock().unwrap_or_else(PoisonError::into_inner);
        if queue.is_some() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        // The forwarder ends at the first shell message after the worker is gone.
        let shell = msgwindow::subscribe();
        let forward = tx.clone();
        std::thread::Builder::new().name("screentime-shell".into()).spawn(move || {
            for msg in shell {
                if forward.send(Msg::Shell(msg)).is_err() {
                    break;
                }
            }
        })?;
        std::thread::Builder::new().name("screentime".into()).spawn(move || run(ctx, rx))?;
        *queue = Some(tx);
        Ok(())
    }

    fn stop(&self) {
        if let Some(tx) = QUEUE.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = tx.send(Msg::Quit(None));
        }
    }
}

/// Writes what the tracker holds to the database and ends the thread, waiting briefly for it.
/// Called once on the normal quit path; a no-op when the service isn't running.
pub fn flush_and_stop() {
    let Some(tx) = QUEUE.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
    let (ack, done) = mpsc::sync_channel(1);
    if tx.send(Msg::Quit(Some(ack))).is_ok() && done.recv_timeout(QUIT_WAIT).is_err() {
        tracing::warn!("screentime: final flush did not finish in {QUIT_WAIT:?}");
    }
}

/// The tracker plus why the user might be away; turns those facts into tracker calls.
struct Engine {
    tracker: Tracker,
    idle: bool,
    locked: bool,
    asleep: bool,
    /// When idleness was last evaluated: input is known to have been recent at that time, so
    /// back-dating "went idle" never reaches before it (media may have been the reason before).
    last_check: DateTime<Local>,
}

impl Engine {
    fn new(now: DateTime<Local>) -> Self {
        Engine { tracker: Tracker::default(), idle: false, locked: false, asleep: false, last_check: now }
    }

    fn away(&self) -> bool {
        self.idle || self.locked || self.asleep
    }

    fn foreground(&mut self, app: &str, now: DateTime<Local>) {
        self.tracker.on_foreground(app, now);
    }

    /// Applies `change`, then tells the tracker if that made the user go away or come back, at `at`.
    fn transition(&mut self, at: DateTime<Local>, change: impl FnOnce(&mut Self)) {
        let before = self.away();
        change(self);
        match (before, self.away()) {
            (false, true) => self.tracker.on_inactive(at),
            (true, false) => self.tracker.on_active(at),
            _ => {}
        }
    }

    fn set_locked(&mut self, locked: bool, now: DateTime<Local>) {
        self.transition(now, |e| e.locked = locked);
    }

    fn set_asleep(&mut self, asleep: bool, now: DateTime<Local>) {
        self.transition(now, |e| e.asleep = asleep);
    }

    /// Re-evaluates idleness. Going idle counts as of the moment the 3 minutes ran out; coming
    /// back counts from the input that ended it.
    fn check_idle(&mut self, now: DateTime<Local>, idle_ms: u64, media_playing: bool) {
        let idle = is_idle(idle_ms, media_playing);
        let at = if idle {
            let ran_out = now - ChronoDuration::milliseconds(idle_ms.saturating_sub(IDLE_THRESHOLD_MS).min(i64::MAX as u64) as i64);
            ran_out.max(self.last_check)
        } else if idle_ms <= IDLE_THRESHOLD_MS {
            now - ChronoDuration::milliseconds(idle_ms as i64)
        } else {
            now
        };
        self.last_check = now;
        self.transition(at, |e| e.idle = idle);
    }
}

fn run(ctx: ServiceCtx, rx: Receiver<Msg>) {
    let _com = ComGuard::new();
    let path = config::data_dir().join(FILE);
    let store = match Store::open(&path) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("screentime: cannot open {}: {e:#}", path.display());
            return;
        }
    };
    let mut worker = Worker {
        store,
        emitter: ChangeEmitter::new(ctx.app, EVENT, ctx.snapshots),
        engine: Engine::new(Local::now()),
        names: HashMap::new(),
        pending: Vec::new(),
        ticks: 0,
        purged_on: None,
    };
    worker.start_up();
    let mut next_tick = Instant::now() + TICK;
    loop {
        let wait = next_tick.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(Msg::Shell(m)) => worker.on_shell(m),
            Ok(Msg::Quit(ack)) => {
                worker.flush(Local::now());
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if Instant::now() >= next_tick {
            next_tick += TICK;
            worker.tick();
        }
    }
}

struct Worker {
    store: Store,
    emitter: ChangeEmitter<ScreenTimeToday>,
    engine: Engine,
    /// Display name per window app key.
    names: HashMap<String, String>,
    /// Finished segments not yet in the database (a write failed).
    pending: Vec<Segment>,
    ticks: u64,
    purged_on: Option<NaiveDate>,
}

impl Worker {
    fn start_up(&mut self) {
        let now = Local::now();
        self.purge_if_new_day(now);
        self.publish(now);
        let hwnd = unsafe { GetForegroundWindow() };
        self.on_foreground(hwnd.0 as isize);
    }

    fn on_shell(&mut self, msg: ShellMsg) {
        let now = Local::now();
        match msg {
            ShellMsg::Foreground(hwnd) => self.on_foreground(hwnd),
            ShellMsg::Session(WTS_SESSION_LOCK) => {
                self.engine.set_locked(true, now);
                self.flush(now);
            }
            ShellMsg::Session(WTS_SESSION_UNLOCK) => self.engine.set_locked(false, now),
            ShellMsg::Power(PBT_APMSUSPEND) => {
                self.engine.set_asleep(true, now);
                self.flush(now);
            }
            ShellMsg::Power(PBT_APMRESUMEAUTOMATIC) => self.engine.set_asleep(false, now),
            // Best effort: Windows may end the process before this runs (the normal quit path
            // flushes through `flush_and_stop`).
            ShellMsg::EndSession => self.flush(now),
            _ => {}
        }
    }

    fn on_foreground(&mut self, hwnd: isize) {
        let now = Local::now();
        // Input that ended idleness usually comes with a window change; don't wait for the tick.
        self.check_idle(now);
        if hwnd == 0 {
            return;
        }
        // Not taskbar-eligible (shell UI, tool windows) or one of ours: the previous app stays in front.
        let Some(window) = enumerate::probe(hwnd) else { return };
        let name = self.name_for(&window);
        self.engine.foreground(&name, now);
    }

    fn check_idle(&mut self, now: DateTime<Local>) {
        self.engine.check_idle(now, idle::idle_ms(), media::is_playing());
    }

    fn tick(&mut self) {
        let now = Local::now();
        self.check_idle(now);
        self.ticks += 1;
        if self.ticks % 2 == 0 {
            self.flush(now);
        }
    }

    /// Moves finished segments (and the running one up to `now`) into the database, then publishes.
    fn flush(&mut self, now: DateTime<Local>) {
        self.pending.extend(self.engine.tracker.take_segments(now));
        if !self.pending.is_empty() {
            match self.store.record(&self.pending) {
                Ok(()) => self.pending.clear(),
                Err(e) => {
                    tracing::warn!("screentime: write failed, {} segments kept: {e:#}", self.pending.len());
                    if self.pending.len() > MAX_PENDING {
                        let excess = self.pending.len() - MAX_PENDING;
                        self.pending.drain(..excess);
                    }
                }
            }
        }
        self.purge_if_new_day(now);
        self.publish(now);
    }

    fn publish(&self, now: DateTime<Local>) {
        match self.store.today(now) {
            Ok(today) => self.emitter.emit(today),
            Err(e) => tracing::warn!("screentime: reading today failed: {e:#}"),
        }
    }

    fn purge_if_new_day(&mut self, now: DateTime<Local>) {
        let day = now.date_naive();
        if self.purged_on == Some(day) {
            return;
        }
        match self.store.purge_older_than(RETENTION_DAYS, now) {
            Ok(n) => {
                self.purged_on = Some(day);
                if n > 0 {
                    tracing::info!("screentime: purged {n} rows older than {RETENTION_DAYS} days");
                }
            }
            Err(e) => tracing::warn!("screentime: purge failed: {e:#}"),
        }
    }

    /// The app's display name: the Start menu name for an AUMID, else the exe's file description,
    /// else the exe's file stem. Cached per app key.
    fn name_for(&mut self, w: &TrackedWindow) -> String {
        if let Some(n) = self.names.get(&w.app_key) {
            return n.clone();
        }
        let mut sources = Vec::new();
        if !w.app_key.contains('\\') && !w.app_key.starts_with("hwnd:") {
            sources.push(LaunchTarget::Aumid(w.app_key.clone()));
        }
        sources.extend(w.exe_path.clone().map(LaunchTarget::Path));
        let name = sources
            .iter()
            .find_map(icons::display_name)
            .or_else(|| w.exe_path.as_deref().and_then(exe_stem))
            .unwrap_or_else(|| "Unknown".to_owned());
        self.names.insert(w.app_key.clone(), name.clone());
        name
    }
}

fn exe_stem(path: &str) -> Option<String> {
    Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(h: u32, m: u32, s: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 16, h, m, s).unwrap()
    }

    fn secs(e: &mut Engine, at: DateTime<Local>, app: &str) -> i64 {
        e.tracker.take_segments(at).iter().filter(|s| s.app == app).map(|s| (s.end - s.start).num_seconds()).sum()
    }

    #[test]
    fn going_idle_counts_until_the_three_minutes_ran_out() {
        let mut e = Engine::new(t(10, 0, 0));
        e.foreground("A", t(10, 0, 0));
        e.check_idle(t(10, 0, 30), 1_000, false);
        // Last input at 10:00:30; the limit ran out at 10:03:30.
        e.check_idle(t(10, 5, 0), 270_000, false);
        assert!(e.idle);
        assert_eq!(secs(&mut e, t(10, 10, 0), "A"), 210);
    }

    #[test]
    fn coming_back_counts_from_the_input() {
        let mut e = Engine::new(t(10, 0, 0));
        e.foreground("A", t(10, 0, 0));
        e.check_idle(t(10, 5, 0), 300_000, false);
        e.check_idle(t(10, 8, 30), 30_000, false);
        assert!(!e.idle);
        // Active 10:00 to 10:03 (input at 10:00, limit ran out), then 10:08:00 to 10:10.
        assert_eq!(secs(&mut e, t(10, 10, 0), "A"), 180 + 120);
    }

    #[test]
    fn media_starting_while_idle_does_not_count_the_gap() {
        let mut e = Engine::new(t(10, 0, 0));
        e.foreground("A", t(10, 0, 0));
        e.check_idle(t(10, 5, 0), 300_000, false);
        e.check_idle(t(10, 8, 0), 480_000, true);
        assert_eq!(secs(&mut e, t(10, 10, 0), "A"), 180 + 120);
    }

    #[test]
    fn media_ending_after_a_long_quiet_spell_keeps_the_time_it_covered() {
        let mut e = Engine::new(t(10, 0, 0));
        e.foreground("A", t(10, 0, 0));
        e.check_idle(t(10, 10, 0), 600_000, true);
        e.check_idle(t(10, 10, 30), 630_000, false);
        // Idle only from the last evaluation that saw media playing (10:10:00).
        assert_eq!(secs(&mut e, t(10, 20, 0), "A"), 600);
    }

    #[test]
    fn lock_and_sleep_stop_the_clock_until_both_are_over() {
        let mut e = Engine::new(t(10, 0, 0));
        e.foreground("A", t(10, 0, 0));
        e.set_locked(true, t(10, 10, 0));
        e.set_asleep(true, t(10, 12, 0));
        e.set_locked(false, t(10, 20, 0));
        e.set_asleep(false, t(10, 25, 0));
        assert_eq!(secs(&mut e, t(10, 30, 0), "A"), 600 + 300);
    }

    #[test]
    fn input_while_locked_does_not_restart_the_clock() {
        let mut e = Engine::new(t(10, 0, 0));
        e.foreground("A", t(10, 0, 0));
        e.set_locked(true, t(10, 10, 0));
        e.check_idle(t(10, 11, 0), 0, false);
        assert_eq!(secs(&mut e, t(10, 20, 0), "A"), 600);
    }

    #[test]
    fn exe_stem_drops_the_directory_and_extension() {
        assert_eq!(exe_stem(r"C:\Apps\Code\Code.exe").as_deref(), Some("Code"));
        assert_eq!(exe_stem(""), None);
    }
}
