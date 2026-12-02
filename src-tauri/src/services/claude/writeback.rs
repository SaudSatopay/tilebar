//! Writing a renewed sign-in back to Claude Code's credentials file.
//!
//! Promises (spec 5.9, 6): only the three renewed values change, byte for byte everything else
//! stays; the file is replaced atomically; a newer successful refresh by someone else (a different,
//! non-empty refresh token in the file) is never overwritten; and the original is never lost, not
//! even when the replace fails half-way. Nothing here puts token text in an error or a log.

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
    /// The file now holds a different, non-empty refresh token than the one we sent: someone
    /// else's refresh succeeded, so theirs wins.
    Superseded,
    /// The patch no longer applies to the file as it is now.
    Patch(PatchError),
    /// An I/O step failed; carries the step and the OS error text, never file content.
    Io(String),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::Superseded => f.write_str("credentials file holds a newer sign-in"),
            WriteError::Patch(e) => write!(f, "credentials file can't be patched: {e}"),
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
    // A hand-edited file with a repeated key would be read by JSON.parse and serde_json from the
    // last copy, but this scanner edits the first: refuse rather than edit a shadowed copy.
    let mut dup = false;
    let mut oauth: Option<Span> = None;
    let mut s = Scan { b: original.as_bytes(), i: 0 };
    s.members(|k, v| {
        if k == b"claudeAiOauth" {
            dup |= oauth.is_some();
            oauth.get_or_insert(v);
        }
    })?;
    let oauth = oauth.ok_or(PatchError::NoOauthSection)?;
    if original.as_bytes()[oauth.start] != b'{' {
        return Err(PatchError::NoOauthSection);
    }

    let (mut access, mut refresh, mut expires) = (None, None, None);
    let mut s = Scan { b: original.as_bytes(), i: oauth.start };
    s.members(|k, v| {
        let slot = match k {
            b"accessToken" => &mut access,
            b"refreshToken" => &mut refresh,
            b"expiresAt" => &mut expires,
            _ => return,
        };
        dup |= slot.is_some();
        slot.get_or_insert(v);
    })?;
    if dup {
        return Err(PatchError::Malformed);
    }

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
    // The result must parse and read back as exactly what we meant to write.
    let v: serde_json::Value = serde_json::from_str(&out).map_err(|_| PatchError::Malformed)?;
    let o = &v["claudeAiOauth"];
    let ok = o["accessToken"].as_str() == Some(t.access_token.as_str())
        && o["expiresAt"].as_i64() == Some(t.expires_at_ms)
        && t.refresh_token.as_deref().is_none_or(|r| o["refreshToken"].as_str() == Some(r));
    if !ok {
        return Err(PatchError::Malformed);
    }
    Ok(out)
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).expect("a string always serializes")
}

// ---- safe write ---------------------------------------------------------------------------

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(suffix);
    path.with_file_name(name)
}

fn temp_path(path: &Path) -> PathBuf {
    sibling(path, ".tilebar-tmp")
}

/// Where `ReplaceFileW` parks the old file while swapping. It holds old tokens: removed once the
/// swap is done.
fn backup_path(path: &Path) -> PathBuf {
    sibling(path, ".tilebar-bak")
}

/// The file's `claudeAiOauth.refreshToken`, when there is a non-empty one.
fn current_refresh_token(text: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    v["claudeAiOauth"]["refreshToken"].as_str().filter(|r| !r.is_empty()).map(str::to_string)
}

/// Writes `t` into the credentials file unless someone else's refresh got there first.
///
/// Re-reads the file; if its refresh token is a different, non-empty value than `sent_refresh_token`
/// (the one the request used), returns [`WriteError::Superseded`] and touches nothing. Otherwise
/// (same token, or blanked by Claude Code losing a race) patches the file *as just re-read*, so
/// unrelated changes made meanwhile are kept, writes a temp file beside it, flushes, re-reads once
/// more (starting over if the file moved during the flush) and swaps it in. A file that already
/// holds `t`'s refresh token counts as written.
pub fn write_unless_superseded(path: &Path, sent_refresh_token: &str, t: &TokenSet) -> Result<(), WriteError> {
    let io = |step: &str, e: std::io::Error| WriteError::Io(format!("{step}: {}", e.kind()));
    apply_cleanup(path);
    let tmp = temp_path(path);
    for _ in 0..3 {
        let cur = std::fs::read(path).map_err(|e| io("re-read", e))?;
        let text = String::from_utf8(cur.clone()).map_err(|_| WriteError::Patch(PatchError::Malformed))?;
        if let Some(theirs) = current_refresh_token(&text) {
            if t.refresh_token.as_deref() == Some(theirs.as_str()) {
                return Ok(());
            }
            if theirs != sent_refresh_token {
                return Err(WriteError::Superseded);
            }
        }
        // A blanked file and a reply without a new refresh token: the sent one is still the only
        // good one, never write an empty one.
        let keep_sent = current_refresh_token(&text).is_none() && t.refresh_token.is_none();
        let patched = if keep_sent {
            let with_sent = TokenSet {
                access_token: t.access_token.clone(),
                refresh_token: Some(sent_refresh_token.to_string()),
                expires_at_ms: t.expires_at_ms,
            };
            patch_credentials(&text, &with_sent)
        } else {
            patch_credentials(&text, t)
        }
        .map_err(WriteError::Patch)?;
        if let Err(e) = write_temp(&tmp, &patched) {
            apply_cleanup(path);
            return Err(e);
        }
        if std::fs::read(path).ok().as_deref() != Some(cur.as_slice()) {
            apply_cleanup(path);
            continue;
        }
        let r = replace(path, &tmp);
        apply_cleanup(path);
        return r;
    }
    Err(WriteError::Io("the file kept changing".into()))
}

fn write_temp(tmp: &Path, text: &str) -> Result<(), WriteError> {
    let io = |step: &str, e: std::io::Error| WriteError::Io(format!("{step}: {}", e.kind()));
    let mut f = std::fs::File::create(tmp).map_err(|e| io("create temp", e))?;
    f.write_all(text.as_bytes()).map_err(|e| io("write temp", e))?;
    f.sync_all().map_err(|e| io("flush temp", e))
}

/// What to do about the temp and backup files, given what exists.
#[derive(Debug, PartialEq, Eq)]
enum Cleanup {
    /// The credentials file is there (or nothing could restore it): the temp and backup are
    /// leftovers holding tokens.
    DeleteLeftovers,
    /// The credentials file is gone mid-swap and the temp is complete: move it in.
    RestoreTemp,
    /// Gone mid-swap and the temp is unusable: move the old file (the backup) back.
    RestoreBackup,
}

/// The credentials file is only ever restored from a *backup*: that is the one state the dock's own
/// interrupted swap leaves. A missing file with no backup was deleted by someone else (a logout),
/// so it stays deleted. A temp is installed only if it is complete (valid JSON with a
/// `claudeAiOauth` object), never a half-written one; the temp is deleted only while the
/// credentials file exists or a backup can stand in for it.
fn cleanup_plan(original_exists: bool, backup_exists: bool, temp_valid: bool) -> Cleanup {
    match (original_exists, backup_exists, temp_valid) {
        (true, ..) => Cleanup::DeleteLeftovers,
        (false, true, true) => Cleanup::RestoreTemp,
        (false, true, false) => Cleanup::RestoreBackup,
        (false, false, _) => Cleanup::DeleteLeftovers,
    }
}

/// A temp file the swap can safely install: it parses and has a `claudeAiOauth` object.
fn temp_is_valid(tmp: &Path) -> bool {
    std::fs::read_to_string(tmp)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|v| v["claudeAiOauth"].is_object())
}

/// Puts the folder right after a write or a crash: never leaves the credentials file missing
/// while the dock's own backup exists, and never leaves a file holding tokens behind.
fn apply_cleanup(path: &Path) {
    let (tmp, bak) = (temp_path(path), backup_path(path));
    let temp_valid = tmp.exists() && temp_is_valid(&tmp);
    match cleanup_plan(path.exists(), bak.exists(), temp_valid) {
        Cleanup::DeleteLeftovers => {
            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(&bak);
        }
        Cleanup::RestoreTemp => {
            if std::fs::rename(&tmp, path).is_ok() {
                let _ = std::fs::remove_file(&bak);
            } else {
                let _ = std::fs::rename(&bak, path);
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Cleanup::RestoreBackup => {
            if std::fs::rename(&bak, path).is_ok() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

/// At startup: undo whatever a crash mid-write left (see [`cleanup_plan`]).
pub fn recover_leftovers(path: &Path) {
    apply_cleanup(path);
}

/// What to do when `ReplaceFileW` fails with this Win32 error.
#[derive(Debug, PartialEq, Eq)]
enum ReplaceFailure {
    /// 1176 / 1177: the swap stopped half-way; try moving the temp over the target.
    FallbackMove,
    /// Anything else (not found, access denied, sharing violation, ACL merge...): the original is
    /// untouched; report it.
    Fail,
}

fn replace_failure(win32_code: u32) -> ReplaceFailure {
    match win32_code {
        1176 | 1177 => ReplaceFailure::FallbackMove, // ERROR_UNABLE_TO_MOVE_REPLACEMENT(_2)
        _ => ReplaceFailure::Fail,
    }
}

#[cfg(windows)]
fn replace(path: &Path, tmp: &Path) -> Result<(), WriteError> {
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, REPLACE_FILE_FLAGS, ReplaceFileW,
    };
    use windows::core::HSTRING;
    let (dst, src) = (HSTRING::from(path.as_os_str()), HSTRING::from(tmp.as_os_str()));
    let bak = backup_path(path);
    let bak_h = HSTRING::from(bak.as_os_str());
    // SAFETY: every argument is a valid NUL-terminated wide string that outlives the calls.
    let first = unsafe { ReplaceFileW(&dst, &src, &bak_h, REPLACE_FILE_FLAGS(0), None, None) };
    let err = match first {
        Ok(()) => {
            let _ = std::fs::remove_file(&bak);
            return Ok(());
        }
        Err(e) => e,
    };
    let code = (err.code().0 as u32) & 0xFFFF;
    match replace_failure(code) {
        ReplaceFailure::Fail => Err(WriteError::Io(format!("replace: os error {code}"))),
        // SAFETY: as above.
        ReplaceFailure::FallbackMove => unsafe {
            MoveFileExW(&src, &dst, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
                .map_err(|e| WriteError::Io(format!("replace: os error {} then {}", code, (e.code().0 as u32) & 0xFFFF)))
        },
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

    /// `s` with each of `spans` replaced by a marker: what must be identical outside the edits.
    fn outside(s: &str, spans: &[&str]) -> String {
        let mut r = s.to_string();
        for sp in spans {
            r = r.replacen(sp, "\u{0}", 1);
        }
        r
    }

    fn file_in(dir: &tempfile::TempDir, text: &str) -> PathBuf {
        let p = dir.path().join(".credentials.json");
        std::fs::write(&p, text).unwrap();
        p
    }

    fn names(dir: &tempfile::TempDir) -> Vec<String> {
        std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect()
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
    fn patch_refuses_repeated_keys() {
        let dup_key = r#"{"claudeAiOauth":{"accessToken":"a","accessToken":"b","expiresAt":1}}"#;
        let dup_section = r#"{"claudeAiOauth":{"accessToken":"a","expiresAt":1},"claudeAiOauth":{}}"#;
        assert_eq!(patch_credentials(dup_key, &set(None)), Err(PatchError::Malformed));
        assert_eq!(patch_credentials(dup_section, &set(None)), Err(PatchError::Malformed));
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
        let p = file_in(&dir, r#"{"claudeAiOauth":{"accessToken":"SECRET","refreshToken":"SECRET-OTHER","expiresAt":1}}"#);
        for e in [
            write_unless_superseded(&p, "SECRET", &t).unwrap_err(),
            write_unless_superseded(&dir.path().join("missing.json"), "SECRET", &t).unwrap_err(),
            WriteError::Patch(PatchError::MissingField("expiresAt")),
            WriteError::Io("x".into()),
        ] {
            texts.push(format!("{e} {e:?}"));
        }
        for s in texts {
            assert!(!s.contains("SECRET"), "{s}");
        }
    }

    #[test]
    fn blanked_by_claude_code_still_writes_ours() {
        // Claude Code lost a refresh race and cleared the tokens: ours are the only good ones.
        let dir = tempfile::tempdir().unwrap();
        let p = file_in(&dir, r#"{"mcpOAuth":{"k":1},"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":0}}"#);
        write_unless_superseded(&p, "old-r", &set(Some("new-r"))).unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["claudeAiOauth"]["accessToken"], "new-a");
        assert_eq!(v["claudeAiOauth"]["refreshToken"], "new-r");
        assert_eq!(v["mcpOAuth"]["k"], 1);
        assert_eq!(names(&dir).len(), 1, "{:?}", names(&dir));
    }

    #[test]
    fn blanked_file_and_no_new_refresh_token_keeps_the_sent_one() {
        let dir = tempfile::tempdir().unwrap();
        let p = file_in(&dir, r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":0}}"#);
        write_unless_superseded(&p, "sent-r", &set(None)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["claudeAiOauth"]["accessToken"], "new-a");
        assert_eq!(v["claudeAiOauth"]["refreshToken"], "sent-r", "never an empty refresh token");
    }

    #[test]
    fn unrelated_change_meanwhile_is_kept_and_ours_written() {
        let dir = tempfile::tempdir().unwrap();
        // The file as the renewal read it had old-r; mcpOAuth changed during the request.
        let changed = ORIGINAL.replace("MCP-KEEP", "MCP-CHANGED");
        let p = file_in(&dir, &changed);
        write_unless_superseded(&p, "old-r", &set(Some("new-r"))).unwrap();
        let out = std::fs::read_to_string(&p).unwrap();
        assert_eq!(outside(&changed, &["\"old-a\"", "\"old-r\"", "1000"]), outside(&out, &["\"new-a\"", "\"new-r\"", "99000"]));
        assert!(out.contains("MCP-CHANGED") && out.contains("new-r"));
    }

    #[test]
    fn different_refresh_token_in_file_aborts_and_adopts_it() {
        let dir = tempfile::tempdir().unwrap();
        let theirs = r#"{"claudeAiOauth":{"accessToken":"CLI-A","refreshToken":"CLI-R","expiresAt":5}}"#;
        let p = file_in(&dir, theirs);
        let r = write_unless_superseded(&p, "old-r", &set(Some("new-r")));
        assert!(matches!(r, Err(WriteError::Superseded)));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), theirs, "their tokens untouched");
        assert_eq!(names(&dir).len(), 1);
    }

    #[test]
    fn a_file_that_already_holds_our_refresh_token_counts_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let ours = r#"{"claudeAiOauth":{"accessToken":"new-a","refreshToken":"new-r","expiresAt":9}}"#;
        let p = file_in(&dir, ours);
        write_unless_superseded(&p, "old-r", &set(Some("new-r"))).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), ours);
    }

    #[test]
    fn write_replaces_atomically_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let p = file_in(&dir, ORIGINAL);
        write_unless_superseded(&p, "old-r", &set(Some("new-r"))).unwrap();
        assert!(std::fs::read_to_string(&p).unwrap().contains("new-r"));
        assert_eq!(names(&dir).len(), 1, "{:?}", names(&dir));
    }

    #[test]
    fn write_failure_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let p = file_in(&dir, ORIGINAL);
        // A directory squatting on the temp name makes the temp file impossible to create.
        std::fs::create_dir(temp_path(&p)).unwrap();
        let r = write_unless_superseded(&p, "old-r", &set(Some("new-r")));
        assert!(matches!(r, Err(WriteError::Io(_))));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), ORIGINAL);
    }

    #[test]
    fn replace_failure_never_deletes_only_copy() {
        // Mid-swap (the dock's backup exists) the temp is never simply deleted: either it is
        // installed (complete) or the backup is restored.
        assert_eq!(cleanup_plan(false, true, true), Cleanup::RestoreTemp);
        assert_eq!(cleanup_plan(false, true, false), Cleanup::RestoreBackup);
        // The credentials file exists: leftovers go.
        assert_eq!(cleanup_plan(true, true, true), Cleanup::DeleteLeftovers);
        assert_eq!(cleanup_plan(true, false, false), Cleanup::DeleteLeftovers);
        // Gone with no backup: deleted by someone else, it stays deleted (and no temp is installed).
        assert_eq!(cleanup_plan(false, false, true), Cleanup::DeleteLeftovers);
        assert_eq!(cleanup_plan(false, false, false), Cleanup::DeleteLeftovers);
    }

    #[test]
    fn replace_failure_codes_map_to_actions() {
        assert_eq!(replace_failure(1176), ReplaceFailure::FallbackMove);
        assert_eq!(replace_failure(1177), ReplaceFailure::FallbackMove);
        for code in [2, 5, 32, 1175] {
            assert_eq!(replace_failure(code), ReplaceFailure::Fail, "{code}");
        }
    }

    const VALID_TEMP: &str = r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"r","expiresAt":1}}"#;

    #[test]
    fn recover_leftovers_finishes_an_interrupted_swap_with_a_complete_temp() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(temp_path(&p), VALID_TEMP).unwrap();
        std::fs::write(backup_path(&p), "old file").unwrap();
        recover_leftovers(&p);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), VALID_TEMP);
        assert_eq!(names(&dir).len(), 1);
    }

    #[test]
    fn recover_leftovers_never_installs_a_half_written_temp() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        for half in ["{\"claudeAiOauth\":{\"accessTok", "{}", r#"{"claudeAiOauth":5}"#, ""] {
            std::fs::write(temp_path(&p), half).unwrap();
            std::fs::write(backup_path(&p), "old file").unwrap();
            recover_leftovers(&p);
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "old file", "{half:?}");
            assert_eq!(names(&dir).len(), 1);
            std::fs::remove_file(&p).unwrap();
        }
    }

    #[test]
    fn recover_leftovers_leaves_a_deleted_file_deleted() {
        // No backup: someone else removed the file (a logout), a lone temp is not a reason to
        // bring it back.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(temp_path(&p), VALID_TEMP).unwrap();
        recover_leftovers(&p);
        assert!(!p.exists());
        assert!(names(&dir).is_empty());
    }

    #[test]
    fn recover_leftovers_deletes_a_stale_temp_beside_a_good_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = file_in(&dir, "good");
        std::fs::write(temp_path(&p), "tokens").unwrap();
        std::fs::write(backup_path(&p), "old tokens").unwrap();
        recover_leftovers(&p);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "good");
        assert_eq!(names(&dir).len(), 1);
    }
}
