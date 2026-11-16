//! The plan-usage endpoint: response parsing and the HTTP call behind a small trait.

use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, TS)]
#[ts(export)]
pub struct Limit {
    /// 0..=100
    pub percent: f32,
    /// unix ms
    #[ts(type = "number")]
    pub resets_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub session: Limit,
    pub weekly: Limit,
}

/// `five_hour` / `seven_day` → `utilization`, `resets_at` (RFC 3339).
pub fn parse_usage(json: &str) -> anyhow::Result<Limits> {
    let v: serde_json::Value = serde_json::from_str(json).context("response is not JSON")?;
    Ok(Limits { session: parse_limit(&v, "five_hour")?, weekly: parse_limit(&v, "seven_day")? })
}

fn parse_limit(v: &serde_json::Value, key: &str) -> anyhow::Result<Limit> {
    let w = &v[key];
    let percent = w["utilization"].as_f64().with_context(|| format!("{key}.utilization missing"))?;
    let resets_at = w["resets_at"].as_str().with_context(|| format!("{key}.resets_at missing"))?;
    let resets_at = chrono::DateTime::parse_from_rfc3339(resets_at)
        .with_context(|| format!("{key}.resets_at is not RFC 3339"))?
        .timestamp_millis();
    Ok(Limit { percent: percent as f32, resets_at })
}

/// Names of a JSON body's top-level keys, for diagnosing an unexpected shape without logging
/// any values.
pub fn top_level_keys(json: &str) -> Vec<String> {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(serde_json::Value::Object(m)) => m.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

/// Outcome of one request.
#[derive(Debug, PartialEq)]
pub enum FetchResult {
    Body(String),
    /// HTTP 401.
    Unauthorized,
    /// Network error or other status; the text never contains the token or a response body.
    Failed(String),
}

pub trait UsageFetcher: Send + Sync {
    fn fetch(&self, token: &str) -> FetchResult;
}

/// The real endpoint.
pub struct HttpFetcher;

impl UsageFetcher for HttpFetcher {
    fn fetch(&self, token: &str) -> FetchResult {
        let client = match reqwest::blocking::Client::builder().timeout(Duration::from_secs(10)).build() {
            Ok(c) => c,
            Err(e) => return FetchResult::Failed(format!("client: {}", e.without_url())),
        };
        let resp = client
            .get(USAGE_URL)
            .header("Authorization", format!("Bearer {token}"))
            .header("anthropic-beta", "oauth-2025-04-20")
            .send();
        let resp = match resp {
            Ok(r) => r,
            Err(e) => return FetchResult::Failed(format!("request: {}", e.without_url())),
        };
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return FetchResult::Unauthorized;
        }
        if !status.is_success() {
            return FetchResult::Failed(format!("http {status}"));
        }
        match resp.text() {
            Ok(body) => FetchResult::Body(body),
            Err(e) => FetchResult::Failed(format!("body: {}", e.without_url())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "five_hour": {"utilization": 34.0, "resets_at": "2026-10-11T23:20:00+00:00"},
        "seven_day": {"utilization": 28.0, "resets_at": "2026-10-13T09:00:00.500000+00:00"},
        "seven_day_opus": null
    }"#;

    #[test]
    fn parse_usage_reads_both_windows() {
        let l = parse_usage(SAMPLE).unwrap();
        assert_eq!(l.session.percent, 34.0);
        assert_eq!(l.weekly.percent, 28.0);
        assert_eq!(l.session.resets_at, 1_791_760_800_000);
        assert_eq!(l.weekly.resets_at, 1_791_882_000_500);
    }

    #[test]
    fn parse_usage_accepts_integer_utilization() {
        let j = r#"{"five_hour":{"utilization":5,"resets_at":"2026-10-11T23:20:00Z"},
                    "seven_day":{"utilization":100,"resets_at":"2026-10-13T09:00:00Z"}}"#;
        let l = parse_usage(j).unwrap();
        assert_eq!((l.session.percent, l.weekly.percent), (5.0, 100.0));
    }

    #[test]
    fn parse_usage_unknown_shape_is_error() {
        assert!(parse_usage(r#"{"something":"else"}"#).is_err());
        assert!(parse_usage("not json").is_err());
        assert!(parse_usage(r#"{"five_hour":null,"seven_day":null}"#).is_err());
        assert!(parse_usage(r#"{"five_hour":{"utilization":1,"resets_at":"nope"},"seven_day":{"utilization":1,"resets_at":"2026-10-13T09:00:00Z"}}"#).is_err());
    }

    #[test]
    fn top_level_keys_lists_names_only() {
        let mut k = top_level_keys(r#"{"b":{"secret":1},"a":"value"}"#);
        k.sort();
        assert_eq!(k, vec!["a", "b"]);
        assert!(top_level_keys("nope").is_empty());
    }
}
