//! Token counts per model from Claude Code's transcripts (`~/.claude/projects/**/*.jsonl`),
//! read-only and incremental: each file is read from the byte offset where the last scan stopped.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// Buckets older than this are dropped.
const KEEP_MS: i64 = 8 * DAY_MS;

/// One transcript line's usage.
struct LineUsage {
    model: String,
    ts: i64,
    tokens: u64,
    /// `(message.id, requestId)`. Claude Code writes one line per content block of a message,
    /// each repeating the message's usage, so this identifies the message to count it once.
    key: Option<(String, String)>,
}

fn parse_line(line: &str) -> Option<LineUsage> {
    // Most transcript lines (user turns, tool results) carry no usage; skip parsing them.
    if !line.contains("\"usage\"") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let message = v.get("message")?;
    let model = message.get("model")?.as_str()?;
    // "<synthetic>" marks client-generated messages, not model output.
    if model.starts_with('<') {
        return None;
    }
    let usage = message.get("usage")?;
    let tokens = ["input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"]
        .iter()
        .map(|k| usage.get(*k).and_then(|n| n.as_u64()).unwrap_or(0))
        .sum();
    let ts = chrono::DateTime::parse_from_rfc3339(v.get("timestamp")?.as_str()?).ok()?.timestamp_millis();
    let key = message.get("id").and_then(|i| i.as_str()).map(|id| {
        (id.to_string(), v.get("requestId").and_then(|r| r.as_str()).unwrap_or("").to_string())
    });
    Some(LineUsage { model: model.to_string(), ts, tokens, key })
}

/// `(model, timestamp unix ms, tokens)` for a transcript line carrying `message.model` and
/// `message.usage`; tokens are input + output + cache creation + cache read.
pub fn line_tokens(line: &str) -> Option<(String, i64, u64)> {
    parse_line(line).map(|l| (l.model, l.ts, l.tokens))
}

/// `claude-opus-5-5` → `Opus 5.5`, `claude-sonnet-4-5-20250929` → `Sonnet 4.5`; anything that
/// isn't a `claude-<family>-<version>` id comes back unchanged.
pub fn display_model(id: &str) -> String {
    let Some(rest) = id.strip_prefix("claude-") else { return id.to_string() };
    let parts: Vec<&str> = rest.split('-').collect();
    let is_num = |p: &&str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let Some(family) = parts.iter().find(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphabetic())) else {
        return id.to_string();
    };
    // Version parts are short numbers; the trailing 8-digit date is not one.
    let version: Vec<&str> = parts.iter().filter(|p| is_num(p) && p.len() <= 2).copied().collect();
    let mut name = family.to_string();
    name[..1].make_ascii_uppercase();
    if version.is_empty() { name } else { format!("{name} {}", version.join(".")) }
}

/// `.jsonl` files under `dir`, recursively, as `(path, mtime unix ms, length)`; files last
/// modified before `window_start_ms` can't hold anything inside the window and are left out.
fn collect_jsonl(dir: &Path, window_start_ms: i64, out: &mut Vec<(PathBuf, i64, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let path = entry.path();
        if meta.is_dir() {
            collect_jsonl(&path, window_start_ms, out);
        } else if path.extension().is_some_and(|e| e == "jsonl") {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as i64);
            if mtime >= window_start_ms {
                out.push((path, mtime, meta.len()));
            }
        }
    }
}

#[derive(Default)]
pub struct TokenScanner {
    /// Bytes of each file already consumed (always at a line boundary).
    offsets: HashMap<PathBuf, u64>,
    /// `(model, hour start unix ms)` → tokens.
    buckets: HashMap<(String, i64), u64>,
    /// `(message id, request id)` → timestamp of every message already counted.
    seen: HashMap<(String, String), i64>,
}

impl TokenScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads whatever was appended since the last scan, newest files first. Files not modified
    /// since `window_start_ms` are skipped without being opened.
    pub fn scan(&mut self, root: &Path, window_start_ms: i64) {
        self.scan_at(root, window_start_ms, chrono::Utc::now().timestamp_millis());
    }

    /// `scan` with the clock injected.
    fn scan_at(&mut self, root: &Path, window_start_ms: i64, now_ms: i64) {
        let mut files = Vec::new();
        collect_jsonl(root, window_start_ms, &mut files);
        files.sort_by(|a, b| b.1.cmp(&a.1));
        for (path, _, len) in files {
            let offset = match self.offsets.get(&path) {
                Some(&o) if o <= len => o,
                // Truncated or replaced: start over.
                _ => 0,
            };
            if offset == len && self.offsets.contains_key(&path) {
                continue;
            }
            let end = self.read_lines(&path, offset, now_ms);
            self.offsets.insert(path, end);
        }
        self.prune(now_ms);
    }

    /// Feeds the complete lines from `offset` on into the buckets; returns the offset after the
    /// last complete line. A trailing line without its newline is left for the next scan.
    fn read_lines(&mut self, path: &Path, offset: u64, now_ms: i64) -> u64 {
        let Ok(mut file) = File::open(path) else { return offset };
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return offset;
        }
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        let mut pos = offset;
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.last() != Some(&b'\n') {
                        break;
                    }
                    pos += n as u64;
                    if let Some(l) = parse_line(&String::from_utf8_lossy(&buf)) {
                        self.add(l, now_ms);
                    }
                }
            }
        }
        pos
    }

    /// Counts a line unless its message was already counted (first seen wins).
    fn add(&mut self, l: LineUsage, now_ms: i64) {
        if l.ts < now_ms - KEEP_MS {
            return;
        }
        if let Some(key) = l.key {
            if self.seen.contains_key(&key) {
                return;
            }
            self.seen.insert(key, l.ts);
        }
        *self.buckets.entry((l.model, l.ts.div_euclid(HOUR_MS) * HOUR_MS)).or_default() += l.tokens;
    }

    /// Drops buckets and seen-message records older than 8 days.
    pub fn prune(&mut self, now_ms: i64) {
        self.buckets.retain(|(_, hour), _| *hour >= now_ms - KEEP_MS);
        self.seen.retain(|_, ts| *ts >= now_ms - KEEP_MS);
    }

    /// The model with the most tokens in hours at or after the window start (model id, tokens).
    pub fn top_model(&self, window_start_ms: i64) -> Option<(String, u64)> {
        // The hour containing the start counts whole: a tail of up to an hour is the price of
        // hourly buckets.
        let from = window_start_ms.div_euclid(HOUR_MS) * HOUR_MS;
        let mut per_model: HashMap<&str, u64> = HashMap::new();
        for ((model, hour), tokens) in &self.buckets {
            if *hour >= from {
                *per_model.entry(model).or_default() += tokens;
            }
        }
        per_model
            .into_iter()
            .filter(|(_, t)| *t > 0)
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
            .map(|(m, t)| (m.to_string(), t))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, SystemTime};

    const NOW: i64 = 1_791_800_000_000;

    fn iso(ms: i64) -> String {
        chrono::DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339()
    }

    fn line(model: &str, ts: i64, tokens: [u64; 4]) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"model":"{model}","usage":{{"input_tokens":{},"output_tokens":{},"cache_creation_input_tokens":{},"cache_read_input_tokens":{}}}}}}}"#,
            iso(ts),
            tokens[0],
            tokens[1],
            tokens[2],
            tokens[3]
        )
    }

    fn append(path: &Path, lines: &[String]) {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    fn total(s: &TokenScanner) -> u64 {
        s.buckets.values().sum()
    }

    #[test]
    fn line_tokens_sums_all_usage_fields() {
        let l = line("claude-opus-5-5", NOW, [10, 20, 30, 40]);
        assert_eq!(line_tokens(&l), Some(("claude-opus-5-5".to_string(), NOW, 100)));
    }

    #[test]
    fn line_tokens_ignores_lines_without_model() {
        assert!(line_tokens(r#"{"type":"user"}"#).is_none());
        assert!(line_tokens(r#"{"type":"user","message":{"role":"user","content":"hi"}}"#).is_none());
        assert!(line_tokens("garbage").is_none());
    }

    #[test]
    fn line_tokens_tolerates_missing_usage_fields_and_skips_synthetic() {
        let l = format!(
            r#"{{"timestamp":"{}","message":{{"model":"m","usage":{{"output_tokens":7}}}}}}"#,
            iso(NOW)
        );
        assert_eq!(line_tokens(&l).map(|t| t.2), Some(7));
        let s = format!(
            r#"{{"timestamp":"{}","message":{{"model":"<synthetic>","usage":{{"output_tokens":7}}}}}}"#,
            iso(NOW)
        );
        assert!(line_tokens(&s).is_none());
    }

    #[test]
    fn display_model_names() {
        assert_eq!(display_model("claude-opus-5-5"), "Opus 5.5");
        assert_eq!(display_model("claude-sonnet-4-5-20250929"), "Sonnet 4.5");
        assert_eq!(display_model("claude-3-5-sonnet-20241022"), "Sonnet 3.5");
        assert_eq!(display_model("claude-opus-4-1-20250805"), "Opus 4.1");
        assert_eq!(display_model("claude-haiku-4"), "Haiku 4");
        assert_eq!(display_model("gpt-4"), "gpt-4");
        assert_eq!(display_model("claude-"), "claude-");
    }

    #[test]
    fn scanner_reads_only_appended_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("proj").join("a.jsonl");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        append(&f, &[line("m", NOW, [1, 0, 0, 0]), line("m", NOW, [2, 0, 0, 0])]);
        let mut s = TokenScanner::new();
        s.scan_at(dir.path(), NOW - DAY_MS, NOW);
        assert_eq!(total(&s), 3);
        append(&f, &[line("m", NOW, [4, 0, 0, 0])]);
        s.scan_at(dir.path(), NOW - DAY_MS, NOW);
        assert_eq!(total(&s), 7, "three lines' tokens, not five lines' (no rescan from the start)");
    }

    #[test]
    fn scanner_waits_for_the_end_of_a_partial_line() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.jsonl");
        let full = line("m", NOW, [5, 0, 0, 0]);
        std::fs::write(&f, &full[..20]).unwrap();
        let mut s = TokenScanner::new();
        s.scan_at(dir.path(), NOW - DAY_MS, NOW);
        assert_eq!(total(&s), 0);
        let mut h = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
        writeln!(h, "{}", &full[20..]).unwrap();
        s.scan_at(dir.path(), NOW - DAY_MS, NOW);
        assert_eq!(total(&s), 5);
    }

    #[test]
    fn scanner_skips_files_older_than_window() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.jsonl");
        let fresh = dir.path().join("fresh.jsonl");
        append(&old, &[line("m", NOW, [9, 0, 0, 0])]);
        append(&fresh, &[line("m", NOW, [1, 0, 0, 0])]);
        let window_start = NOW - 7 * DAY_MS;
        let stale = SystemTime::UNIX_EPOCH + Duration::from_millis((window_start - DAY_MS) as u64);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(stale).unwrap();
        let recent = SystemTime::UNIX_EPOCH + Duration::from_millis(NOW as u64);
        std::fs::File::options().write(true).open(&fresh).unwrap().set_modified(recent).unwrap();
        let mut s = TokenScanner::new();
        s.scan_at(dir.path(), window_start, NOW);
        assert!(!s.offsets.contains_key(&old));
        assert!(s.offsets.contains_key(&fresh));
        assert_eq!(total(&s), 1);
    }

    #[test]
    fn scanner_ignores_other_files_and_missing_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), line("m", NOW, [1, 0, 0, 0])).unwrap();
        let mut s = TokenScanner::new();
        s.scan_at(dir.path(), 0, NOW);
        s.scan_at(&dir.path().join("nope"), 0, NOW);
        assert_eq!(total(&s), 0);
    }

    #[test]
    fn lines_older_than_eight_days_are_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        append(
            &dir.path().join("a.jsonl"),
            &[line("m", NOW - 9 * DAY_MS, [100, 0, 0, 0]), line("m", NOW, [1, 0, 0, 0])],
        );
        let mut s = TokenScanner::new();
        s.scan_at(dir.path(), 0, NOW);
        assert_eq!(total(&s), 1);
    }


    fn line_with_id(id: &str, ts: i64, tokens: u64) -> String {
        format!(
            r#"{{"type":"assistant","requestId":"req_1","timestamp":"{}","message":{{"id":"{id}","model":"m","usage":{{"output_tokens":{tokens}}}}}}}"#,
            iso(ts)
        )
    }

    #[test]
    fn lines_sharing_a_message_id_count_once() {
        let dir = tempfile::tempdir().unwrap();
        append(
            &dir.path().join("a.jsonl"),
            &[line_with_id("msg_1", NOW, 10), line_with_id("msg_1", NOW, 10), line_with_id("msg_1", NOW, 10), line_with_id("msg_2", NOW, 5)],
        );
        let mut s = TokenScanner::new();
        s.scan_at(dir.path(), NOW - DAY_MS, NOW);
        assert_eq!(total(&s), 15);
    }

    #[test]
    fn same_message_id_across_files_counts_once() {
        let dir = tempfile::tempdir().unwrap();
        append(&dir.path().join("a.jsonl"), &[line_with_id("msg_1", NOW, 10)]);
        append(&dir.path().join("b.jsonl"), &[line_with_id("msg_1", NOW, 10)]);
        let mut s = TokenScanner::new();
        s.scan_at(dir.path(), NOW - DAY_MS, NOW);
        assert_eq!(total(&s), 10);
    }

    #[test]
    fn rescan_of_a_truncated_file_does_not_double_count() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.jsonl");
        append(&f, &[line_with_id("msg_1", NOW, 10), line_with_id("msg_2", NOW, 5)]);
        let mut s = TokenScanner::new();
        s.scan_at(dir.path(), NOW - DAY_MS, NOW);
        assert_eq!(total(&s), 15);
        // Replaced by a shorter file holding one of the same messages plus a new one.
        std::fs::write(&f, format!("{}\n", line_with_id("msg_1", NOW, 10))).unwrap();
        s.scan_at(dir.path(), NOW - DAY_MS, NOW);
        assert_eq!(total(&s), 15);
        append(&f, &[line_with_id("msg_3", NOW, 1)]);
        s.scan_at(dir.path(), NOW - DAY_MS, NOW);
        assert_eq!(total(&s), 16);
    }

    #[test]
    fn seen_ids_are_pruned_with_the_buckets() {
        let mut s = TokenScanner::new();
        s.seen.insert(("old".into(), String::new()), NOW - 9 * DAY_MS);
        s.seen.insert(("new".into(), String::new()), NOW - DAY_MS);
        s.prune(NOW);
        assert_eq!(s.seen.len(), 1);
    }

    #[test]
    fn lines_without_an_id_are_never_deduped() {
        let dir = tempfile::tempdir().unwrap();
        append(&dir.path().join("a.jsonl"), &[line("m", NOW, [1, 0, 0, 0]), line("m", NOW, [1, 0, 0, 0])]);
        let mut s = TokenScanner::new();
        s.scan_at(dir.path(), NOW - DAY_MS, NOW);
        assert_eq!(total(&s), 2);
    }
    #[test]
    fn prune_drops_old_buckets() {
        let mut s = TokenScanner::new();
        s.buckets.insert(("m".into(), NOW - 9 * DAY_MS), 5);
        s.buckets.insert(("m".into(), NOW - DAY_MS), 6);
        s.prune(NOW);
        assert_eq!(total(&s), 6);
    }

    #[test]
    fn top_model_respects_window() {
        let mut s = TokenScanner::new();
        let start = 100 * HOUR_MS;
        s.buckets.insert(("old".into(), start - 5 * HOUR_MS), 1_000);
        s.buckets.insert(("a".into(), start), 10);
        s.buckets.insert(("a".into(), start + HOUR_MS), 10);
        s.buckets.insert(("b".into(), start + HOUR_MS), 15);
        assert_eq!(s.top_model(start), Some(("a".to_string(), 20)));
        assert_eq!(s.top_model(start + 2 * HOUR_MS), None);
    }
}
