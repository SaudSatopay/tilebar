//! Claude Code's sign-in state, read-only. This module never writes the file (renewal and the
//! write-back live in `oauth` / `writeback` / `mod`) and never logs a token.

use std::path::PathBuf;

/// What the credentials file says. No `Debug` on purpose: the token must not end up in a log.
pub enum CredStatus {
    /// Valid access token.
    Ok(String),
    /// No file, or no usable token in it.
    SignedOut,
    /// A token whose `expiresAt` has passed and no refresh token to renew it with. Claude Code
    /// refreshes it the next time it runs.
    Expired,
    /// Expired, but a refresh token is present: the dock may renew it.
    ExpiredRenewable(Renewable),
}

/// What a renewal needs from the file. No `Debug`: it holds the refresh token.
pub struct Renewable {
    pub refresh_token: String,
    /// The scopes already granted (space-separated), sent back unchanged as Claude Code does.
    pub scope: Option<String>,
}

/// How long before `expiresAt` a renewal is already due.
pub const RENEW_EARLY_MS: i64 = 5 * 60_000;

/// The refresh token (and scopes) when the access token has expired or expires within
/// [`RENEW_EARLY_MS`]. `None`: nothing to renew, or nothing to renew with.
pub fn renewal_due(json: &str, now_ms: i64) -> Option<Renewable> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let oauth = &v["claudeAiOauth"];
    oauth["accessToken"].as_str().filter(|t| !t.is_empty())?;
    let expires_at = oauth["expiresAt"].as_i64()?;
    if expires_at > now_ms + RENEW_EARLY_MS {
        return None;
    }
    renewable(oauth)
}

/// The refresh token (and scopes) whatever the expiry: for a 401, which says the token is bad.
pub fn renewable_in(json: &str) -> Option<Renewable> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    renewable(&v["claudeAiOauth"])
}

fn renewable(oauth: &serde_json::Value) -> Option<Renewable> {
    let refresh_token = oauth["refreshToken"].as_str().filter(|t| !t.is_empty())?.to_string();
    let scope = oauth["scopes"].as_array().map(|a| a.iter().filter_map(|s| s.as_str()).collect::<Vec<_>>().join(" "));
    Some(Renewable { refresh_token, scope: scope.filter(|s| !s.is_empty()) })
}

/// Reads `claudeAiOauth.accessToken` / `claudeAiOauth.expiresAt` (unix ms) from the file's text
/// (`None` when the file doesn't exist).
pub fn read_credentials(json: Option<&str>, now_ms: i64) -> CredStatus {
    let Some(json) = json else { return CredStatus::SignedOut };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return CredStatus::SignedOut };
    let oauth = &v["claudeAiOauth"];
    let token = match oauth["accessToken"].as_str() {
        Some(t) if !t.is_empty() => t,
        _ => return CredStatus::SignedOut,
    };
    match oauth["expiresAt"].as_i64() {
        Some(expires_at) if expires_at <= now_ms => match renewable(oauth) {
            Some(r) => CredStatus::ExpiredRenewable(r),
            None => CredStatus::Expired,
        },
        _ => CredStatus::Ok(token.to_string()),
    }
}

/// `%USERPROFILE%\.claude\.credentials.json`.
pub fn credentials_path() -> Option<PathBuf> {
    Some(claude_dir()?.join(".credentials.json"))
}

/// `%USERPROFILE%\.claude`.
pub fn claude_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("USERPROFILE")?).join(".claude"))
}

/// The file's text, or `None` if it can't be read. Read-only.
pub fn read_credentials_file() -> Option<String> {
    std::fs::read_to_string(credentials_path()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_signed_out() {
        assert!(matches!(read_credentials(None, 0), CredStatus::SignedOut));
    }

    #[test]
    fn expired_token_reports_expired() {
        let j = r#"{"claudeAiOauth":{"accessToken":"t","expiresAt":1000}}"#;
        assert!(matches!(read_credentials(Some(j), 2000), CredStatus::Expired));
    }

    #[test]
    fn expired_with_a_refresh_token_is_renewable() {
        let j = r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"r","expiresAt":1000,"scopes":["a","b"]}}"#;
        match read_credentials(Some(j), 2000) {
            CredStatus::ExpiredRenewable(r) => assert_eq!((r.refresh_token.as_str(), r.scope.as_deref()), ("r", Some("a b"))),
            _ => panic!("expected ExpiredRenewable"),
        }
        let empty = r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"","expiresAt":1000}}"#;
        assert!(matches!(read_credentials(Some(empty), 2000), CredStatus::Expired));
    }

    #[test]
    fn renewal_is_due_five_minutes_early() {
        let j = |exp: i64| format!(r#"{{"claudeAiOauth":{{"accessToken":"t","refreshToken":"r","expiresAt":{exp}}}}}"#);
        let now = 1_000_000;
        assert!(renewal_due(&j(now + RENEW_EARLY_MS + 1), now).is_none());
        assert!(renewal_due(&j(now + RENEW_EARLY_MS), now).is_some());
        assert!(renewal_due(&j(now - 1), now).is_some());
        let no_refresh = format!(r#"{{"claudeAiOauth":{{"accessToken":"t","expiresAt":{now}}}}}"#);
        assert!(renewal_due(&no_refresh, now).is_none());
    }

    #[test]
    fn valid_token_is_returned() {
        let j = r#"{"claudeAiOauth":{"accessToken":"tok","expiresAt":5000}}"#;
        match read_credentials(Some(j), 2000) {
            CredStatus::Ok(t) => assert_eq!(t, "tok"),
            _ => panic!("expected Ok"),
        }
    }

    #[test]
    fn token_without_expiry_is_usable() {
        let j = r#"{"claudeAiOauth":{"accessToken":"tok"}}"#;
        assert!(matches!(read_credentials(Some(j), 2000), CredStatus::Ok(_)));
    }

    #[test]
    fn garbage_or_missing_token_is_signed_out() {
        for j in ["not json", "{}", r#"{"claudeAiOauth":{}}"#, r#"{"claudeAiOauth":{"accessToken":""}}"#] {
            assert!(matches!(read_credentials(Some(j), 0), CredStatus::SignedOut), "{j}");
        }
    }
}
