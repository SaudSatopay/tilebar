//! Claude Code's sign-in state, read-only. The file is never written and the token is never
//! refreshed or logged here.

use std::path::PathBuf;

/// What the credentials file says. No `Debug` on purpose: the token must not end up in a log.
pub enum CredStatus {
    /// Valid access token.
    Ok(String),
    /// No file, or no usable token in it.
    SignedOut,
    /// A token whose `expiresAt` has passed. Claude Code refreshes it the next time it runs.
    Expired,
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
        Some(expires_at) if expires_at <= now_ms => CredStatus::Expired,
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
