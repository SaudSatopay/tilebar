//! The OAuth token endpoint Claude Code itself uses to renew a sign-in.
//!
//! Read from the installed Claude Code, not from memory (spec 5.9):
//! `%APPDATA%\npm\node_modules\@anthropic-ai\claude-code\node_modules\
//! @anthropic-ai\claude-code-win32-x64\claude.exe`, npm package `@anthropic-ai/claude-code`
//! version 2.1.325 (a native binary; found by searching its embedded JavaScript for
//! `TOKEN_URL` and `grant_type:"refresh_token"`).
//!
//! What that binary does on a refresh:
//! - `POST` to the production `TOKEN_URL`, header `Content-Type: application/json`;
//! - JSON body `{"grant_type":"refresh_token","refresh_token":..,"client_id":CLIENT_ID,
//!   "scope":"<space-separated scopes>"}` (it sends its own default scope list; the dock sends
//!   the scopes already stored in the credentials file, so it never asks for more);
//! - success is HTTP 200 with `access_token`, `refresh_token` (the old one stays if absent),
//!   `expires_in` (seconds) and `scope`.
//!
//! The binary also holds a second, local-development client id and URL set (selected by an
//! environment switch); those are not used here.

/// Claude Code's production OAuth token endpoint.
pub const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";

/// Claude Code's production OAuth client id (public, not a secret).
pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

use std::fmt;
use std::time::{Duration, Instant};

use super::writeback::TokenSet;

/// One reply from the token endpoint. The body is only ever parsed, never logged.
pub enum HttpReply {
    Status(u16, String),
    /// No reply: DNS, connect, TLS or timeout.
    Network,
}

/// The one HTTP call renewal makes, behind a trait so tests never touch the network.
pub trait TokenHttp: Send + Sync {
    /// `POST url` with `Content-Type: application/json`.
    fn post_json(&self, url: &str, body: &str) -> HttpReply;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshError {
    Network,
    Server(u16),
    /// The refresh token is expired or revoked: only a new sign-in helps.
    InvalidGrant,
    Unparseable,
}

impl fmt::Display for RefreshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RefreshError::Network => f.write_str("no reply from the token endpoint"),
            RefreshError::Server(c) => write!(f, "token endpoint answered HTTP {c}"),
            RefreshError::InvalidGrant => f.write_str("the refresh token was rejected (invalid_grant)"),
            RefreshError::Unparseable => f.write_str("the token endpoint's reply was not understood"),
        }
    }
}

impl std::error::Error for RefreshError {}

/// Renews with the refresh-token grant, as Claude Code does (see the module comment).
#[cfg_attr(not(test), allow(dead_code))]
pub fn refresh(http: &dyn TokenHttp, refresh_token: &str, now_ms: i64) -> Result<TokenSet, RefreshError> {
    refresh_scoped(http, refresh_token, None, now_ms)
}

/// [`refresh`] with the already-granted scopes (space-separated) sent back, as Claude Code does.
pub fn refresh_scoped(
    http: &dyn TokenHttp,
    refresh_token: &str,
    scope: Option<&str>,
    now_ms: i64,
) -> Result<TokenSet, RefreshError> {
    let mut body = serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLIENT_ID,
    });
    if let Some(sc) = scope {
        body["scope"] = sc.into();
    }
    match http.post_json(TOKEN_URL, &body.to_string()) {
        HttpReply::Network => Err(RefreshError::Network),
        HttpReply::Status(200, text) => parse_tokens(&text, now_ms),
        HttpReply::Status(code, text) => {
            let invalid = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .is_some_and(|v| v["error"] == "invalid_grant");
            Err(if invalid { RefreshError::InvalidGrant } else { RefreshError::Server(code) })
        }
    }
}

fn parse_tokens(text: &str, now_ms: i64) -> Result<TokenSet, RefreshError> {
    let v: serde_json::Value = serde_json::from_str(text).map_err(|_| RefreshError::Unparseable)?;
    let access_token = v["access_token"].as_str().filter(|t| !t.is_empty()).ok_or(RefreshError::Unparseable)?;
    let refresh_token = v["refresh_token"].as_str().filter(|t| !t.is_empty()).map(str::to_string);
    // The server has already rotated the refresh token, so a reply with tokens is never thrown
    // away over its expiry: without a usable `expires_in` the token is written as expired now, and
    // the next cycle renews again with the new refresh token.
    let expires_at_ms = match v["expires_in"].as_i64().filter(|n| *n > 0) {
        Some(secs) => now_ms.saturating_add(secs.saturating_mul(1000)),
        None => now_ms,
    };
    Ok(TokenSet { access_token: access_token.to_string(), refresh_token, expires_at_ms })
}

/// The real endpoint.
pub struct HttpTokenClient;

impl TokenHttp for HttpTokenClient {
    fn post_json(&self, url: &str, body: &str) -> HttpReply {
        // No redirects: the refresh token must only ever go to the token endpoint.
        let Ok(client) = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        else {
            return HttpReply::Network;
        };
        let resp = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("User-Agent", "Tilebar")
            .body(body.to_string())
            .send();
        match resp {
            Ok(r) => {
                let code = r.status().as_u16();
                match r.text() {
                    Ok(t) => HttpReply::Status(code, t),
                    Err(_) => HttpReply::Status(code, String::new()),
                }
            }
            Err(_) => HttpReply::Network,
        }
    }
}

/// Retry timing after a failed renewal. Pure: the caller supplies the clock.
///
/// Delays are 1 min, 5 min, then 30 min (and stay at 30). After `InvalidGrant` there is no next
/// attempt until [`RenewBackoff::file_changed`] (the credentials file was replaced, so a new
/// refresh token may be there).
#[derive(Default)]
pub struct RenewBackoff {
    failures: u32,
    blocked: bool,
}

const DELAYS: [Duration; 3] = [Duration::from_secs(60), Duration::from_secs(300), Duration::from_secs(1800)];

impl RenewBackoff {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a failure at `now` and returns when to try again; `None` means don't.
    pub fn next_attempt(&mut self, now: Instant, last_error: RefreshError) -> Option<Instant> {
        if last_error == RefreshError::InvalidGrant {
            self.blocked = true;
        }
        if self.blocked {
            return None;
        }
        let delay = DELAYS[(self.failures as usize).min(DELAYS.len() - 1)];
        self.failures = self.failures.saturating_add(1);
        Some(now + delay)
    }

    /// A renewal worked: forget the failures.
    pub fn succeeded(&mut self) {
        self.failures = 0;
        self.blocked = false;
    }

    /// The credentials file changed on disk: start over.
    pub fn file_changed(&mut self) {
        self.succeeded();
    }

    pub fn is_blocked(&self) -> bool {
        self.blocked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_look_right() {
        assert!(TOKEN_URL.starts_with("https://") && TOKEN_URL.ends_with("/v1/oauth/token"));
        assert_eq!(CLIENT_ID.len(), 36);
    }

    struct Fake(std::sync::Mutex<Vec<(String, String)>>, fn() -> HttpReply);
    impl Fake {
        fn new(f: fn() -> HttpReply) -> Self {
            Fake(Default::default(), f)
        }
    }
    impl TokenHttp for Fake {
        fn post_json(&self, url: &str, body: &str) -> HttpReply {
            self.0.lock().unwrap().push((url.into(), body.into()));
            (self.1)()
        }
    }

    fn ok() -> HttpReply {
        HttpReply::Status(200, r#"{"access_token":"A2","refresh_token":"R2","expires_in":3600,"scope":"x"}"#.into())
    }

    #[test]
    fn request_has_the_shape_claude_code_sends() {
        let f = Fake::new(ok);
        let t = refresh_scoped(&f, "R1", Some("a b"), 1_000).unwrap();
        let calls = f.0.lock().unwrap();
        assert_eq!(calls[0].0, TOKEN_URL);
        let b: serde_json::Value = serde_json::from_str(&calls[0].1).unwrap();
        assert_eq!(b["grant_type"], "refresh_token");
        assert_eq!(b["refresh_token"], "R1");
        assert_eq!(b["client_id"], CLIENT_ID);
        assert_eq!(b["scope"], "a b");
        assert_eq!((t.access_token.as_str(), t.refresh_token.as_deref(), t.expires_at_ms), ("A2", Some("R2"), 3_601_000));
    }

    #[test]
    fn replies_map_to_errors() {
        assert_eq!(refresh(&Fake::new(|| HttpReply::Network), "r", 0).err(), Some(RefreshError::Network));
        assert_eq!(refresh(&Fake::new(|| HttpReply::Status(503, String::new())), "r", 0).err(), Some(RefreshError::Server(503)));
        assert_eq!(
            refresh(&Fake::new(|| HttpReply::Status(400, r#"{"error":"invalid_grant"}"#.into())), "r", 0).err(),
            Some(RefreshError::InvalidGrant)
        );
        assert_eq!(
            refresh(&Fake::new(|| HttpReply::Status(400, r#"{"error":"other"}"#.into())), "r", 0).err(),
            Some(RefreshError::Server(400))
        );
        assert_eq!(refresh(&Fake::new(|| HttpReply::Status(200, "{}".into())), "r", 0).err(), Some(RefreshError::Unparseable));
        assert_eq!(refresh(&Fake::new(|| HttpReply::Status(200, "nope".into())), "r", 0).err(), Some(RefreshError::Unparseable));
    }

    #[test]
    fn unparseable_expires_in_is_written_as_expired_now() {
        let replies: [fn() -> HttpReply; 3] = [
            || HttpReply::Status(200, r#"{"access_token":"A","refresh_token":"R"}"#.into()),
            || HttpReply::Status(200, r#"{"access_token":"A","refresh_token":"R","expires_in":"soon"}"#.into()),
            || HttpReply::Status(200, r#"{"access_token":"A","refresh_token":"R","expires_in":-5}"#.into()),
        ];
        for reply in replies {
            let t = refresh(&Fake::new(reply), "old", 777).unwrap();
            assert_eq!((t.access_token.as_str(), t.refresh_token.as_deref(), t.expires_at_ms), ("A", Some("R"), 777));
        }
        // No access token at all is still unusable.
        let f = Fake::new(|| HttpReply::Status(200, r#"{"refresh_token":"R","expires_in":5}"#.into()));
        assert_eq!(refresh(&f, "old", 0).err(), Some(RefreshError::Unparseable));
    }

    #[test]
    fn a_reply_without_a_new_refresh_token_keeps_none() {
        let f = Fake::new(|| HttpReply::Status(200, r#"{"access_token":"A","expires_in":10}"#.into()));
        assert!(refresh(&f, "r", 0).unwrap().refresh_token.is_none());
    }

    #[test]
    fn backoff_1_5_30_minutes() {
        let mut b = RenewBackoff::new();
        let t0 = Instant::now();
        let m = |n: u64| Duration::from_secs(60 * n);
        assert_eq!(b.next_attempt(t0, RefreshError::Network), Some(t0 + m(1)));
        assert_eq!(b.next_attempt(t0, RefreshError::Server(500)), Some(t0 + m(5)));
        assert_eq!(b.next_attempt(t0, RefreshError::Network), Some(t0 + m(30)));
        assert_eq!(b.next_attempt(t0, RefreshError::Network), Some(t0 + m(30)));
        b.succeeded();
        assert_eq!(b.next_attempt(t0, RefreshError::Network), Some(t0 + m(1)));
    }

    #[test]
    fn invalid_grant_stops_until_file_changes() {
        let mut b = RenewBackoff::new();
        let t0 = Instant::now();
        assert_eq!(b.next_attempt(t0, RefreshError::InvalidGrant), None);
        assert!(b.is_blocked());
        assert_eq!(b.next_attempt(t0, RefreshError::Network), None, "still blocked for other errors");
        b.file_changed();
        assert!(!b.is_blocked());
        assert_eq!(b.next_attempt(t0, RefreshError::Network), Some(t0 + Duration::from_secs(60)));
    }
}
