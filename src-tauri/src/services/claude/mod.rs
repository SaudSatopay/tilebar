//! Claude plan usage: session / weekly limits from Anthropic's OAuth usage endpoint and the
//! week's most-used model from Claude Code's local transcripts. Everything under `~/.claude` is
//! read-only, except the one write-back of a renewed sign-in (`writeback`, spec 5.9). No token or
//! response body ever reaches the log.

pub mod credentials;
pub mod oauth;
pub mod tokens;
pub mod usage;
pub mod writeback;

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};
use ts_rs::TS;

use super::{Service, ServiceCtx};
use crate::config::Config;
use crate::emit::ChangeEmitter;
use crate::shell::idle::idle_ms;
use credentials::{CredStatus, read_credentials, renewable_in, renewal_due};
use oauth::{HttpTokenClient, RefreshError, RenewBackoff, TokenHttp, refresh_scoped};
use tokens::{TokenScanner, display_model};
use usage::{FetchResult, HttpFetcher, Limit, UsageFetcher, parse_usage, top_level_keys};
use writeback::{WriteError, patch_credentials, write_if_unchanged};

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
    /// Expired and not renewable by the dock (no refresh token, or auto-renew off): open Claude Code.
    Expired,
    Error,
    /// The dock tried to renew the sign-in and failed (network or server); it retries with backoff.
    RenewFailed,
    /// The refresh token was rejected: only a new sign-in in Claude Code helps.
    SignInAgain,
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
    poll_inner(creds_json, now_ms, fetcher, prev).0
}

/// [`poll_once`], also saying whether the usage endpoint answered 401.
fn poll_inner(
    creds_json: Option<&str>,
    now_ms: i64,
    fetcher: &dyn UsageFetcher,
    prev: &ClaudeUsage,
) -> (ClaudeUsage, bool) {
    let keep = |status| ClaudeUsage { status, ..prev.clone() };
    let token = match read_credentials(creds_json, now_ms) {
        CredStatus::Ok(t) => t,
        CredStatus::SignedOut => return (ClaudeUsage::empty(ClaudeStatus::SignedOut), false),
        CredStatus::Expired | CredStatus::ExpiredRenewable(_) => return (keep(ClaudeStatus::Expired), false),
    };
    match fetcher.fetch(&token) {
        FetchResult::Unauthorized => (keep(ClaudeStatus::Expired), true),
        FetchResult::Failed(reason) => {
            tracing::warn!("claude usage request failed: {reason}");
            (keep(ClaudeStatus::Error), false)
        }
        FetchResult::Body(body) => match parse_usage(&body) {
            Ok(l) => (
                ClaudeUsage {
                    status: ClaudeStatus::Ok,
                    session: Some(l.session),
                    weekly: Some(l.weekly),
                    top_model: prev.top_model.clone(),
                    updated_at: Some(now_ms),
                },
                false,
            ),
            Err(e) => {
                // Shape only: never the values.
                tracing::warn!("claude usage response not understood ({e:#}); top-level keys: {:?}", top_level_keys(&body));
                (keep(ClaudeStatus::Error), false)
            }
        },
    }
}

/// What one renewal attempt did.
#[derive(Debug, PartialEq, Eq)]
enum RenewResult {
    /// Nothing to do: not due, nothing to renew with, or waiting out a backoff.
    Idle,
    /// New tokens are in the file.
    Renewed,
    /// Someone else changed the file meanwhile: nothing written, the caller re-reads it.
    Changed,
    Failed(RefreshError),
    /// The endpoint answered but the new tokens could not be saved.
    WriteFailed,
}

const WRITE_ATTEMPTS: u32 = 3;
const WRITE_RETRY_PAUSE: Duration = Duration::from_millis(250);

/// Renewal state that outlives one poll: backoff, the last failure, and the credentials file's
/// mtime (the "file changed" signal).
#[derive(Default)]
struct Renewer {
    backoff: RenewBackoff,
    retry_at: Option<Instant>,
    last_failure: Option<RefreshError>,
    mtime: Option<SystemTime>,
    /// The file version a 401-triggered renewal already ran for: one per version.
    unauthorized_done_for: Option<SystemTime>,
}

impl Renewer {
    /// Records the file's mtime; true when it changed since the last look (so a stuck state can
    /// re-check). A change clears the backoff and any failure: there may be a new sign-in.
    fn observe(&mut self, mtime: Option<SystemTime>) -> bool {
        if mtime == self.mtime {
            return false;
        }
        let first_look = self.mtime.is_none();
        self.mtime = mtime;
        self.backoff.file_changed();
        self.retry_at = None;
        self.last_failure = None;
        !first_look
    }

    /// One renewal attempt against `text` (the file's current content). `force`: a 401 asked for
    /// it, so the expiry doesn't matter.
    fn renew(
        &mut self,
        path: &Path,
        text: &str,
        now_ms: i64,
        now: Instant,
        http: &dyn TokenHttp,
        force: bool,
    ) -> RenewResult {
        let due = if force { renewable_in(text) } else { renewal_due(text, now_ms) };
        let Some(r) = due else { return RenewResult::Idle };
        if self.backoff.is_blocked() || self.retry_at.is_some_and(|t| now < t) {
            return RenewResult::Idle;
        }
        let tokens = match refresh_scoped(http, &r.refresh_token, r.scope.as_deref(), now_ms) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("claude sign-in renewal failed: {e}");
                self.retry_at = self.backoff.next_attempt(now, e);
                self.last_failure = Some(e);
                return RenewResult::Failed(e);
            }
        };
        let Ok(patched) = patch_credentials(text, &tokens) else {
            tracing::warn!("claude sign-in renewal: the credentials file has an unexpected shape");
            self.fail_write(now);
            return RenewResult::WriteFailed;
        };
        for attempt in 1..=WRITE_ATTEMPTS {
            match write_if_unchanged(path, text.as_bytes(), &patched) {
                Ok(()) => {
                    self.backoff.succeeded();
                    self.retry_at = None;
                    self.last_failure = None;
                    self.mtime = file_mtime(path);
                    return RenewResult::Renewed;
                }
                Err(WriteError::Changed) => {
                    tracing::info!("claude sign-in renewal: the file changed meanwhile, using the newer one");
                    return RenewResult::Changed;
                }
                Err(e) => {
                    tracing::warn!("claude sign-in renewal: {e} (attempt {attempt})");
                    if attempt < WRITE_ATTEMPTS {
                        std::thread::sleep(WRITE_RETRY_PAUSE);
                    }
                }
            }
        }
        self.fail_write(now);
        RenewResult::WriteFailed
    }

    fn fail_write(&mut self, now: Instant) {
        self.retry_at = self.backoff.next_attempt(now, RefreshError::Network);
        self.last_failure = Some(RefreshError::Network);
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// One poll with renewal (spec 5.9). Reads the credentials file, renews an expired or soon
/// expiring sign-in when `auto_renew` is on and a refresh token is there, then polls. A 401 from
/// the usage endpoint renews once per file version and retries the request once.
#[allow(clippy::too_many_arguments)]
fn poll_cycle(
    path: Option<&Path>,
    now_ms: i64,
    now: Instant,
    fetcher: &dyn UsageFetcher,
    http: &dyn TokenHttp,
    auto_renew: bool,
    st: &mut Renewer,
    prev: &ClaudeUsage,
) -> ClaudeUsage {
    let Some(path) = path else { return poll_once(None, now_ms, fetcher, prev) };
    let mut text = std::fs::read_to_string(path).ok();
    st.observe(file_mtime(path));

    if auto_renew
        && let Some(t) = text.as_deref()
        && matches!(st.renew(path, t, now_ms, now, http, false), RenewResult::Renewed | RenewResult::Changed)
    {
        text = std::fs::read_to_string(path).ok();
    }

    let (mut result, unauthorized) = poll_inner(text.as_deref(), now_ms, fetcher, prev);
    if unauthorized && auto_renew && st.unauthorized_done_for != st.mtime.or(Some(SystemTime::UNIX_EPOCH)) {
        st.unauthorized_done_for = st.mtime.or(Some(SystemTime::UNIX_EPOCH));
        if let Some(t) = text.as_deref()
            && matches!(st.renew(path, t, now_ms, now, http, true), RenewResult::Renewed | RenewResult::Changed)
        {
            st.unauthorized_done_for = st.mtime.or(Some(SystemTime::UNIX_EPOCH));
            text = std::fs::read_to_string(path).ok();
            result = poll_inner(text.as_deref(), now_ms, fetcher, prev).0;
        }
    }

    if result.status == ClaudeStatus::Expired && auto_renew {
        if st.backoff.is_blocked() {
            result.status = ClaudeStatus::SignInAgain;
        } else if st.last_failure.is_some() {
            result.status = ClaudeStatus::RenewFailed;
        }
    }
    result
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
            .spawn(move || poll_loop(shared, ctx, rx, scan_tx, &HttpFetcher, &HttpTokenClient))?;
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
    http: &dyn TokenHttp,
) {
    let creds_path = credentials::credentials_path();
    let mut renewer = Renewer::default();
    let mut last_poll: Option<Instant> = None;
    // The last poll that came back `Ok`, for the refresh debounce.
    let mut last_ok: Option<Instant> = None;
    let mut forced = false;
    loop {
        // The file-changed signal, on every tick: a sign-in that was stuck re-checks at once
        // (a metadata call, no read). Not while the poll just below is about to look anyway.
        let changed = creds_path.as_deref().is_some_and(|p| renewer.observe(file_mtime(p)));
        let stuck = !matches!(
            shared.state.lock().unwrap_or_else(PoisonError::into_inner).status,
            ClaudeStatus::Ok | ClaudeStatus::Error
        );
        forced |= changed && stuck;
        let due = last_poll.is_none_or(|t| t.elapsed() >= POLL_INTERVAL);
        let active = !ctx.paused.load(Ordering::Relaxed) && idle_ms() <= IDLE_LIMIT_MS;
        if forced || (due && active) {
            let started = Instant::now();
            last_poll = Some(started);
            let prev = shared.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
            let now_ms = chrono::Utc::now().timestamp_millis();
            let next = poll_cycle(
                creds_path.as_deref(),
                now_ms,
                started,
                fetcher,
                http,
                auto_renew_enabled(&ctx.app),
                &mut renewer,
                &prev,
            );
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

/// The "Renew Claude sign-in" setting, read at each poll. Off when the config isn't available.
fn auto_renew_enabled(app: &AppHandle) -> bool {
    app.try_state::<Mutex<Config>>()
        .is_some_and(|c| c.lock().unwrap_or_else(PoisonError::into_inner).claude_auto_renew)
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

    // ---- renewal (spec 5.9) ----

    use oauth::HttpReply;
    use std::sync::atomic::AtomicUsize;

    /// Counts calls; replies with `reply`; optionally runs `before` first (simulates Claude Code
    /// refreshing the file while the dock's request is in flight).
    struct FakeHttp {
        calls: AtomicUsize,
        reply: fn() -> HttpReply,
        before: Option<Box<dyn Fn() + Send + Sync>>,
    }
    impl FakeHttp {
        fn new(reply: fn() -> HttpReply) -> Self {
            FakeHttp { calls: AtomicUsize::new(0), reply, before: None }
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }
    impl TokenHttp for FakeHttp {
        fn post_json(&self, _url: &str, _body: &str) -> HttpReply {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(b) = &self.before {
                b();
            }
            (self.reply)()
        }
    }
    fn renewed() -> HttpReply {
        HttpReply::Status(200, r#"{"access_token":"NEW-A","refresh_token":"NEW-R","expires_in":3600}"#.into())
    }
    fn invalid_grant() -> HttpReply {
        HttpReply::Status(400, r#"{"error":"invalid_grant"}"#.into())
    }
    fn unreachable_http() -> HttpReply {
        panic!("the token endpoint must not be called")
    }

    /// Accepts only `good`; remembers the tokens it saw.
    struct TokenFetcher {
        good: &'static str,
        seen: Mutex<Vec<String>>,
    }
    impl TokenFetcher {
        fn new(good: &'static str) -> Self {
            TokenFetcher { good, seen: Mutex::new(Vec::new()) }
        }
    }
    impl UsageFetcher for TokenFetcher {
        fn fetch(&self, token: &str) -> FetchResult {
            self.seen.lock().unwrap().push(token.to_string());
            if token == self.good { FetchResult::Body(BODY.into()) } else { FetchResult::Unauthorized }
        }
    }

    const NOW_MS: i64 = 1_800_000_000_000;

    fn creds(access: &str, refresh: Option<&str>, expires_at: i64) -> String {
        let r = refresh.map(|r| format!(r#""refreshToken":"{r}","#)).unwrap_or_default();
        format!(
            r#"{{"mcpOAuth":{{"srv":{{"accessToken":"MCP"}}}},"claudeAiOauth":{{"accessToken":"{access}",{r}"expiresAt":{expires_at},"scopes":["user:inference"]}}}}"#
        )
    }

    fn cycle(path: &Path, fetcher: &dyn UsageFetcher, http: &dyn TokenHttp, auto: bool, st: &mut Renewer) -> ClaudeUsage {
        poll_cycle(Some(path), NOW_MS, Instant::now(), fetcher, http, auto, st, &good())
    }

    #[test]
    fn renews_when_expired_and_writes_back() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS - 1000)).unwrap();
        let (http, fetcher) = (FakeHttp::new(renewed), TokenFetcher::new("NEW-A"));
        let r = cycle(&p, &fetcher, &http, true, &mut Renewer::default());
        assert_eq!(r.status, ClaudeStatus::Ok);
        assert_eq!(http.calls(), 1);
        assert_eq!(*fetcher.seen.lock().unwrap(), vec!["NEW-A"]);
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["claudeAiOauth"]["accessToken"], "NEW-A");
        assert_eq!(v["claudeAiOauth"]["refreshToken"], "NEW-R");
        assert_eq!(v["claudeAiOauth"]["expiresAt"], NOW_MS + 3_600_000);
        assert_eq!(v["mcpOAuth"]["srv"]["accessToken"], "MCP");
    }

    #[test]
    fn renews_5_minutes_early() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        let fetcher = TokenFetcher::new("NEW-A");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS + 4 * 60_000)).unwrap();
        let http = FakeHttp::new(renewed);
        assert_eq!(cycle(&p, &fetcher, &http, true, &mut Renewer::default()).status, ClaudeStatus::Ok);
        assert_eq!(http.calls(), 1, "4 minutes left renews");

        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS + 6 * 60_000)).unwrap();
        let http = FakeHttp::new(unreachable_http);
        let fetcher = TokenFetcher::new("OLD-A");
        assert_eq!(cycle(&p, &fetcher, &http, true, &mut Renewer::default()).status, ClaudeStatus::Ok);
        assert_eq!(http.calls(), 0, "6 minutes left does not");
    }

    #[test]
    fn concurrent_change_aborts_and_uses_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS - 1000)).unwrap();
        let theirs = creds("CLI-A", Some("CLI-R"), NOW_MS + 3_600_000);
        let (pp, tt) = (p.clone(), theirs.clone());
        let mut http = FakeHttp::new(renewed);
        http.before = Some(Box::new(move || std::fs::write(&pp, &tt).unwrap()));
        let fetcher = TokenFetcher::new("CLI-A");
        let r = cycle(&p, &fetcher, &http, true, &mut Renewer::default());
        assert_eq!(r.status, ClaudeStatus::Ok);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), theirs, "the dock never overwrote the newer file");
        assert_eq!(*fetcher.seen.lock().unwrap(), vec!["CLI-A"]);
    }

    #[test]
    fn http_401_triggers_one_renewal() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        // Not expired by the clock, but the server says 401.
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS + 3_600_000)).unwrap();
        let http = FakeHttp::new(renewed);
        let fetcher = TokenFetcher::new("NEW-A");
        let mut st = Renewer::default();
        assert_eq!(cycle(&p, &fetcher, &http, true, &mut st).status, ClaudeStatus::Ok);
        assert_eq!(http.calls(), 1);
        assert_eq!(*fetcher.seen.lock().unwrap(), vec!["OLD-A", "NEW-A"], "one retry with the new token");

        // The new token is rejected too (server side problem): no second renewal for this file.
        let fetcher = TokenFetcher::new("never");
        let r = cycle(&p, &fetcher, &http, true, &mut st);
        assert_eq!(r.status, ClaudeStatus::Expired);
        assert_eq!(http.calls(), 1);
    }

    #[test]
    fn failed_renewal_shows_renew_failed_and_waits_out_the_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS - 1000)).unwrap();
        let http = FakeHttp::new(|| HttpReply::Network);
        let fetcher = TokenFetcher::new("x");
        let mut st = Renewer::default();
        let t0 = Instant::now();
        let at = |st: &mut Renewer, secs: u64| {
            poll_cycle(Some(&p), NOW_MS, t0 + Duration::from_secs(secs), &fetcher, &http, true, st, &good())
        };
        assert_eq!(at(&mut st, 0).status, ClaudeStatus::RenewFailed);
        assert_eq!(at(&mut st, 30).status, ClaudeStatus::RenewFailed);
        assert_eq!(http.calls(), 1, "inside the first minute");
        assert_eq!(at(&mut st, 61).status, ClaudeStatus::RenewFailed);
        assert_eq!(http.calls(), 2);
    }

    #[test]
    fn invalid_grant_stops_until_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS - 1000)).unwrap();
        let http = FakeHttp::new(invalid_grant);
        let fetcher = TokenFetcher::new("x");
        let mut st = Renewer::default();
        assert_eq!(cycle(&p, &fetcher, &http, true, &mut st).status, ClaudeStatus::SignInAgain);
        assert_eq!(cycle(&p, &fetcher, &http, true, &mut st).status, ClaudeStatus::SignInAgain);
        assert_eq!(http.calls(), 1, "no second attempt");
        // The file changes on disk (a new sign-in, or Claude Code's own refresh): try again.
        assert!(st.observe(Some(SystemTime::now() + Duration::from_secs(5))));
        assert_eq!(cycle(&p, &fetcher, &http, true, &mut st).status, ClaudeStatus::SignInAgain);
        assert_eq!(http.calls(), 2);
    }

    #[test]
    fn observe_reports_only_real_changes() {
        let mut st = Renewer::default();
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        assert!(!st.observe(Some(t)), "first look is not a change");
        assert!(!st.observe(Some(t)));
        assert!(st.observe(Some(t + Duration::from_secs(1))));
    }

    #[test]
    fn auto_renew_off_never_calls_token_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        let http = FakeHttp::new(unreachable_http);
        // Expired, and a 401 on a not-yet-expired token: neither renews.
        for creds_text in [creds("A", Some("R"), NOW_MS - 1000), creds("A", Some("R"), NOW_MS + 3_600_000)] {
            std::fs::write(&p, creds_text).unwrap();
            let r = cycle(&p, &TokenFetcher::new("never"), &http, false, &mut Renewer::default());
            assert_eq!(r.status, ClaudeStatus::Expired);
        }
        assert_eq!(http.calls(), 0);
    }

    #[test]
    fn no_refresh_token_keeps_open_claude_code_message() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("A", None, NOW_MS - 1000)).unwrap();
        let http = FakeHttp::new(unreachable_http);
        let r = cycle(&p, &TokenFetcher::new("x"), &http, true, &mut Renewer::default());
        assert_eq!(r.status, ClaudeStatus::Expired);
        assert_eq!(http.calls(), 0);
    }

    #[test]
    fn new_statuses_wire_format() {
        assert_eq!(serde_json::to_value(ClaudeStatus::RenewFailed).unwrap(), "renew_failed");
        assert_eq!(serde_json::to_value(ClaudeStatus::SignInAgain).unwrap(), "sign_in_again");
    }
}
