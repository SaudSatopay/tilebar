//! Writing a renewed sign-in back to Claude Code's credentials file.
//!
//! Two promises (spec 5.9, 6): only the three renewed values change, byte for byte everything else
//! stays; and the file is replaced atomically, never overwritten when someone else changed it
//! since we read it. Nothing here ever puts token text in an error or a log.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

/// A renewed sign-in. No `Debug` on purpose: the tokens must not end up in a log.
pub struct TokenSet {
    pub access_token: String,
    /// `None`: the server returned no new refresh token, the stored one stays.
    pub refresh_token: Option<String>,
    /// unix ms.
    pub expires_at_ms: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PatchError {
    /// Not JSON, or not shaped the way the scanner expects.
    Malformed,
    /// No `claudeAiOauth` object at the top level.
    NoOauthSection,
    /// A key that must be replaced isn't in `claudeAiOauth` (the key name, never a value).
    MissingField(&'static str),
}

impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PatchError::Malformed => f.write_str("credentials file is not in the expected shape"),
            PatchError::NoOauthSection => f.write_str("credentials file has no claudeAiOauth section"),
            PatchError::MissingField(k) => write!(f, "claudeAiOauth.{k} is missing"),
        }
    }
}

impl std::error::Error for PatchError {}

#[derive(Debug)]
pub enum WriteError {
    /// The file's bytes differ from what the renewal was based on: someone else changed it.
    Changed,
    /// An I/O step failed; carries the step and the OS error text, never file content.
    Io(String),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::Changed => f.write_str("credentials file changed since it was read"),
            WriteError::Io(s) => write!(f, "credentials write failed: {s}"),
        }
    }
}

impl std::error::Error for WriteError {}

// ---- a tiny JSON span scanner -------------------------------------------------------------

struct Scan<'a> {
    b: &'a [u8],
    i: usize,
}

type Span = std::ops::Range<usize>;

impl<'a> Scan<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> Result<(), PatchError> {
        self.ws();
        if self.b.get(self.i) == Some(&c) {
            self.i += 1;
            Ok(())
        } else {
            Err(PatchError::Malformed)
        }
    }

    /// Span of a string literal including quotes.
    fn string(&mut self) -> Result<Span, PatchError> {
        self.ws();
        let start = self.i;
        if self.b.get(self.i) != Some(&b'"') {
            return Err(PatchError::Malformed);
        }
        self.i += 1;
        while let Some(&c) = self.b.get(self.i) {
            match c {
                b'\\' => self.i += 2,
                b'"' => {
                    self.i += 1;
                    return Ok(start..self.i);
                }
                _ => self.i += 1,
            }
        }
        Err(PatchError::Malformed)
    }

    /// Skips any JSON value and returns its span.
    fn value(&mut self) -> Result<Span, PatchError> {
        self.ws();
        let start = self.i;
        match self.b.get(self.i) {
            Some(b'"') => {
                self.string()?;
            }
            Some(b'{') => {
                self.i += 1;
                self.ws();
                if self.b.get(self.i) == Some(&b'}') {
                    self.i += 1;
                } else {
                    loop {
                        self.string()?;
                        self.eat(b':')?;
                        self.value()?;
                        self.ws();
                        match self.b.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b'}') => {
                                self.i += 1;
                                break;
                            }
                            _ => return Err(PatchError::Malformed),
                        }
                    }
                }
            }
            Some(b'[') => {
                self.i += 1;
                self.ws();
                if self.b.get(self.i) == Some(&b']') {
                    self.i += 1;
                } else {
                    loop {
                        self.value()?;
                        self.ws();
                        match self.b.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b']') => {
                                self.i += 1;
                                break;
                            }
                            _ => return Err(PatchError::Malformed),
                        }
                    }
                }
            }
            Some(_) => {
                // number, true, false, null
                while self.i < self.b.len()
                    && !matches!(self.b[self.i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
                {
                    self.i += 1;
                }
                if self.i == start {
                    return Err(PatchError::Malformed);
                }
            }
            None => return Err(PatchError::Malformed),
        }
        Ok(start..self.i)
    }

    /// Walks the members of the object at the cursor, calling `f(key_span, value_span)`.
    fn members(&mut self, mut f: impl FnMut(&[u8], Span)) -> Result<(), PatchError> {
        self.eat(b'{')?;
        self.ws();
        if self.b.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(());
        }
        loop {
            let k = self.string()?;
            self.eat(b':')?;
            let v = self.value()?;
            f(&self.b[k.start + 1..k.end - 1], v);
            self.ws();
            match self.b.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(());
                }
                _ => return Err(PatchError::Malformed),
            }
        }
    }
}

/// Replaces `claudeAiOauth.accessToken`, `.refreshToken` (when `t` has one) and `.expiresAt` in
/// the original text, leaving every other byte as it was. Fails rather than guesses.
pub fn patch_credentials(original: &str, t: &TokenSet) -> Result<String, PatchError> {
    let mut oauth: Option<Span> = None;
    let mut s = Scan { b: original.as_bytes(), i: 0 };
    s.members(|k, v| {
        if k == b"claudeAiOauth" && oauth.is_none() {
            oauth = Some(v);
        }
    })?;
    let oauth = oauth.ok_or(PatchError::NoOauthSection)?;
    if original.as_bytes()[oauth.start] != b'{' {
        return Err(PatchError::NoOauthSection);
    }

    let (mut access, mut refresh, mut expires) = (None, None, None);
    let mut s = Scan { b: original.as_bytes(), i: oauth.start };
    s.members(|k, v| match k {
        b"accessToken" if access.is_none() => access = Some(v),
        b"refreshToken" if refresh.is_none() => refresh = Some(v),
        b"expiresAt" if expires.is_none() => expires = Some(v),
        _ => {}
    })?;

    let mut edits: Vec<(Span, String)> = vec![
        (access.ok_or(PatchError::MissingField("accessToken"))?, json_string(&t.access_token)),
        (expires.ok_or(PatchError::MissingField("expiresAt"))?, t.expires_at_ms.to_string()),
    ];
    if let Some(r) = &t.refresh_token {
        edits.push((refresh.ok_or(PatchError::MissingField("refreshToken"))?, json_string(r)));
    }
    edits.sort_by_key(|(sp, _)| std::cmp::Reverse(sp.start));

    let mut out = original.to_string();
    for (sp, text) in edits {
        out.replace_range(sp, &text);
    }
    // The result must still be JSON; if our edit broke it, refuse.
    serde_json::from_str::<serde_json::Value>(&out).map_err(|_| PatchError::Malformed)?;
    Ok(out)
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).expect("a string always serializes")
}

// ---- atomic write -------------------------------------------------------------------------

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".tilebar-tmp");
    path.with_file_name(name)
}

/// Replaces `path` with `new_text` only if its current bytes still equal `based_on`.
///
/// Writes a temp file beside it, flushes, then swaps it in atomically (`ReplaceFileW`, which keeps
/// the old file's ACL, falling back to `MoveFileExW`). The temp file is removed on any error.
/// A last-instant change between the re-read and the swap can't be excluded by any API; the
/// window is a few milliseconds.
pub fn write_if_unchanged(path: &Path, based_on: &[u8], new_text: &str) -> Result<(), WriteError> {
    let current = std::fs::read(path).map_err(|e| WriteError::Io(format!("re-read: {}", e.kind())))?;
    if current != based_on {
        return Err(WriteError::Changed);
    }
    let tmp = temp_path(path);
    let result = write_temp(&tmp, new_text).and_then(|()| replace(path, &tmp));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_temp(tmp: &Path, text: &str) -> Result<(), WriteError> {
    let io = |step: &str, e: std::io::Error| WriteError::Io(format!("{step}: {}", e.kind()));
    let mut f = std::fs::File::create(tmp).map_err(|e| io("create temp", e))?;
    f.write_all(text.as_bytes()).map_err(|e| io("write temp", e))?;
    f.sync_all().map_err(|e| io("flush temp", e))
}

#[cfg(windows)]
fn replace(path: &Path, tmp: &Path) -> Result<(), WriteError> {
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, REPLACE_FILE_FLAGS, ReplaceFileW,
    };
    use windows::core::HSTRING;
    let (dst, src) = (HSTRING::from(path.as_os_str()), HSTRING::from(tmp.as_os_str()));
    // SAFETY: both arguments are valid NUL-terminated wide strings that outlive the calls.
    unsafe {
        if ReplaceFileW(&dst, &src, None, REPLACE_FILE_FLAGS(0), None, None).is_ok() {
            return Ok(());
        }
        MoveFileExW(&src, &dst, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
            .map_err(|e| WriteError::Io(format!("replace: os error {}", e.code().0)))
    }
}

#[cfg(not(windows))]
fn replace(path: &Path, tmp: &Path) -> Result<(), WriteError> {
    std::fs::rename(tmp, path).map_err(|e| WriteError::Io(format!("replace: {}", e.kind())))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGINAL: &str = "{ \"mcpOAuth\" : {\"x\":{\"accessToken\":\"MCP-KEEP\",\"expiresAt\":1}},\n  \"claudeAiOauth\":{\"scopes\":[\"a\",\"b\"],  \"expiresAt\" :  1000,\n\t\"refreshToken\":\"old-r\",\"accessToken\":\"old-a\", \"rateLimitTier\":\"t\"},\n  \"other\":[1,2,{\"accessToken\":\"nope\"}] }\n";

    fn set(refresh: Option<&str>) -> TokenSet {
        TokenSet { access_token: "new-a".into(), refresh_token: refresh.map(Into::into), expires_at_ms: 99_000 }
    }

    /// Splits `s` into the chunks that surround `spans` (the parts that must be identical).
    fn outside(s: &str, spans: &[&str]) -> String {
        let mut r = s.to_string();
        for sp in spans {
            r = r.replacen(sp, "\u{0}", 1);
        }
        r
    }

    #[test]
    fn patch_changes_only_three_values() {
        let out = patch_credentials(ORIGINAL, &set(Some("new-r"))).unwrap();
        assert_eq!(
            outside(ORIGINAL, &["\"old-a\"", "\"old-r\"", "1000"]),
            outside(&out, &["\"new-a\"", "\"new-r\"", "99000"]),
        );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["claudeAiOauth"]["accessToken"], "new-a");
        assert_eq!(v["claudeAiOauth"]["refreshToken"], "new-r");
        assert_eq!(v["claudeAiOauth"]["expiresAt"], 99_000);
        assert_eq!(v["mcpOAuth"]["x"]["accessToken"], "MCP-KEEP");
        assert_eq!(v["other"][2]["accessToken"], "nope");
    }

    #[test]
    fn patch_keeps_refresh_token_when_none_returned() {
        let out = patch_credentials(ORIGINAL, &set(None)).unwrap();
        assert_eq!(outside(ORIGINAL, &["\"old-a\"", "1000"]), outside(&out, &["\"new-a\"", "99000"]));
        assert!(out.contains("\"old-r\""));
    }

    #[test]
    fn patch_escapes_special_characters() {
        let t = TokenSet { access_token: "a\"b\\c".into(), refresh_token: None, expires_at_ms: 5 };
        let out = patch_credentials(ORIGINAL, &t).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["claudeAiOauth"]["accessToken"], "a\"b\\c");
    }

    #[test]
    #[allow(non_snake_case)]
    fn patch_missing_claudeAiOauth_is_error() {
        assert_eq!(patch_credentials(r#"{"mcpOAuth":{}}"#, &set(None)), Err(PatchError::NoOauthSection));
        assert_eq!(patch_credentials(r#"{"claudeAiOauth":null}"#, &set(None)), Err(PatchError::NoOauthSection));
        assert_eq!(patch_credentials("not json", &set(None)), Err(PatchError::Malformed));
        assert_eq!(
            patch_credentials(r#"{"claudeAiOauth":{"accessToken":"a"}}"#, &set(None)),
            Err(PatchError::MissingField("expiresAt"))
        );
    }

    #[test]
    fn errors_never_contain_tokens() {
        let secret_file = r#"{"claudeAiOauth":{"accessToken":"SECRET","refreshToken":"SECRET"#; // truncated
        let t = TokenSet { access_token: "SECRET".into(), refresh_token: Some("SECRET".into()), expires_at_ms: 1 };
        let mut texts: Vec<String> = Vec::new();
        for e in [
            patch_credentials(secret_file, &t).unwrap_err(),
            patch_credentials(r#"{"SECRET":1}"#, &t).unwrap_err(),
            patch_credentials(r#"{"claudeAiOauth":{"accessToken":"SECRET"}}"#, &t).unwrap_err(),
            PatchError::MissingField("refreshToken"),
        ] {
            texts.push(format!("{e} {e:?}"));
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("SECRET-dir-free.json");
        std::fs::write(&p, "SECRET").unwrap();
        for e in [
            write_if_unchanged(&p, b"other", "SECRET").unwrap_err(),
            write_if_unchanged(&dir.path().join("missing.json"), b"SECRET", "SECRET").unwrap_err(),
            WriteError::Io("x".into()),
        ] {
            texts.push(format!("{e} {e:?}"));
        }
        for s in texts {
            assert!(!s.contains("SECRET"), "{s}");
        }
    }

    #[test]
    fn write_aborts_when_file_changed_since_read() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, "newer by claude code").unwrap();
        let r = write_if_unchanged(&p, b"what we based on", "ours");
        assert!(matches!(r, Err(WriteError::Changed)));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "newer by claude code");
        assert!(!temp_path(&p).exists());
    }

    #[test]
    fn write_replaces_atomically_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, "old").unwrap();
        write_if_unchanged(&p, b"old", "new text").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new text");
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1, "{names:?}");
    }

    #[test]
    fn write_failure_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, "old").unwrap();
        // A directory squatting on the temp name makes the temp file impossible to create.
        std::fs::create_dir(temp_path(&p)).unwrap();
        let r = write_if_unchanged(&p, b"old", "new");
        assert!(matches!(r, Err(WriteError::Io(_))));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "old");
    }

    #[test]
    fn replace_failure_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, "old").unwrap();
        let tmp = temp_path(&p);
        // The target's folder doesn't exist, so the swap step fails.
        std::fs::write(&tmp, "x").unwrap();
        let bad = dir.path().join("no-such-dir").join(".credentials.json");
        assert!(replace(&bad, &tmp).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "old");
    }
}
