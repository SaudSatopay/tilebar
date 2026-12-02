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
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};
use ts_rs::TS;

use super::{Service, ServiceCtx};
use crate::config::Config;
use crate::emit::ChangeEmitter;
use crate::shell::idle::idle_ms;
use credentials::{CredStatus, RENEW_GRACE_MS, read_credentials, renewable_in, renewal_due};
use oauth::{HttpTokenClient, RefreshError, RenewBackoff, TokenHttp, refresh_scoped};
use tokens::{TokenScanner, display_model};
use usage::{FetchResult, HttpFetcher, Limit, UsageFetcher, describe_usage_shape, parse_usage, top_level_keys};
use writeback::{TokenSet, WriteError, kept_tokens, patch_credentials, recover_leftovers, write_unless_superseded};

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
                if !SHAPE_LOGGED.swap(true, Ordering::Relaxed) {
                    tracing::warn!("claude usage response shape (names and types only): {}", describe_usage_shape(&body));
                }
                (keep(ClaudeStatus::Error), false)
            }
        },
    }
}

/// The shape dump is logged once per process run.
static SHAPE_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What one renewal attempt did.
#[derive(Debug, PartialEq, Eq)]
enum RenewResult {
    /// Nothing to do: not due, nothing to renew with, or waiting out a backoff.
    Idle,
    /// New tokens are in the file.
    Renewed,
    /// Someone else's refresh got there first: nothing written, the caller re-reads the file.
    Changed,
    Failed(RefreshError),
    /// The renewal can't run safely (the file can't take the patch) or the new tokens are still
    /// waiting to be written.
    WriteFailed,
}

/// How long after expiry the dock waits (and, after a 401, how long it waits before acting on it).
const GRACE: Duration = Duration::from_millis(RENEW_GRACE_MS as u64);
/// New tokens that could not be written are retried this often for [`FAST_WRITE_RETRIES`] tries
/// (about a minute), then on every tick.
const WRITE_RETRY: Duration = Duration::from_secs(5);
const FAST_WRITE_RETRIES: u32 = 12;

/// Tokens the server has already issued (the old refresh token is retired) that are not in the
/// file yet. Kept in memory, never logged, until written or superseded. No `Debug`.
struct Pending {
    tokens: TokenSet,
    /// The refresh token the request used.
    sent_refresh: String,
    failures: u32,
    next_try: Instant,
    /// When the "can't write yet" warning was last logged (see [`should_log_write_failure`]).
    last_logged: Option<Instant>,
}

/// The "new tokens can't be written" warning: on the first failure, when the 5 s retries give way
/// to the 30 s tick, then at most once per 30 minutes (the longest backoff step), so a file that
/// is gone for good doesn't fill the log.
fn should_log_write_failure(failures: u32, since_last_log: Option<Duration>) -> bool {
    failures == 1
        || failures == FAST_WRITE_RETRIES
        || since_last_log.is_none_or(|d| d >= Duration::from_secs(30 * 60))
}

/// A token's fingerprint, to remember which access tokens a 401 already acted on without keeping
/// (or ever logging) the token itself.
fn token_hash(token: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    token.hash(&mut h);
    h.finish()
}

/// A 401 on an access token the dock wrote, or adopted from Claude Code, in the last 10 minutes
/// is an error to show, not a reason to rotate the refresh token again.
const FRESH_WINDOW: Duration = Duration::from_secs(10 * 60);
/// How many access-token fingerprints a 401 remembers.
const ACTED_KEEP: usize = 8;

/// A 401 seen for one version of the credentials file.
struct Unauthorized {
    first_seen: Instant,
    /// A renewal already ran for this episode: one per 401, not a loop.
    acted: bool,
}

/// What the renewal lock guards beyond the renewal itself: new tokens a poll thread got but
/// hasn't written yet, kept here between its locked sections so they outlive the thread.
#[derive(Default)]
struct RenewalSlot {
    pending: Option<Pending>,
}

/// The renewal lock (see [`renewal_guard`]).
type RenewalGuard = Arc<Mutex<RenewalSlot>>;

/// The process-wide renewal lock (final review m-1). Every renewal step (crash recovery, reading
/// the file, the refresh request, the write) runs while holding it, across service stop and
/// start: a poll thread started while a stopped one is still finishing its renewal (the widget
/// removed and added back in the picker) waits for it and then reads what it wrote, so the same
/// refresh token is never sent twice, and the recovery can't touch another thread's temp file
/// mid-write. Tokens still unwritten when a poll thread ends stay here for the next one.
fn renewal_guard() -> RenewalGuard {
    static GUARD: LazyLock<RenewalGuard> = LazyLock::new(RenewalGuard::default);
    GUARD.clone()
}

/// Renewal state that outlives one poll: backoff, the last failure, undelivered tokens, and the
/// credentials file's mtime (the "file changed" signal).
#[derive(Default)]
struct Renewer {
    /// The renewal lock: [`renewal_guard`] for the poll thread, a private one by default (tests).
    guard: RenewalGuard,
    backoff: RenewBackoff,
    retry_at: Option<Instant>,
    last_failure: Option<RefreshError>,
    mtime: Option<SystemTime>,
    pending: Option<Pending>,
    unauthorized: Option<Unauthorized>,
    /// When the dock last wrote or adopted a token set (see [`FRESH_WINDOW`]).
    fresh_since: Option<Instant>,
    /// Fingerprints of the access tokens a 401 already renewed: one 401-triggered renewal each.
    acted_hashes: Vec<u64>,
}

impl Renewer {
    /// The poll thread's renewer: it shares the process-wide renewal lock.
    fn process_wide() -> Renewer {
        Renewer { guard: renewal_guard(), ..Renewer::default() }
    }

    /// Runs `f` as the only renewal work in the process: holds the renewal lock throughout, takes
    /// over tokens another poll thread left unwritten, and leaves whatever is still unwritten in
    /// the lock's slot for whoever runs next (this thread's next tick, or a restarted service's).
    fn exclusive<R>(&mut self, f: impl FnOnce(&mut Renewer) -> R) -> R {
        let guard = self.guard.clone();
        let mut slot = guard.lock().unwrap_or_else(PoisonError::into_inner);
        if self.pending.is_none() {
            self.pending = slot.pending.take();
        }
        let r = f(self);
        slot.pending = self.pending.take();
        r
    }

    /// Crash recovery, at start and then on each tick while something is left over, under the
    /// renewal lock: finishes an interrupted swap (`recover_leftovers`). Tokens a crash or a failed
    /// last write left in the temp file beside an older sign-in whose token has expired become
    /// pending tokens and are written like any others, instead of being lost, and the file's
    /// refresh token, which the server has already retired, is never sent (final review m-7). A
    /// live sign-in in the file is left alone until it expires. Returns whether nothing is left
    /// over.
    fn recover(&mut self, path: &Path, now_ms: i64, now: Instant) -> bool {
        let tidy = recover_leftovers(path);
        if tidy || self.pending.is_some() {
            return tidy;
        }
        if let Some(k) = kept_tokens(path)
            && k.file_expires_at_ms <= now_ms
        {
            tracing::info!("claude sign-in recovery: saving renewed tokens an interrupted write left behind");
            self.pending =
                Some(Pending { tokens: k.tokens, sent_refresh: k.file_refresh, failures: 0, next_try: now, last_logged: None });
        }
        false
    }

    /// Records the file's mtime; true when it changed since the last look (so a stuck state can
    /// re-check). A change clears the backoff and any failure: there may be a new sign-in.
    /// Undelivered tokens are kept: they are checked against the file when written.
    fn observe(&mut self, mtime: Option<SystemTime>, now: Instant) -> bool {
        if mtime == self.mtime {
            return false;
        }
        let first_look = self.mtime.is_none();
        if !first_look {
            // Someone else wrote the file (Claude Code, the desktop app): what's in it is adopted.
            self.fresh_since = Some(now);
        }
        self.mtime = mtime;
        self.backoff.file_changed();
        self.retry_at = None;
        self.last_failure = None;
        self.unauthorized = None;
        !first_look
    }

    /// A failed renewal's backoff has run out (and it isn't the dead-refresh-token case).
    fn retry_due(&self, now: Instant) -> bool {
        !self.backoff.is_blocked()
            && self.pending.is_none()
            && matches!(self.last_failure, Some(e) if e != RefreshError::InvalidGrant)
            && self.retry_at.is_some_and(|t| now >= t)
    }

    fn pending_due(&self, now: Instant) -> bool {
        self.pending.as_ref().is_some_and(|p| now >= p.next_try)
    }

    /// At service stop: one last try to write tokens still waiting, and say (without any token
    /// text) how it went. `None`: nothing was waiting. Tokens it can't write stay pending: under
    /// [`Renewer::exclusive`] they go to the next poll thread of this process (the widget added
    /// back), and a temp file a failed swap left keeps them for the next start.
    fn final_flush(&mut self, path: &Path, now: Instant) -> Option<bool> {
        self.pending.as_ref()?;
        let ok = matches!(self.flush_pending(path, now), RenewResult::Renewed | RenewResult::Changed);
        if ok {
            tracing::info!("claude sign-in renewal: the waiting tokens were written at stop");
        } else {
            tracing::warn!(
                "claude sign-in renewal: a renewed sign-in could not be saved at stop; it is kept for the widget's next start in this session"
            );
        }
        Some(ok)
    }

    /// How long the poll loop may sleep: short while tokens wait to be written.
    fn wait_hint(&self) -> Duration {
        match &self.pending {
            Some(p) if p.failures < FAST_WRITE_RETRIES => WRITE_RETRY,
            _ => TICK,
        }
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
        if self.pending.is_some() {
            return self.flush_pending(path, now);
        }
        let due = if force { renewable_in(text) } else { renewal_due(text, now_ms) };
        let Some(r) = due else { return RenewResult::Idle };
        if self.backoff.is_blocked() || self.retry_at.is_some_and(|t| now < t) {
            return RenewResult::Idle;
        }
        // Dry run, before the request: if the new tokens couldn't be written, don't spend the
        // refresh token at all.
        let probe = TokenSet { access_token: "x".into(), refresh_token: Some("x".into()), expires_at_ms: 0 };
        let read_only = std::fs::metadata(path).map(|m| m.permissions().readonly()).unwrap_or(false);
        if read_only || patch_credentials(text, &probe).is_err() {
            tracing::warn!("claude sign-in renewal skipped: the credentials file can't take the update");
            self.last_failure = Some(RefreshError::Unparseable);
            return RenewResult::WriteFailed;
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
        self.pending =
            Some(Pending { tokens, sent_refresh: r.refresh_token, failures: 0, next_try: now, last_logged: None });
        self.flush_pending(path, now)
    }

    /// Tries to write the waiting tokens. They stay in memory until written or until the file holds
    /// a different refresh token (someone else's refresh won).
    fn flush_pending(&mut self, path: &Path, now: Instant) -> RenewResult {
        let Some(p) = self.pending.as_mut() else { return RenewResult::Idle };
        match write_unless_superseded(path, &p.sent_refresh, &p.tokens) {
            Ok(()) => {
                self.pending = None;
                self.backoff.succeeded();
                self.retry_at = None;
                self.last_failure = None;
                self.mtime = file_mtime(path);
                self.fresh_since = Some(now);
                RenewResult::Renewed
            }
            Err(WriteError::Superseded) => {
                tracing::info!("claude sign-in renewal: the file holds a newer sign-in, using that");
                self.pending = None;
                self.fresh_since = Some(now);
                RenewResult::Changed
            }
            Err(e) => {
                p.failures += 1;
                p.next_try = now + if p.failures < FAST_WRITE_RETRIES { WRITE_RETRY } else { Duration::ZERO };
                if should_log_write_failure(p.failures, p.last_logged.map(|t| now.duration_since(t))) {
                    p.last_logged = Some(now);
                    tracing::warn!("claude sign-in renewal: new tokens not written yet: {e}");
                }
                self.last_failure = Some(RefreshError::Network);
                RenewResult::WriteFailed
            }
        }
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// One poll with renewal (spec 5.9). Reads the credentials file and, when `auto_renew` is on and
/// the token expired at least 2 minutes ago with a refresh token present, renews it; then polls.
/// A 401 from the usage endpoint is given the same 2 minutes, then renews once and retries the
/// request once. Tokens the server already issued are written even if `auto_renew` was switched
/// off meanwhile.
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
    st.observe(file_mtime(path), now);
    if st.pending.is_some() {
        st.flush_pending(path, now);
    }
    // A backoff that ran out is consumed by this cycle: a failure re-arms it, nothing else does.
    if st.retry_at.is_some_and(|t| now >= t) {
        st.retry_at = None;
    }
    let mut text = std::fs::read_to_string(path).ok();

    if auto_renew
        && let Some(t) = text.as_deref()
        && matches!(st.renew(path, t, now_ms, now, http, false), RenewResult::Renewed | RenewResult::Changed)
    {
        text = std::fs::read_to_string(path).ok();
    }

    let (mut result, unauthorized) = poll_inner(text.as_deref(), now_ms, fetcher, prev);
    if !unauthorized {
        st.unauthorized = None;
        if result.status == ClaudeStatus::Ok {
            // The token works: whatever failed before is over.
            st.last_failure = None;
            st.retry_at = None;
            st.backoff.succeeded();
        }
    } else if auto_renew {
        let hash = match read_credentials(text.as_deref(), now_ms) {
            CredStatus::Ok(t) => Some(token_hash(&t)),
            _ => None,
        };
        if st.fresh_since.is_some_and(|f| now.duration_since(f) < FRESH_WINDOW) {
            // Written or adopted minutes ago: rotating it again can't help. Show the error.
            result.status = ClaudeStatus::Error;
        } else {
            let u = st.unauthorized.get_or_insert(Unauthorized { first_seen: now, acted: false });
            let seen_before = hash.is_some_and(|h| st.acted_hashes.contains(&h));
            if !u.acted && !seen_before && now.duration_since(u.first_seen) >= GRACE {
                let outcome = match text.as_deref() {
                    Some(t) => st.renew(path, t, now_ms, now, http, true),
                    None => RenewResult::Idle,
                };
                match outcome {
                    RenewResult::Renewed | RenewResult::Changed => {
                        if let Some(u) = st.unauthorized.as_mut() {
                            u.acted = true;
                        }
                        if let Some(h) = hash {
                            st.acted_hashes.push(h);
                            if st.acted_hashes.len() > ACTED_KEEP {
                                st.acted_hashes.remove(0);
                            }
                        }
                        text = std::fs::read_to_string(path).ok();
                        result = poll_inner(text.as_deref(), now_ms, fetcher, prev).0;
                        if result.status == ClaudeStatus::Expired {
                            // The new token was refused too: an error, not another rotation.
                            result.status = ClaudeStatus::Error;
                        }
                    }
                    // A failed renewal stays open: the backoff decides when it is tried again.
                    _ => {}
                }
            }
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
    weekly.resets_at.unwrap_or_else(|| chrono::Utc::now().timestamp_millis()) - WEEK_MS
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

    /// Returns at once. A renewal in flight finishes on the old poll thread under the renewal lock
    /// ([`renewal_guard`]), which a service started again meanwhile waits for.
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
    // Every tick runs under the process-wide renewal lock (final review m-1): a poll thread of a
    // service that was just stopped may still be finishing its renewal, so this one waits for it
    // and then sees what it wrote (and takes over tokens it couldn't write).
    let mut renewer = Renewer::process_wide();
    let now_ms = || chrono::Utc::now().timestamp_millis();
    // A crash mid-write may have left a temp file holding the only good copy (or tokens). Whatever
    // can't be put right now is retried on each tick.
    let mut tidy =
        creds_path.as_deref().is_none_or(|p| renewer.exclusive(|r| r.recover(p, now_ms(), Instant::now())));
    let mut last_poll: Option<Instant> = None;
    // The last poll that came back `Ok`, for the refresh debounce.
    let mut last_ok: Option<Instant> = None;
    let mut forced = false;
    loop {
        let wait = renewer.exclusive(|renewer| {
            if !tidy && let Some(p) = creds_path.as_deref() {
                tidy = renewer.recover(p, now_ms(), Instant::now());
            }
            // The file-changed signal, on every tick: a sign-in that was stuck re-checks at once
            // (a metadata call, no read). Not while the poll just below is about to look anyway.
            let changed = creds_path.as_deref().is_some_and(|p| renewer.observe(file_mtime(p), Instant::now()));
            let stuck = !matches!(
                shared.state.lock().unwrap_or_else(PoisonError::into_inner).status,
                ClaudeStatus::Ok | ClaudeStatus::Error
            );
            let active = !ctx.paused.load(Ordering::Relaxed) && idle_ms() <= IDLE_LIMIT_MS;
            let now = Instant::now();
            // Tokens the server already issued are written first, active or not.
            if renewer.pending_due(now)
                && let Some(p) = creds_path.as_deref()
                && matches!(renewer.flush_pending(p, now), RenewResult::Renewed | RenewResult::Changed)
            {
                forced = true;
            }
            // A failed renewal retries on its own 1 / 5 / 30 minute clock, checked on this tick.
            forced |= (changed && stuck) || (renewer.retry_due(now) && active);
            let due = last_poll.is_none_or(|t| t.elapsed() >= POLL_INTERVAL);
            if forced || (due && active) {
                let started = Instant::now();
                last_poll = Some(started);
                let prev = shared.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let next = poll_cycle(
                    creds_path.as_deref(),
                    now_ms(),
                    started,
                    fetcher,
                    http,
                    auto_renew_enabled(&ctx.app),
                    renewer,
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
            renewer.wait_hint()
        });
        match rx.recv_timeout(wait) {
            Ok(Msg::Refresh(reason)) => {
                forced = refresh_due(reason, last_ok.map(|t| t.elapsed()), last_poll.map(|t| t.elapsed()));
                if !forced {
                    tracing::debug!("claude usage: {reason:?} refresh skipped, polled recently");
                }
            }
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(p) = creds_path.as_deref() {
                    renewer.exclusive(|r| r.final_flush(p, Instant::now()));
                }
                return;
            }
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
            session: Some(Limit { percent: 10.0, resets_at: Some(1) }),
            weekly: Some(Limit { percent: 20.0, resets_at: Some(2) }),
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
        assert_eq!(window_start(&Limit { percent: 0.0, resets_at: Some(10 * WEEK_MS) }), 9 * WEEK_MS);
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
    const MIN: i64 = 60_000;
    /// Expired three minutes ago: past the two-minute grace.
    const EXPIRED: i64 = NOW_MS - 3 * MIN;

    fn creds(access: &str, refresh: Option<&str>, expires_at: i64) -> String {
        let r = refresh.map(|r| format!(r#""refreshToken":"{r}","#)).unwrap_or_default();
        format!(
            r#"{{"mcpOAuth":{{"srv":{{"accessToken":"MCP"}}}},"claudeAiOauth":{{"accessToken":"{access}",{r}"expiresAt":{expires_at},"scopes":["user:inference"]}}}}"#
        )
    }

    fn cycle(path: &Path, fetcher: &dyn UsageFetcher, http: &dyn TokenHttp, auto: bool, st: &mut Renewer) -> ClaudeUsage {
        poll_cycle(Some(path), NOW_MS, Instant::now(), fetcher, http, auto, st, &good())
    }

    fn read_json(p: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    #[test]
    fn renews_when_expired_and_writes_back() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        let (http, fetcher) = (FakeHttp::new(renewed), TokenFetcher::new("NEW-A"));
        let r = cycle(&p, &fetcher, &http, true, &mut Renewer::default());
        assert_eq!(r.status, ClaudeStatus::Ok);
        assert_eq!(http.calls(), 1);
        assert_eq!(*fetcher.seen.lock().unwrap(), vec!["NEW-A"]);
        let v = read_json(&p);
        assert_eq!(v["claudeAiOauth"]["accessToken"], "NEW-A");
        assert_eq!(v["claudeAiOauth"]["refreshToken"], "NEW-R");
        assert_eq!(v["claudeAiOauth"]["expiresAt"], NOW_MS + 3_600_000);
        assert_eq!(v["mcpOAuth"]["srv"]["accessToken"], "MCP");
    }

    #[test]
    fn waits_2_minutes_after_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        for (expired_for, renews) in [(0, false), (MIN, false), (2 * MIN - 1, false), (2 * MIN, true), (10 * MIN, true)] {
            std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS - expired_for)).unwrap();
            let http = FakeHttp::new(renewed);
            cycle(&p, &TokenFetcher::new("NEW-A"), &http, true, &mut Renewer::default());
            assert_eq!(http.calls(), usize::from(renews), "expired {expired_for} ms ago");
        }
    }

    #[test]
    fn does_not_renew_before_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        for left in [1, 4 * MIN, 6 * MIN, 60 * MIN] {
            std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS + left)).unwrap();
            let http = FakeHttp::new(unreachable_http);
            let r = cycle(&p, &TokenFetcher::new("OLD-A"), &http, true, &mut Renewer::default());
            assert_eq!(r.status, ClaudeStatus::Ok, "{left} ms left");
            assert_eq!(http.calls(), 0);
        }
    }

    #[test]
    fn concurrent_change_aborts_and_uses_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        let theirs = creds("CLI-A", Some("CLI-R"), NOW_MS + 3_600_000);
        let (pp, tt) = (p.clone(), theirs.clone());
        let mut http = FakeHttp::new(renewed);
        http.before = Some(Box::new(move || std::fs::write(&pp, &tt).unwrap()));
        let fetcher = TokenFetcher::new("CLI-A");
        let mut st = Renewer::default();
        let r = cycle(&p, &fetcher, &http, true, &mut st);
        assert_eq!(r.status, ClaudeStatus::Ok);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), theirs, "the dock never overwrote the newer file");
        assert_eq!(*fetcher.seen.lock().unwrap(), vec!["CLI-A"]);
        assert!(st.pending.is_none(), "our tokens are dropped only because theirs superseded them");
    }

    #[test]
    fn claude_code_blanking_the_file_meanwhile_does_not_lose_our_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        let pp = p.clone();
        let mut http = FakeHttp::new(renewed);
        http.before = Some(Box::new(move || std::fs::write(&pp, creds("", Some(""), 0)).unwrap()));
        let r = cycle(&p, &TokenFetcher::new("NEW-A"), &http, true, &mut Renewer::default());
        assert_eq!(r.status, ClaudeStatus::Ok);
        assert_eq!(read_json(&p)["claudeAiOauth"]["refreshToken"], "NEW-R");
    }

    #[test]
    fn patch_checked_before_request() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        // No expiresAt: valid for polling, but the update can't be applied. A 401 would renew it.
        std::fs::write(&p, r#"{"claudeAiOauth":{"accessToken":"A","refreshToken":"R"}}"#).unwrap();
        let http = FakeHttp::new(unreachable_http);
        let mut st = Renewer::default();
        let t0 = Instant::now();
        let fetcher = TokenFetcher::new("never");
        for secs in [0, 130] {
            poll_cycle(Some(&p), NOW_MS, t0 + Duration::from_secs(secs), &fetcher, &http, true, &mut st, &good());
        }
        assert_eq!(http.calls(), 0, "the refresh token is not spent when the result couldn't be saved");
        let r = poll_cycle(Some(&p), NOW_MS, t0 + Duration::from_secs(131), &fetcher, &http, true, &mut st, &good());
        assert_eq!(r.status, ClaudeStatus::RenewFailed);
    }

    #[test]
    fn failed_write_keeps_tokens_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        let original = creds("OLD-A", Some("OLD-R"), EXPIRED);
        std::fs::write(&p, &original).unwrap();
        // A directory on the temp name makes every write fail until it is removed.
        let squat = dir.path().join(".credentials.json.tilebar-tmp");
        std::fs::create_dir(&squat).unwrap();
        let http = FakeHttp::new(renewed);
        let fetcher = TokenFetcher::new("NEW-A");
        let mut st = Renewer::default();
        let t0 = Instant::now();
        let r = poll_cycle(Some(&p), NOW_MS, t0, &fetcher, &http, true, &mut st, &good());
        assert_eq!(r.status, ClaudeStatus::RenewFailed);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original, "the original is untouched");
        assert!(st.pending.is_some(), "the new tokens are kept");
        assert_eq!(st.wait_hint(), Duration::from_secs(5));
        // Not due yet: no write attempt, and never a second refresh while tokens wait.
        assert!(!st.pending_due(t0 + Duration::from_secs(4)));
        // The obstacle goes away; the 5 s retry writes them.
        std::fs::remove_dir(&squat).unwrap();
        let t1 = t0 + Duration::from_secs(5);
        assert!(st.pending_due(t1));
        assert_eq!(st.flush_pending(&p, t1), RenewResult::Renewed);
        assert!(st.pending.is_none());
        assert_eq!(read_json(&p)["claudeAiOauth"]["refreshToken"], "NEW-R");
        assert_eq!(http.calls(), 1, "one refresh only");
    }

    #[test]
    fn failed_write_slows_to_the_tick_after_a_minute_and_stops_when_superseded() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        std::fs::create_dir(dir.path().join(".credentials.json.tilebar-tmp")).unwrap();
        let mut st = Renewer::default();
        let t0 = Instant::now();
        poll_cycle(Some(&p), NOW_MS, t0, &TokenFetcher::new("x"), &FakeHttp::new(renewed), true, &mut st, &good());
        for i in 1..=FAST_WRITE_RETRIES + 1 {
            st.flush_pending(&p, t0 + Duration::from_secs(5 * u64::from(i)));
        }
        assert_eq!(st.wait_hint(), TICK, "after a minute of 5 s retries it falls back to the tick");
        assert!(st.pending_due(t0 + Duration::from_secs(66)), "due again on the very next tick");
        // Claude Code signs in again meanwhile: a different refresh token wins.
        std::fs::write(&p, creds("CLI-A", Some("CLI-R"), NOW_MS + 60 * MIN)).unwrap();
        assert_eq!(st.flush_pending(&p, t0 + Duration::from_secs(90)), RenewResult::Changed);
        assert!(st.pending.is_none());
        assert_eq!(read_json(&p)["claudeAiOauth"]["refreshToken"], "CLI-R");
    }

    #[test]
    fn unparseable_expires_in_writes_expired_now() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        let http = FakeHttp::new(|| HttpReply::Status(200, r#"{"access_token":"NEW-A","refresh_token":"NEW-R","expires_in":"soon"}"#.into()));
        cycle(&p, &TokenFetcher::new("x"), &http, true, &mut Renewer::default());
        let v = read_json(&p);
        assert_eq!(v["claudeAiOauth"]["refreshToken"], "NEW-R");
        assert_eq!(v["claudeAiOauth"]["accessToken"], "NEW-A");
        assert_eq!(v["claudeAiOauth"]["expiresAt"], NOW_MS, "expired now: the next cycle renews with NEW-R");
    }

    #[test]
    fn http_401_triggers_one_renewal() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        // Not expired by the clock, but the server says 401.
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS + 60 * MIN)).unwrap();
        let http = FakeHttp::new(renewed);
        let fetcher = TokenFetcher::new("NEW-A");
        let mut st = Renewer::default();
        let t0 = Instant::now();
        let at = |st: &mut Renewer, f: &TokenFetcher, secs: u64| {
            poll_cycle(Some(&p), NOW_MS, t0 + Duration::from_secs(secs), f, &http, true, st, &good())
        };
        // The first 401 starts the 2-minute grace (Claude Code gets to fix it first).
        assert_eq!(at(&mut st, &fetcher, 0).status, ClaudeStatus::Expired);
        assert_eq!(at(&mut st, &fetcher, 119).status, ClaudeStatus::Expired);
        assert_eq!(http.calls(), 0);
        // After the grace: one renewal and one retry with the new token.
        assert_eq!(at(&mut st, &fetcher, 121).status, ClaudeStatus::Ok);
        assert_eq!(http.calls(), 1);
        assert_eq!(*fetcher.seen.lock().unwrap(), vec!["OLD-A", "OLD-A", "OLD-A", "NEW-A"]);
        // The new token is rejected too: an error to show, no second rotation of it.
        let never = TokenFetcher::new("never");
        for secs in [500, 590] {
            assert_eq!(at(&mut st, &never, secs).status, ClaudeStatus::Error);
        }
        assert_eq!(http.calls(), 1);
    }

#[test]
    fn failed_401_renewal_backs_off_and_clears_on_successful_poll() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        // Not expired by the clock; the usage endpoint says 401 and the renewal keeps failing.
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS + 60 * MIN)).unwrap();
        let http = FakeHttp::new(|| HttpReply::Network);
        let rejecting = TokenFetcher::new("never");
        let mut st = Renewer::default();
        let t0 = Instant::now();
        let at = |st: &mut Renewer, f: &TokenFetcher, secs: u64| {
            poll_cycle(Some(&p), NOW_MS, t0 + Duration::from_secs(secs), f, &http, true, st, &good())
        };
        let secs = |n: u64| t0 + Duration::from_secs(n);
        at(&mut st, &rejecting, 0); // the 401 starts the grace
        at(&mut st, &rejecting, 121); // grace over: renewal fails (1 of 1/5/30)
        assert_eq!(http.calls(), 1);
        assert!(!st.retry_due(secs(121 + 59)));
        assert!(st.retry_due(secs(121 + 60)), "due once, after the first minute");
        // The loop's forced poll consumes it: the renewal is tried again and fails (5 min step).
        at(&mut st, &rejecting, 181);
        assert_eq!(http.calls(), 2);
        let fetches = rejecting.seen.lock().unwrap().len();
        // Ticks in between do nothing: no retry is due, so no usage request on a tick.
        for tick in (211..481).step_by(30) {
            assert!(!st.retry_due(secs(tick)), "tick at {tick}s");
        }
        assert_eq!(rejecting.seen.lock().unwrap().len(), fetches);
        assert!(st.retry_due(secs(181 + 300)), "the 5 minute step");
        // A poll that succeeds clears all of it.
        let accepting = TokenFetcher::new("OLD-A");
        assert_eq!(at(&mut st, &accepting, 481).status, ClaudeStatus::Ok);
        assert!(st.last_failure.is_none() && st.retry_at.is_none() && st.unauthorized.is_none());
        for tick in (511..3000).step_by(30) {
            assert!(!st.retry_due(secs(tick)));
        }
        assert_eq!(http.calls(), 2, "a poll that succeeds needs no renewal");
    }

    #[test]
    fn a_401_on_just_written_token_does_not_rerotate() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        let http = FakeHttp::new(renewed);
        let never = TokenFetcher::new("never");
        let mut st = Renewer::default();
        let t0 = Instant::now();
        let at = |st: &mut Renewer, secs: u64| {
            poll_cycle(Some(&p), NOW_MS, t0 + Duration::from_secs(secs), &never, &http, true, st, &good())
        };
        // Expired: renewed at once; the new token is rejected right away.
        assert_eq!(at(&mut st, 0).status, ClaudeStatus::Error);
        assert_eq!(http.calls(), 1);
        for secs in [130, 300, 590] {
            assert_eq!(at(&mut st, secs).status, ClaudeStatus::Error, "{secs}s");
        }
        assert_eq!(http.calls(), 1, "never rotated again within 10 minutes");
        assert_eq!(read_json(&p)["claudeAiOauth"]["refreshToken"], "NEW-R");
    }

    #[test]
    fn a_401_on_adopted_token_does_not_rotate_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        let theirs = creds("CLI-A", Some("CLI-R"), NOW_MS + 60 * MIN);
        let (pp, tt) = (p.clone(), theirs.clone());
        let mut http = FakeHttp::new(renewed);
        http.before = Some(Box::new(move || std::fs::write(&pp, &tt).unwrap()));
        let never = TokenFetcher::new("never");
        let mut st = Renewer::default();
        let t0 = Instant::now();
        let at = |st: &mut Renewer, secs: u64| {
            poll_cycle(Some(&p), NOW_MS, t0 + Duration::from_secs(secs), &never, &http, true, st, &good())
        };
        assert_eq!(at(&mut st, 0).status, ClaudeStatus::Error, "adopted CLI-A, rejected");
        for secs in [130, 300, 590] {
            assert_eq!(at(&mut st, secs).status, ClaudeStatus::Error, "{secs}s");
        }
        assert_eq!(http.calls(), 1, "Claude Code's fresh token is never rotated by the dock");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), theirs);
    }

    #[test]
    fn at_most_one_401_renewal_per_access_token() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS + 60 * MIN)).unwrap();
        // The renewal "succeeds" but hands back the same access token again.
        let http = FakeHttp::new(|| {
            HttpReply::Status(200, r#"{"access_token":"OLD-A","refresh_token":"R2","expires_in":3600}"#.into())
        });
        let never = TokenFetcher::new("never");
        let mut st = Renewer::default();
        let t0 = Instant::now();
        let at = |st: &mut Renewer, secs: u64| {
            poll_cycle(Some(&p), NOW_MS, t0 + Duration::from_secs(secs), &never, &http, true, st, &good())
        };
        at(&mut st, 0);
        at(&mut st, 121);
        assert_eq!(http.calls(), 1);
        // Well past the 10 minute window and a new episode's grace: the same token isn't renewed again.
        for secs in [1000, 1200, 1400] {
            at(&mut st, secs);
        }
        assert_eq!(http.calls(), 1);
    }

    #[test]
    fn write_failure_warning_is_rate_limited() {
        let mins = |n: u64| Some(Duration::from_secs(60 * n));
        assert!(should_log_write_failure(1, None));
        assert!(!should_log_write_failure(2, mins(0)));
        assert!(!should_log_write_failure(11, mins(1)));
        assert!(should_log_write_failure(FAST_WRITE_RETRIES, mins(1)), "entering the slow phase");
        assert!(!should_log_write_failure(FAST_WRITE_RETRIES + 5, mins(10)));
        assert!(should_log_write_failure(FAST_WRITE_RETRIES + 70, mins(30)));
    }

    #[test]
    fn stop_makes_one_last_write_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        let squat = dir.path().join(".credentials.json.tilebar-tmp");
        std::fs::create_dir(&squat).unwrap();
        let mut st = Renewer::default();
        let t0 = Instant::now();
        assert_eq!(st.final_flush(&p, t0), None, "nothing waiting");
        poll_cycle(Some(&p), NOW_MS, t0, &TokenFetcher::new("x"), &FakeHttp::new(renewed), true, &mut st, &good());
        assert!(st.pending.is_some());
        assert_eq!(st.final_flush(&p, t0), Some(false), "still can't write");
        std::fs::remove_dir(&squat).unwrap();
        assert_eq!(st.final_flush(&p, t0), Some(true));
        assert_eq!(read_json(&p)["claudeAiOauth"]["refreshToken"], "NEW-R");
    }

    #[test]
    fn failed_renewal_shows_renew_failed_and_waits_out_the_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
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
    fn retry_is_due_on_the_tick_when_the_backoff_runs_out() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        let mut st = Renewer::default();
        let t0 = Instant::now();
        assert!(!st.retry_due(t0));
        poll_cycle(Some(&p), NOW_MS, t0, &TokenFetcher::new("x"), &FakeHttp::new(|| HttpReply::Network), true, &mut st, &good());
        assert!(!st.retry_due(t0 + Duration::from_secs(59)));
        assert!(st.retry_due(t0 + Duration::from_secs(60)), "1 minute, on a 30 s tick, not the 5 minute poll");
    }

    #[test]
    fn invalid_grant_stops_until_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        let http = FakeHttp::new(invalid_grant);
        let fetcher = TokenFetcher::new("x");
        let mut st = Renewer::default();
        assert_eq!(cycle(&p, &fetcher, &http, true, &mut st).status, ClaudeStatus::SignInAgain);
        assert_eq!(cycle(&p, &fetcher, &http, true, &mut st).status, ClaudeStatus::SignInAgain);
        assert_eq!(http.calls(), 1, "no second attempt");
        assert!(!st.retry_due(Instant::now() + Duration::from_secs(7200)));
        // The file changes on disk (a new sign-in, or Claude Code's own refresh): try again.
        assert!(st.observe(Some(SystemTime::now() + Duration::from_secs(5)), Instant::now()));
        assert_eq!(cycle(&p, &fetcher, &http, true, &mut st).status, ClaudeStatus::SignInAgain);
        assert_eq!(http.calls(), 2);
    }

    #[test]
    fn observe_reports_only_real_changes() {
        let mut st = Renewer::default();
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let now = Instant::now();
        assert!(!st.observe(Some(t), now), "first look is not a change");
        assert!(st.fresh_since.is_none());
        assert!(!st.observe(Some(t), now));
        assert!(st.observe(Some(t + Duration::from_secs(1)), now));
        assert_eq!(st.fresh_since, Some(now), "a change by someone else is adopted");
    }

    #[test]
    fn auto_renew_off_never_calls_token_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        let http = FakeHttp::new(unreachable_http);
        let t0 = Instant::now();
        // Expired, and a 401 on a not-yet-expired token (long after the grace): neither renews.
        for creds_text in [creds("A", Some("R"), EXPIRED), creds("A", Some("R"), NOW_MS + 60 * MIN)] {
            std::fs::write(&p, creds_text).unwrap();
            let mut st = Renewer::default();
            for secs in [0, 600] {
                let r = poll_cycle(Some(&p), NOW_MS, t0 + Duration::from_secs(secs), &TokenFetcher::new("never"), &http, false, &mut st, &good());
                assert_eq!(r.status, ClaudeStatus::Expired);
            }
        }
        assert_eq!(http.calls(), 0);
    }

    #[test]
    fn no_refresh_token_keeps_open_claude_code_message() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("A", None, EXPIRED)).unwrap();
        let http = FakeHttp::new(unreachable_http);
        let r = cycle(&p, &TokenFetcher::new("x"), &http, true, &mut Renewer::default());
        assert_eq!(r.status, ClaudeStatus::Expired);
        assert_eq!(http.calls(), 0);
    }

    /// A token endpoint whose first request blocks until `go`, after saying it is in flight.
    struct GatedHttp {
        calls: AtomicUsize,
        in_flight: Mutex<Option<mpsc::Sender<()>>>,
        go: Mutex<mpsc::Receiver<()>>,
    }
    impl TokenHttp for GatedHttp {
        fn post_json(&self, _url: &str, _body: &str) -> HttpReply {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = self.in_flight.lock().unwrap().take() {
                tx.send(()).unwrap();
                self.go.lock().unwrap().recv().unwrap();
            }
            renewed()
        }
    }

    // Final review m-1 (Task F M4): the widget removed and added back while a renewal is in
    // flight. The new poll thread must not renew again with the refresh token the old one spent.
    #[test]
    fn restart_mid_renewal_never_renews_twice() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        // One lock for the process, as `renewal_guard()` gives every poll thread.
        let guard = RenewalGuard::default();
        let (in_flight_tx, in_flight) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        let http = Arc::new(GatedHttp { calls: AtomicUsize::new(0), in_flight: Mutex::new(Some(in_flight_tx)), go: Mutex::new(go_rx) });
        // The old poll thread: its cycle sends the refresh request, then the service is stopped.
        let old = {
            let (p, http, guard) = (p.clone(), http.clone(), guard.clone());
            std::thread::spawn(move || {
                let mut r = Renewer { guard, ..Renewer::default() };
                let fetcher = TokenFetcher::new("NEW-A");
                let status = r.exclusive(|r| cycle(&p, &fetcher, &*http, true, r).status);
                r.exclusive(|r| r.final_flush(&p, Instant::now()));
                status
            })
        };
        in_flight.recv().unwrap();
        // The service starts again at once: a new poll thread with a fresh renewer runs its start
        // (crash recovery) and first cycle while the old request is still in flight.
        let new = {
            let (p, http, guard) = (p.clone(), http.clone(), guard.clone());
            std::thread::spawn(move || {
                let mut r = Renewer { guard, ..Renewer::default() };
                r.exclusive(|r| r.recover(&p, NOW_MS, Instant::now()));
                let fetcher = TokenFetcher::new("NEW-A");
                let status = r.exclusive(|r| cycle(&p, &fetcher, &*http, true, r).status);
                (status, fetcher.seen.into_inner().unwrap())
            })
        };
        // Give the new thread every chance to run ahead (it must wait instead), then let the
        // old request finish.
        std::thread::sleep(Duration::from_millis(200));
        go.send(()).unwrap();
        let old_status = old.join().unwrap();
        let (status, seen) = new.join().unwrap();
        assert_eq!(http.calls.load(Ordering::SeqCst), 1, "OLD-R is sent once");
        assert_eq!((old_status, status), (ClaudeStatus::Ok, ClaudeStatus::Ok));
        assert_eq!(seen, vec!["NEW-A"], "the new thread read what the old one wrote");
        assert_eq!(read_json(&p)["claudeAiOauth"]["refreshToken"], "NEW-R");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "no temp or backup left");
    }

    #[test]
    fn tokens_a_stopped_poll_thread_could_not_write_go_to_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        let squat = dir.path().join(".credentials.json.tilebar-tmp");
        std::fs::create_dir(&squat).unwrap();
        let guard = RenewalGuard::default();
        let http = FakeHttp::new(renewed);
        // The old thread renews, can't write, and stops; its final write fails too.
        let mut old = Renewer { guard: guard.clone(), ..Renewer::default() };
        old.exclusive(|r| cycle(&p, &TokenFetcher::new("x"), &http, true, r));
        assert_eq!(old.exclusive(|r| r.final_flush(&p, Instant::now())), Some(false));
        drop(old);
        // The widget comes back: the new thread writes the kept tokens, and renews nothing.
        std::fs::remove_dir(&squat).unwrap();
        let mut new = Renewer { guard, ..Renewer::default() };
        let r = new.exclusive(|r| cycle(&p, &TokenFetcher::new("NEW-A"), &http, true, r));
        assert_eq!(r.status, ClaudeStatus::Ok);
        assert_eq!(http.calls(), 1, "one refresh in all");
        assert_eq!(read_json(&p)["claudeAiOauth"]["refreshToken"], "NEW-R");
    }

    // Final review m-7: tokens a crash left in the temp (beside the retired sign-in) are written
    // at the next start, instead of deleted, and the retired refresh token is never sent.
    #[test]
    fn recovery_writes_tokens_a_crash_left_in_the_temp() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), EXPIRED)).unwrap();
        // Killed between writing the temp and the swap: the temp is the patched file.
        let ours = creds("NEW-A", Some("NEW-R"), NOW_MS + 3_600_000);
        std::fs::write(dir.path().join(".credentials.json.tilebar-tmp"), &ours).unwrap();
        let http = FakeHttp::new(unreachable_http);
        let mut st = Renewer::default();
        assert!(!st.recover(&p, NOW_MS, Instant::now()), "kept: retried until written");
        assert!(st.pending.is_some());
        let r = cycle(&p, &TokenFetcher::new("NEW-A"), &http, true, &mut st);
        assert_eq!(r.status, ClaudeStatus::Ok);
        assert_eq!(http.calls(), 0, "OLD-R, which the server retired, is never sent");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), ours);
        assert!(st.recover(&p, NOW_MS, Instant::now()), "tidy now");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn recovery_leaves_a_temp_alone_while_the_file_still_holds_a_live_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        // A 401-forced renewal crashed: the file's token hasn't expired by the clock yet.
        std::fs::write(&p, creds("OLD-A", Some("OLD-R"), NOW_MS + 10 * MIN)).unwrap();
        std::fs::write(dir.path().join(".credentials.json.tilebar-tmp"), creds("NEW-A", Some("NEW-R"), NOW_MS + 60 * MIN)).unwrap();
        let mut st = Renewer::default();
        assert!(!st.recover(&p, NOW_MS, Instant::now()));
        assert!(st.pending.is_none(), "not written over a live sign-in");
        assert!(dir.path().join(".credentials.json.tilebar-tmp").exists(), "nor deleted");
        // Once the file's token expires (a later tick), the kept tokens are written.
        assert!(!st.recover(&p, NOW_MS + 10 * MIN, Instant::now()));
        assert!(st.pending.is_some());
    }

    #[test]
    fn new_statuses_wire_format() {
        assert_eq!(serde_json::to_value(ClaudeStatus::RenewFailed).unwrap(), "renew_failed");
        assert_eq!(serde_json::to_value(ClaudeStatus::SignInAgain).unwrap(), "sign_in_again");
    }
}
