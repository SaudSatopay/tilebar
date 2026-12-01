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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_look_right() {
        assert!(TOKEN_URL.starts_with("https://") && TOKEN_URL.ends_with("/v1/oauth/token"));
        assert_eq!(CLIENT_ID.len(), 36);
    }
}
