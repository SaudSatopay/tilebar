//! Claude plan usage: session / weekly limits from Anthropic's OAuth usage endpoint and the
//! week's most-used model from Claude Code's local transcripts. Everything under `~/.claude` is
//! read-only: no writes, no token refresh, no token or response body in the log.

pub mod credentials;
pub mod oauth;
pub mod tokens;
pub mod usage;
pub mod writeback;

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::State;
use ts_rs::TS;

use super::{Service, ServiceCtx};
use crate::emit::ChangeEmitter;
use crate::shell::idle::idle_ms;
use credentials::{CredStatus, read_credentials, read_credentials_file};
use tokens::{TokenScanner, display_model};
use usage::{FetchResult, HttpFetcher, Limit, UsageFetcher, parse_usage, top_level_keys};

const EVENT: &str = "widget:claude-usage";
/// Time between polls while the user is active.
const POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// How often the poll loop wakes to check whether a poll is due.
const TICK: Duration = Duration::from_secs(30);
/// No input for longer than this counts as away: no polling.
const IDLE_LIMIT_MS: u64 = 180_000;
/// Opening the popover polls only if the last successful poll is older than this...
const OPEN_REFRESH_AGE: Duration = Duration::from_secs(60);
/// ...the Refresh button only if it is older than this...
const BUTTON_REFRESH_AGE: Duration = Duration::from_secs(10);
/// ...and neither within this long of the last request, successful or not.
const MIN_REQUEST_GAP: Duration = Duration::from_secs(10);
const WEEK_MS: i64 = 7 * 24 * 3_600_000;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ClaudeStatus {
    Ok,
    SignedOut,
    Expired,
    Error,
}

/// The week's most-used model: display name (e.g. "Opus 5.5") and its tokens.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ModelTokens {
    pub model: String,
    #[ts(type = "number")]
    pub tokens: u64,
}

/// Payload of `widget:claude-usage`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[ts(export)]
pub struct ClaudeUsage {
    pub status: ClaudeStatus,
    pub session: Option<Limit>,
    pub weekly: Option<Limit>,
    pub top_model: Option<ModelTokens>,
    /// unix ms of the last successful poll.
    #[ts(type = "number | null")]
    pub updated_at: Option<i64>,
}

impl ClaudeUsage {
    fn empty(status: ClaudeStatus) -> Self {
        ClaudeUsage { status, session: None, weekly: None, top_model: None, updated_at: None }
    }
}

/// One poll: credentials → request → parse. Pure apart from the injected fetcher.
///
/// - no credentials → `SignedOut`, everything cleared;
/// - expired token, or HTTP 401 → `Expired`, last values kept;
/// - network error, other status, or an unparseable body → `Error`, last values kept;
/// - success → `Ok` with fresh limits (`top_model` is the scanner's, carried over from `prev`).
pub fn poll_once(
    creds_json: Option<&str>,
    now_ms: i64,
    fetcher: &dyn UsageFetcher,
    prev: &ClaudeUsage,
) -> ClaudeUsage {
    let keep = |status| ClaudeUsage { status, ..prev.clone() };
    let token = match read_credentials(creds_json, now_ms) {
        CredStatus::Ok(t) => t,
        CredStatus::SignedOut => return ClaudeUsage::empty(ClaudeStatus::SignedOut),
        CredStatus::Expired => return keep(ClaudeStatus::Expired),
    };
    match fetcher.fetch(&token) {
        FetchResult::Unauthorized => keep(ClaudeStatus::Expired),
        FetchResult::Failed(reason) => {
            tracing::warn!("claude usage request failed: {reason}");
            keep(ClaudeStatus::Error)
        }
        FetchResult::Body(body) => match parse_usage(&body) {
            Ok(l) => ClaudeUsage {
                status: ClaudeStatus::Ok,
                session: Some(l.session),
                weekly: Some(l.weekly),
                top_model: prev.top_model.clone(),
                updated_at: Some(now_ms),
            },
            Err(e) => {
                // Shape only: never the values.
                tracing::warn!("claude usage response not understood ({e:#}); top-level keys: {:?}", top_level_keys(&body));
                keep(ClaudeStatus::Error)
            }
        },
    }
}

/// Start of the weekly window, from the weekly limit's reset time.
fn window_start(weekly: &Limit) -> i64 {
    weekly.resets_at - WEEK_MS
}

/// Why a poll is asked for outside the 5-minute schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshReason {
    /// The Claude popover opened (spec §5.5).
    PopoverOpen,
    /// The popover's Refresh button.
    Button,
}

/// Whether an asked-for poll runs (one debounce for both reasons): only when the last
/// successful poll is older than the reason's minimum age (60 s on open, 10 s for the button)
/// and the last request, failed or not, at least [`MIN_REQUEST_GAP`] ago. `None`: never.
fn refresh_due(reason: RefreshReason, since_success: Option<Duration>, since_request: Option<Duration>) -> bool {
    let min_age = match reason {
        RefreshReason::PopoverOpen => OPEN_REFRESH_AGE,
        RefreshReason::Button => BUTTON_REFRESH_AGE,
    };
    since_success.is_none_or(|d| d >= min_age) && since_request.is_none_or(|d| d >= MIN_REQUEST_GAP)
}

enum Msg {
    Refresh(RefreshReason),
    Stop,
}

/// Owns the poll thread (HTTP, every 5 min while the user is active) and the scan thread
/// (transcripts, incremental), so neither the UI nor the shell message thread ever waits on
/// network or disk.
#[derive(Default)]
pub struct ClaudeService {
    tx: Mutex<Option<Sender<Msg>>>,
}

impl ClaudeService {
    /// Asks the poll thread for a poll now, regardless of idle or paused, unless [`refresh_due`]
    /// says the last one is recent enough. A no-op while the service isn't running.
    pub fn refresh(&self, reason: RefreshReason) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = tx.send(Msg::Refresh(reason));
        }
    }
}

impl Service for ClaudeService {
    fn widget_id(&self) -> &'static str {
        "claude-usage"
    }

    fn start(&self, ctx: ServiceCtx) -> anyhow::Result<()> {
        let (tx, rx) = mpsc::channel();
        let (scan_tx, scan_rx) = mpsc::channel::<i64>();
        let shared = Arc::new(Shared {
            state: Mutex::new(ClaudeUsage::empty(ClaudeStatus::SignedOut)),
            emitter: ChangeEmitter::new(ctx.app.clone(), EVENT, ctx.snapshots.clone()),
        });
        let s = shared.clone();
        std::thread::Builder::new().name("claude-scan".into()).spawn(move || scan_loop(s, scan_rx))?;
        std::thread::Builder::new()
            .name("claude-usage".into())
            .spawn(move || poll_loop(shared, ctx, rx, scan_tx, &HttpFetcher))?;
        *self.tx.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
        Ok(())
    }

    fn stop(&self) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = tx.send(Msg::Stop);
        }
    }
}

struct Shared {
    state: Mutex<ClaudeUsage>,
    emitter: ChangeEmitter<ClaudeUsage>,
}

impl Shared {
    /// Applies `f` to the state and publishes the result (the emitter drops unchanged values).
    fn update(&self, f: impl FnOnce(&mut ClaudeUsage)) {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut g);
        self.emitter.emit(g.clone());
    }
}

fn poll_loop(
    shared: Arc<Shared>,
    ctx: ServiceCtx,
    rx: Receiver<Msg>,
    scan_tx: Sender<i64>,
    fetcher: &dyn UsageFetcher,
) {
    let mut last_poll: Option<Instant> = None;
    // The last poll that came back `Ok`, for the refresh debounce.
    let mut last_ok: Option<Instant> = None;
    let mut forced = false;
    loop {
        let due = last_poll.is_none_or(|t| t.elapsed() >= POLL_INTERVAL);
        let active = !ctx.paused.load(Ordering::Relaxed) && idle_ms() <= IDLE_LIMIT_MS;
        if forced || (due && active) {
            let started = Instant::now();
            last_poll = Some(started);
            let prev = shared.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
            let now_ms = chrono::Utc::now().timestamp_millis();
            let next = poll_once(read_credentials_file().as_deref(), now_ms, fetcher, &prev);
            if next.status == ClaudeStatus::Ok {
                last_ok = Some(started);
            }
            shared.update(|s| {
                // The scan thread may have published a newer top model while the request ran.
                let top = s.top_model.take();
                *s = next.clone();
                s.top_model = if s.status == ClaudeStatus::SignedOut { None } else { top };
            });
            if let Some(w) = &next.weekly {
                let _ = scan_tx.send(window_start(w));
            }
        }
        forced = false;
        match rx.recv_timeout(TICK) {
            Ok(Msg::Refresh(reason)) => {
                forced = refresh_due(reason, last_ok.map(|t| t.elapsed()), last_poll.map(|t| t.elapsed()));
                if !forced {
                    tracing::debug!("claude usage: {reason:?} refresh skipped, polled recently");
                }
            }
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn scan_loop(shared: Arc<Shared>, rx: Receiver<i64>) {
    let mut scanner = TokenScanner::new();
    let Some(root) = credentials::claude_dir().map(|d| d.join("projects")) else { return };
    // Ends when the poll thread (the only sender) is gone.
    while let Ok(mut start) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            start = newer;
        }
        scanner.scan(&root, start);
        let top = scanner
            .top_model(start)
            .map(|(id, tokens)| ModelTokens { model: display_model(&id), tokens });
        shared.update(|s| {
            if s.status != ClaudeStatus::SignedOut {
                s.top_model = top;
            }
        });
    }
}

/// Polls now, even when the user is idle or the dock is hidden (the popover's Refresh button),
/// unless the last successful poll is under 10 s old ([`refresh_due`]).
#[tauri::command]
pub fn refresh_claude(service: State<Arc<ClaudeService>>) {
    service.refresh(RefreshReason::Button);
}

#[cfg(test)]
mod tests {
    use super::*;
    use usage::Limits;

    struct Fake(FetchResult);
    impl UsageFetcher for Fake {
        fn fetch(&self, _token: &str) -> FetchResult {
            match &self.0 {
                FetchResult::Body(b) => FetchResult::Body(b.clone()),
                FetchResult::Unauthorized => FetchResult::Unauthorized,
                FetchResult::Failed(r) => FetchResult::Failed(r.clone()),
            }
        }
    }

    /// Panics if called: proves no request is made.
    struct NoCall;
    impl UsageFetcher for NoCall {
        fn fetch(&self, _token: &str) -> FetchResult {
            panic!("fetch must not be called")
        }
    }

    const CREDS: &str = r#"{"claudeAiOauth":{"accessToken":"tok","expiresAt":9999999999999}}"#;
    const BODY: &str = r#"{"five_hour":{"utilization":34.0,"resets_at":"2026-10-11T23:20:00Z"},
                           "seven_day":{"utilization":28.0,"resets_at":"2026-10-13T09:00:00Z"}}"#;

    fn good() -> ClaudeUsage {
        ClaudeUsage {
            status: ClaudeStatus::Ok,
            session: Some(Limit { percent: 10.0, resets_at: 1 }),
            weekly: Some(Limit { percent: 20.0, resets_at: 2 }),
            top_model: Some(ModelTokens { model: "Opus 5.5".into(), tokens: 99 }),
            updated_at: Some(5),
        }
    }

    #[test]
    fn success_replaces_limits_and_keeps_the_scanned_model() {
        let r = poll_once(Some(CREDS), 1000, &Fake(FetchResult::Body(BODY.into())), &good());
        let l: Limits = parse_usage(BODY).unwrap();
        assert_eq!(r.status, ClaudeStatus::Ok);
        assert_eq!((r.session, r.weekly), (Some(l.session), Some(l.weekly)));
        assert_eq!(r.updated_at, Some(1000));
        assert_eq!(r.top_model, good().top_model);
    }

    #[test]
    fn no_credentials_is_signed_out_with_nothing_kept_and_no_request() {
        let r = poll_once(None, 0, &NoCall, &good());
        assert_eq!(r, ClaudeUsage::empty(ClaudeStatus::SignedOut));
    }

    #[test]
    fn expired_token_is_expired_without_a_request_keeping_values() {
        let creds = r#"{"claudeAiOauth":{"accessToken":"t","expiresAt":1000}}"#;
        let r = poll_once(Some(creds), 2000, &NoCall, &good());
        assert_eq!(r, ClaudeUsage { status: ClaudeStatus::Expired, ..good() });
    }

    #[test]
    fn http_401_is_expired_keeping_values() {
        let r = poll_once(Some(CREDS), 0, &Fake(FetchResult::Unauthorized), &good());
        assert_eq!(r, ClaudeUsage { status: ClaudeStatus::Expired, ..good() });
    }

    #[test]
    fn network_failure_is_error_keeping_last_good_values() {
        let r = poll_once(Some(CREDS), 0, &Fake(FetchResult::Failed("timeout".into())), &good());
        assert_eq!(r, ClaudeUsage { status: ClaudeStatus::Error, ..good() });
    }

    #[test]
    fn unparseable_body_is_error_keeping_last_good_values() {
        let r = poll_once(Some(CREDS), 0, &Fake(FetchResult::Body(r#"{"something":"else"}"#.into())), &good());
        assert_eq!(r, ClaudeUsage { status: ClaudeStatus::Error, ..good() });
    }

    #[test]
    fn error_before_any_success_has_no_values() {
        let r = poll_once(Some(CREDS), 0, &Fake(FetchResult::Failed("x".into())), &ClaudeUsage::empty(ClaudeStatus::SignedOut));
        assert_eq!(r, ClaudeUsage::empty(ClaudeStatus::Error));
    }

    // Final review S2: opening the popover polls, debounced with the Refresh button.
    #[test]
    fn popover_open_polls_only_when_the_last_success_is_over_a_minute_old() {
        let s = |n: u64| Some(Duration::from_secs(n));
        assert!(refresh_due(RefreshReason::PopoverOpen, None, None), "never polled");
        assert!(!refresh_due(RefreshReason::PopoverOpen, s(59), s(59)));
        assert!(refresh_due(RefreshReason::PopoverOpen, s(60), s(60)));
        assert!(refresh_due(RefreshReason::PopoverOpen, s(600), s(600)));
    }

    #[test]
    fn the_refresh_button_may_poll_after_ten_seconds() {
        let s = |n: u64| Some(Duration::from_secs(n));
        assert!(!refresh_due(RefreshReason::Button, s(9), s(9)));
        assert!(refresh_due(RefreshReason::Button, s(10), s(10)));
        assert!(refresh_due(RefreshReason::Button, None, None));
    }

    #[test]
    fn asked_for_polls_never_come_closer_than_ten_seconds_even_while_failing() {
        let s = |n: u64| Some(Duration::from_secs(n));
        // No success yet (or a stale one), but a request just went out and failed.
        for reason in [RefreshReason::PopoverOpen, RefreshReason::Button] {
            assert!(!refresh_due(reason, None, s(3)));
            assert!(!refresh_due(reason, s(900), s(9)));
            assert!(refresh_due(reason, s(900), s(10)));
        }
    }

    #[test]
    fn window_starts_a_week_before_the_weekly_reset() {
        assert_eq!(window_start(&Limit { percent: 0.0, resets_at: 10 * WEEK_MS }), 9 * WEEK_MS);
    }

    #[test]
    fn payload_wire_format() {
        let j = serde_json::to_value(good()).unwrap();
        assert_eq!(j["status"], "ok");
        assert_eq!(j["top_model"]["model"], "Opus 5.5");
        assert_eq!(serde_json::to_value(ClaudeStatus::SignedOut).unwrap(), "signed_out");
    }
}
