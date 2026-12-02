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
    /// unix ms; null when there is no active window
    #[ts(type = "number | null")]
    pub resets_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub session: Limit,
    pub weekly: Limit,
}

/// `five_hour` / `seven_day` -> `utilization` (or the finer `utilization_precise`), `resets_at`
/// (RFC 3339). A null or missing `five_hour`, or a null `utilization`, means no active window:
/// 0% with no reset time. `seven_day` must be an object. Other keys are ignored.
pub fn parse_usage(json: &str) -> anyhow::Result<Limits> {
    let v: serde_json::Value = serde_json::from_str(json).context("response is not JSON")?;
    Ok(Limits { session: parse_limit(&v, "five_hour", false)?, weekly: parse_limit(&v, "seven_day", true)? })
}

fn parse_limit(v: &serde_json::Value, key: &str, required: bool) -> anyhow::Result<Limit> {
    let w = match &v[key] {
        serde_json::Value::Null if !required => return Ok(Limit { percent: 0.0, resets_at: None }),
        w @ serde_json::Value::Object(_) => w,
        _ => anyhow::bail!("{key} missing or not an object"),
    };
    let number = |name: &str| -> anyhow::Result<Option<f64>> {
        match &w[name] {
            serde_json::Value::Null => Ok(None),
            n => n.as_f64().map(Some).with_context(|| format!("{key}.{name} is not a number")),
        }
    };
    let percent = match number("utilization_precise")? {
        Some(p) => Some(p),
        None => number("utilization")?,
    };
    let Some(percent) = percent else {
        return Ok(Limit { percent: 0.0, resets_at: None });
    };
    let resets_at = match &w["resets_at"] {
        serde_json::Value::Null => None,
        r => {
            let r = r.as_str().with_context(|| format!("{key}.resets_at is not a string"))?;
            Some(
                chrono::DateTime::parse_from_rfc3339(r)
                    .with_context(|| format!("{key}.resets_at is not RFC 3339"))?
                    .timestamp_millis(),
            )
        }
    };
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

fn json_type(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(_) => "object".into(),
        serde_json::Value::Array(a) => format!("array[{}]", a.len()),
        serde_json::Value::Number(_) => "number".into(),
        serde_json::Value::String(_) => "string".into(),
        serde_json::Value::Bool(_) => "bool".into(),
        serde_json::Value::Null => "null".into(),
    }
}

/// Key names and JSON types of `v`, recursing `depth` more levels into objects and arrays.
/// Never emits a value (no numbers, strings or booleans); array lengths are the only counts.
pub fn describe_shape(v: &serde_json::Value, depth: usize) -> String {
    let t = json_type(v);
    if depth == 0 {
        return t;
    }
    match v {
        serde_json::Value::Object(m) if !m.is_empty() => {
            let inner: Vec<String> = m.iter().map(|(k, c)| format!("{k}: {}", describe_shape(c, depth - 1))).collect();
            format!("{t}{{{}}}", inner.join(", "))
        }
        serde_json::Value::Array(a) if !a.is_empty() => format!("{t}[{}]", describe_shape(&a[0], depth - 1)),
        _ => t,
    }
}

const FOCUS_KEYS: [&str; 6] = ["five_hour", "seven_day", "limits", "seven_day_opus", "seven_day_sonnet", "message_limit"];

/// Structure-only dump of a usage response: every top-level key with its type, and the focus
/// keys expanded to depth 4. Empty for a body that is not JSON.
pub fn describe_usage_shape(json: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return "not JSON".into();
    };
    let mut out = format!("top level: {}", describe_shape(&v, 1));
    for k in FOCUS_KEYS {
        if let Some(c) = v.get(k) {
            out.push_str(&format!("; {k}: {}", describe_shape(c, 4)));
        }
    }
    out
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
        assert_eq!(l.session.resets_at, Some(1_791_760_800_000));
        assert_eq!(l.weekly.resets_at, Some(1_791_882_000_500));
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
    fn five_hour_null_is_zero_percent_without_reset() {
        let j = r#"{"five_hour":null,"seven_day":{"utilization":12.0,"resets_at":"2026-10-13T09:00:00Z"}}"#;
        let l = parse_usage(j).unwrap();
        assert_eq!(l.session, Limit { percent: 0.0, resets_at: None });
        assert_eq!(l.weekly.percent, 12.0);
        let j = r#"{"five_hour":{"utilization":null,"resets_at":null},"seven_day":{"utilization":3,"resets_at":"2026-10-13T09:00:00Z"}}"#;
        assert_eq!(parse_usage(j).unwrap().session, Limit { percent: 0.0, resets_at: None });
    }

    #[test]
    fn seven_day_utilization_null_is_zero() {
        let j = r#"{"five_hour":null,"seven_day":{"utilization":null,"resets_at":null}}"#;
        assert_eq!(parse_usage(j).unwrap().weekly, Limit { percent: 0.0, resets_at: None });
    }

    #[test]
    fn new_shape_with_precise_values_parses() {
        let j = r#"{"five_hour":null,"limits":[{"group":"g","percent":9}],"seven_day_opus":null,
            "seven_day":{"limit_dollars":null,"utilization":7,"utilization_precise":7.25,"resets_at":"2026-10-13T09:00:00Z"},
            "extra_usage":{},"spend":{}}"#;
        let l = parse_usage(j).unwrap();
        assert_eq!(l.weekly.percent, 7.25);
        assert_eq!(l.weekly.resets_at, Some(1_791_882_000_000));
        assert_eq!(l.session.percent, 0.0);
    }

    #[test]
    fn seven_day_missing_is_still_an_error() {
        assert!(parse_usage(r#"{"five_hour":null}"#).is_err());
        assert!(parse_usage(r#"{"five_hour":null,"seven_day":"x"}"#).is_err());
        assert!(parse_usage(r#"{"five_hour":null,"seven_day":[]}"#).is_err());
    }
    #[test]
    fn describe_shape_has_no_values() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"a":"SECRETVALUE","b":12345,"c":true,"d":null,"e":[{"x":"SECRETVALUE","y":12345.5}],
                "f":{"g":{"h":{"i":{"j":"SECRETVALUE"}}}}}"#,
        )
        .unwrap();
        let s = describe_shape(&v, 4);
        for bad in ["SECRETVALUE", "12345", "true"] {
            assert!(!s.contains(bad), "{s}");
        }
        for want in ["a: string", "b: number", "c: bool", "d: null", "array[1]", "x: string", "g: object"] {
            assert!(s.contains(want), "{s}");
        }
        // depth limit: "j" is five levels down from the root
        assert!(!s.contains("j:"), "{s}");
        let u = describe_usage_shape(r#"{"five_hour":{"utilization":12345,"resets_at":"SECRETVALUE"},"other":"SECRETVALUE"}"#);
        assert!(!u.contains("SECRETVALUE") && !u.contains("12345"), "{u}");
        assert!(u.contains("utilization: number") && u.contains("other: string"), "{u}");
        assert_eq!(describe_usage_shape("SECRETVALUE"), "not JSON");
    }

    #[test]
    fn top_level_keys_lists_names_only() {
        let mut k = top_level_keys(r#"{"b":{"secret":1},"a":"value"}"#);
        k.sort();
        assert_eq!(k, vec!["a", "b"]);
        assert!(top_level_keys("nope").is_empty());
    }
}
