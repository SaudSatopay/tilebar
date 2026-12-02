//! Writing a renewed sign-in back to Claude Code's credentials file.
//!
//! Promises (spec 5.9, 6): only the three renewed values change, byte for byte everything else
//! stays; the file is replaced atomically; a newer successful refresh by someone else (a different,
//! non-empty refresh token in the file) is never overwritten; and the original is never lost, not
//! even when the replace fails half-way. Renewed tokens are never lost either: a temp file that may
//! be their only copy is kept until it is installed or provably stale (final review m-7). Nothing
//! here puts token text in an error or a log.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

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

/// The three renewable values of a credentials text. No `Debug`: they are tokens.
#[derive(PartialEq, Eq)]
struct OauthValues {
    access: Option<String>,
    /// Non-empty, or `None`.
    refresh: Option<String>,
    expires_at: Option<i64>,
}

/// `text`'s `claudeAiOauth` values; `None` unless it parses and has a `claudeAiOauth` object (a
/// complete file, the only kind the swap ever installs).
fn oauth_values(text: &str) -> Option<OauthValues> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let o = v.get("claudeAiOauth").filter(|o| o.is_object())?;
    Some(OauthValues {
        access: o["accessToken"].as_str().map(str::to_string),
        refresh: o["refreshToken"].as_str().filter(|r| !r.is_empty()).map(str::to_string),
        expires_at: o["expiresAt"].as_i64(),
    })
}

/// Whether a complete temp (`temp`) is provably stale beside the credentials file (`file`): its
/// tokens are already in the file (the same values, or the same refresh token), or the file holds
/// a different sign-in that expires no earlier, so it was issued no earlier (Claude Code's own
/// refresh, or a new login). Anything else may be the only copy of tokens the server has issued.
fn temp_is_stale(temp: &OauthValues, file: &OauthValues) -> bool {
    if temp == file || (temp.refresh.is_some() && temp.refresh == file.refresh) {
        return true;
    }
    file.refresh.is_some() && file.expires_at.zip(temp.expires_at).is_some_and(|(f, t)| f >= t)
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
                // Theirs win, so a temp an earlier failed attempt left with these tokens is stale.
                remove_temp_holding(&tmp, t);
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

/// Deletes the temp file if it holds `t` (an attempt at writing these very tokens left it).
fn remove_temp_holding(tmp: &Path, t: &TokenSet) {
    let holds_t = std::fs::read_to_string(tmp).ok().and_then(|s| oauth_values(&s)).is_some_and(|v| {
        v.access.as_deref() == Some(t.access_token.as_str()) && t.refresh_token.is_some() && v.refresh == t.refresh_token
    });
    if holds_t {
        let _ = std::fs::remove_file(tmp);
    }
}

fn write_temp(tmp: &Path, text: &str) -> Result<(), WriteError> {
    let io = |step: &str, e: std::io::Error| WriteError::Io(format!("{step}: {}", e.kind()));
    let mut f = std::fs::File::create(tmp).map_err(|e| io("create temp", e))?;
    f.write_all(text.as_bytes()).map_err(|e| io("write temp", e))?;
    f.sync_all().map_err(|e| io("flush temp", e))
}

/// The temp file, as the cleanup sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TempState {
    Missing,
    /// It exists but can't be read (held open, or not a file): nothing is decided about it.
    Unreadable,
    /// Half-written or not credentials: never installable, so never anyone's only copy.
    Invalid,
    /// Complete, and its tokens provably already in, or superseded by, the credentials file
    /// ([`temp_is_stale`]).
    Stale,
    /// Complete and not provably stale (or there is no credentials file to compare with): it may
    /// hold the only copy of tokens the server has issued.
    Complete,
}

fn temp_state(path: &Path) -> TempState {
    let text = match std::fs::read_to_string(temp_path(path)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return TempState::Missing,
        Err(_) => return TempState::Unreadable,
    };
    let Some(temp) = oauth_values(&text) else { return TempState::Invalid };
    match std::fs::read_to_string(path).ok().and_then(|f| oauth_values(&f)) {
        Some(file) if temp_is_stale(&temp, &file) => TempState::Stale,
        _ => TempState::Complete,
    }
}

/// What to do about the temp and backup files, given what exists.
#[derive(Debug, PartialEq, Eq)]
enum Cleanup {
    /// The credentials file is there: the backup is older (retired tokens) and goes; the temp goes
    /// only if it is provably stale or invalid.
    Tidy { delete_temp: bool },
    /// The credentials file is gone mid-swap and the temp is complete: move it in. If that fails
    /// nothing is deleted or put back, and the next start or tick tries again.
    RestoreTemp,
    /// Gone mid-swap and the temp is unusable: move the old file (the backup) back.
    RestoreBackup,
    /// Gone with no backup: someone else deleted it (a logout), so it stays deleted. Only an
    /// invalid temp goes.
    LeaveDeleted { delete_temp: bool },
    /// Gone, and the temp can't be read now: decide nothing until it can.
    Wait,
}

/// The credentials file is only ever restored from the dock's own interrupted swap (a backup
/// exists), and only with a complete temp, never a half-written one. A temp is deleted only while
/// the credentials file exists and the temp is provably stale, or when it is invalid (final
/// review m-7): a complete temp may be the only copy of tokens the server has already issued, and
/// the backup then holds a refresh token it has retired, so the backup is never put back in its
/// place either.
fn cleanup_plan(original_exists: bool, backup_exists: bool, temp: TempState) -> Cleanup {
    use TempState::*;
    match (original_exists, backup_exists, temp) {
        (true, _, Invalid | Stale) => Cleanup::Tidy { delete_temp: true },
        (true, _, Missing | Unreadable | Complete) => Cleanup::Tidy { delete_temp: false },
        (false, _, Unreadable) => Cleanup::Wait,
        (false, true, Complete | Stale) => Cleanup::RestoreTemp,
        (false, true, Missing | Invalid) => Cleanup::RestoreBackup,
        (false, false, t) => Cleanup::LeaveDeleted { delete_temp: t == Invalid },
    }
}

/// Logged once until a recovery succeeds, so a stuck rename doesn't warn on every tick.
static RESTORE_WARNED: AtomicBool = AtomicBool::new(false);

/// Puts the folder right after a write or a crash ([`cleanup_plan`]); returns whether nothing is
/// left over (no temp, no backup). Never logs file content.
fn apply_cleanup(path: &Path) -> bool {
    let (tmp, bak) = (temp_path(path), backup_path(path));
    match cleanup_plan(path.exists(), bak.exists(), temp_state(path)) {
        Cleanup::Tidy { delete_temp } => {
            let _ = std::fs::remove_file(&bak);
            if delete_temp {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Cleanup::RestoreTemp => match std::fs::rename(&tmp, path) {
            Ok(()) => {
                let _ = std::fs::remove_file(&bak);
                if RESTORE_WARNED.swap(false, Ordering::AcqRel) {
                    tracing::info!("claude sign-in recovery: the renewed credentials are in place now");
                }
            }
            Err(e) => {
                let first = !RESTORE_WARNED.swap(true, Ordering::AcqRel);
                if first {
                    tracing::warn!(
                        "claude sign-in recovery: the renewed credentials could not be moved into place ({}); both files are kept and it is retried",
                        e.kind()
                    );
                } else {
                    tracing::debug!("claude sign-in recovery: still can't move the renewed credentials into place ({})", e.kind());
                }
            }
        },
        Cleanup::RestoreBackup => {
            if std::fs::rename(&bak, path).is_ok() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Cleanup::LeaveDeleted { delete_temp } => {
            if delete_temp {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Cleanup::Wait => {}
    }
    !tmp.exists() && !bak.exists()
}

/// At startup, and on each tick while something is left over: undo whatever a crash mid-write
/// left ([`cleanup_plan`]). Returns whether nothing is left over. Call it only while no write can
/// be in progress (the renewal guard in `ClaudeService`).
pub fn recover_leftovers(path: &Path) -> bool {
    apply_cleanup(path)
}

/// Tokens a crash or a failed write left in a complete temp file beside a credentials file that
/// holds an older sign-in ([`TempState::Complete`]), with that file's refresh token and expiry.
/// No `Debug`: they are tokens.
pub struct KeptTokens {
    pub tokens: TokenSet,
    /// The file's refresh token (empty if none): what a write of `tokens` is checked against.
    pub file_refresh: String,
    pub file_expires_at_ms: i64,
}

/// [`KeptTokens`] when the temp beside `path` holds them: complete, not provably stale, with an
/// access token and an expiry. For crash recovery: they are written like freshly renewed tokens.
pub fn kept_tokens(path: &Path) -> Option<KeptTokens> {
    if temp_state(path) != TempState::Complete {
        return None;
    }
    let temp = oauth_values(&std::fs::read_to_string(temp_path(path)).ok()?)?;
    let file = oauth_values(&std::fs::read_to_string(path).ok()?)?;
    Some(KeptTokens {
        tokens: TokenSet { access_token: temp.access?, refresh_token: temp.refresh, expires_at_ms: temp.expires_at? },
        file_refresh: file.refresh.unwrap_or_default(),
        // Without one the file can't take the patch anyway.
        file_expires_at_ms: file.expires_at?,
    })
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
        use TempState::*;
        // Mid-swap (the dock's backup exists) a complete temp is installed, an unusable one gives
        // way to the backup; one that can't be read now waits.
        assert_eq!(cleanup_plan(false, true, Complete), Cleanup::RestoreTemp);
        assert_eq!(cleanup_plan(false, true, Invalid), Cleanup::RestoreBackup);
        assert_eq!(cleanup_plan(false, true, Missing), Cleanup::RestoreBackup);
        assert_eq!(cleanup_plan(false, true, Unreadable), Cleanup::Wait);
        // The credentials file exists: the backup goes; the temp only if stale or invalid.
        assert_eq!(cleanup_plan(true, true, Stale), Cleanup::Tidy { delete_temp: true });
        assert_eq!(cleanup_plan(true, false, Invalid), Cleanup::Tidy { delete_temp: true });
        assert_eq!(cleanup_plan(true, true, Complete), Cleanup::Tidy { delete_temp: false });
        assert_eq!(cleanup_plan(true, false, Unreadable), Cleanup::Tidy { delete_temp: false });
        // Gone with no backup: deleted by someone else, it stays deleted (no temp is installed),
        // and only an invalid temp goes.
        assert_eq!(cleanup_plan(false, false, Complete), Cleanup::LeaveDeleted { delete_temp: false });
        assert_eq!(cleanup_plan(false, false, Invalid), Cleanup::LeaveDeleted { delete_temp: true });
        assert_eq!(cleanup_plan(false, false, Unreadable), Cleanup::Wait);
    }

    fn oauth(access: &str, refresh: Option<&str>, expires_at: i64) -> String {
        let r = refresh.map(|r| format!(r#","refreshToken":"{r}""#)).unwrap_or_default();
        format!(r#"{{"mcpOAuth":{{}},"claudeAiOauth":{{"accessToken":"{access}"{r},"expiresAt":{expires_at}}}}}"#)
    }

    #[test]
    fn a_temp_beside_the_file_goes_only_when_provably_stale() {
        let dir = tempfile::tempdir().unwrap();
        let ours = oauth("new-a", Some("new-r"), 5_000);
        // (file, temp kept?)
        let cases = [
            // Already written: the file holds its refresh token.
            (oauth("new-a", Some("new-r"), 5_000), false),
            // Superseded: a different sign-in that expires no earlier (Claude Code's own refresh).
            (oauth("cli-a", Some("cli-r"), 5_000), false),
            (oauth("cli-a", Some("cli-r"), 9_000), false),
            // An older sign-in (the retired token, expired before ours): may be the only copy.
            (oauth("old-a", Some("old-r"), 1_000), true),
            // The file can't be read as credentials: nothing proves the temp stale.
            ("not json".to_string(), true),
        ];
        for (file, kept) in cases {
            let p = file_in(&dir, &file);
            std::fs::write(temp_path(&p), &ours).unwrap();
            std::fs::write(backup_path(&p), "old").unwrap();
            assert_eq!(recover_leftovers(&p), !kept, "{file}");
            assert_eq!(temp_path(&p).exists(), kept, "{file}");
            assert!(!backup_path(&p).exists(), "the backup is older than the file: {file}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), file, "the file itself is never touched");
            let _ = std::fs::remove_file(temp_path(&p));
        }
    }

    #[test]
    fn kept_tokens_are_those_of_a_temp_newer_than_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = file_in(&dir, &oauth("old-a", Some("old-r"), 1_000));
        assert!(kept_tokens(&p).is_none(), "no temp");
        std::fs::write(temp_path(&p), oauth("new-a", Some("new-r"), 5_000)).unwrap();
        let k = kept_tokens(&p).expect("a newer complete temp");
        assert_eq!((k.tokens.access_token.as_str(), k.tokens.refresh_token.as_deref(), k.tokens.expires_at_ms), ("new-a", Some("new-r"), 5_000));
        assert_eq!((k.file_refresh.as_str(), k.file_expires_at_ms), ("old-r", 1_000));
        // Stale or half-written temps hold nothing to keep.
        std::fs::write(&p, oauth("cli-a", Some("cli-r"), 9_000)).unwrap();
        assert!(kept_tokens(&p).is_none());
        std::fs::write(temp_path(&p), "{\"claudeAiOauth\":{\"accessTok").unwrap();
        assert!(kept_tokens(&p).is_none());
    }

    #[test]
    fn a_superseded_write_removes_the_temp_it_left() {
        let dir = tempfile::tempdir().unwrap();
        let p = file_in(&dir, ORIGINAL);
        // An earlier attempt left our tokens in the temp; then Claude Code refreshed (expiring a
        // little before ours, so only the superseded write itself can tell the temp is stale).
        std::fs::write(temp_path(&p), oauth("new-a", Some("new-r"), 99_000)).unwrap();
        let theirs = oauth("cli-a", Some("cli-r"), 98_000);
        std::fs::write(&p, &theirs).unwrap();
        assert!(matches!(write_unless_superseded(&p, "old-r", &set(Some("new-r"))), Err(WriteError::Superseded)));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), theirs);
        assert_eq!(names(&dir).len(), 1, "{:?}", names(&dir));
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

    // Final review m-7 (lane E m1): a failed rename at recovery must not delete the only copy of
    // the renewed tokens, nor put the retired sign-in back in their place.
    #[cfg(windows)]
    #[test]
    fn failed_recovery_rename_keeps_the_temp() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        // A crash mid-swap: the file is gone, the old one is parked in the backup, and the temp
        // holds the new tokens (the server has already retired old-r).
        let old = r#"{"claudeAiOauth":{"accessToken":"old-a","refreshToken":"old-r","expiresAt":1}}"#;
        std::fs::write(backup_path(&p), old).unwrap();
        std::fs::write(temp_path(&p), VALID_TEMP).unwrap();
        // Something (an antivirus scan) holds the temp open without delete sharing: no rename.
        let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(temp_path(&p)).unwrap();
        assert!(!recover_leftovers(&p), "something is left over: retried on the next tick");
        drop(held);
        assert!(!p.exists(), "the retired sign-in is not restored in place of the new one");
        assert_eq!(std::fs::read_to_string(temp_path(&p)).unwrap(), VALID_TEMP, "the new tokens are kept");
        assert_eq!(std::fs::read_to_string(backup_path(&p)).unwrap(), old, "and so is the old file");
        // The next start or tick, the temp free again, finishes the swap.
        assert!(recover_leftovers(&p));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), VALID_TEMP);
        assert_eq!(names(&dir).len(), 1, "{:?}", names(&dir));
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
        // bring it back. A complete temp is kept all the same (m-7: never delete a temp while there
        // is no file to prove it stale); a half-written one goes.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".credentials.json");
        std::fs::write(temp_path(&p), VALID_TEMP).unwrap();
        assert!(!recover_leftovers(&p));
        assert!(!p.exists());
        assert_eq!(std::fs::read_to_string(temp_path(&p)).unwrap(), VALID_TEMP);
        std::fs::write(temp_path(&p), "{\"claudeAiOauth\":").unwrap();
        assert!(recover_leftovers(&p));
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
