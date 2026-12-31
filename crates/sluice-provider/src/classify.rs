//! Maps HTTP responses and transport errors to `ProviderFailure`.

use reqwest::header::HeaderMap;
use serde_json::Value;
use sluice_core::{FailureClass, ProviderFailure};

const MAX_MESSAGE: usize = 300;

/// Shortens provider text and removes anything that looks like a credential.
pub fn sanitize(s: &str) -> String {
    let mut out = String::new();
    for w in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let secret =
            ["sk-", "key-", "AIza", "Bearer", "gsk_", "xai-", "eyJ"].iter().any(|p| w.trim_start_matches(['"', '\'', '(']).starts_with(p))
                && w.len() > 12;
        out.push_str(if secret { "[redacted]" } else { w });
        if out.len() > MAX_MESSAGE {
            let cut = (0..=MAX_MESSAGE).rev().find(|i| out.is_char_boundary(*i)).unwrap_or(0);
            out.truncate(cut);
            out.push('…');
            break;
        }
    }
    out
}

/// Parses `1.5`, `250ms`, `6m0s`, or `1h2m3s` into milliseconds.
fn duration_ms(s: &str) -> Option<u64> {
    if let Ok(x) = s.parse::<f64>() {
        return (x >= 0.0 && x.is_finite()).then_some((x * 1000.0) as u64);
    }
    let (mut total, mut num, mut chars, mut any) = (0.0, String::new(), s.chars().peekable(), false);
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let v: f64 = std::mem::take(&mut num).parse().ok()?;
        total += v * match c {
            'h' => 3_600_000.0,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                1.0
            }
            'm' => 60_000.0,
            's' => 1000.0,
            _ => return None,
        };
        any = true;
    }
    (any && num.is_empty()).then_some(total as u64)
}

pub fn retry_after_ms(h: &HeaderMap, body: &Value, now_ms: i64) -> Option<u64> {
    let get = |k: &str| h.get(k)?.to_str().ok().map(str::trim);
    if let Some(ms) = get("retry-after-ms").and_then(|v| v.parse::<f64>().ok()) {
        return Some(ms.max(0.0) as u64);
    }
    if let Some(v) = get("retry-after") {
        if let Ok(s) = v.parse::<f64>() {
            return Some((s.max(0.0) * 1000.0) as u64);
        }
        return http_date_ms(v).map(|t| (t - now_ms).max(0) as u64);
    }
    // Gemini: google.rpc.RetryInfo inside error.details.
    let info = body["error"]["details"].as_array().into_iter().flatten().find_map(|d| d["retryDelay"].as_str());
    if let Some(ms) = info.and_then(duration_ms) {
        return Some(ms);
    }
    for k in ["x-ratelimit-reset", "x-ratelimit-reset-requests", "x-ratelimit-reset-tokens"] {
        let Some(v) = get(k) else { continue };
        let Ok(n) = v.parse::<f64>() else { return duration_ms(v) };
        // Large values are absolute epochs in milliseconds or seconds.
        return Some(if n > 1e11 {
            (n as i64 - now_ms).max(0) as u64
        } else if n > 1e8 {
            (n as i64 * 1000 - now_ms).max(0) as u64
        } else {
            (n * 1000.0) as u64
        });
    }
    None
}

/// IMF-fixdate, e.g. `Sun, 06 Nov 1994 08:49:37 GMT`.
fn http_date_ms(s: &str) -> Option<i64> {
    let p: Vec<&str> = s.split([' ', ':']).collect();
    let [_, d, mon, y, hh, mm, ss, "GMT"] = p[..] else { return None };
    let m = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|x| *x == mon)? as i64 + 1;
    let n = |s: &str| s.parse::<i64>().ok();
    let (d, y) = (n(d)?, n(y)?);
    // Days from civil (Howard Hinnant).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some((days * 86_400 + n(hh)? * 3600 + n(mm)? * 60 + n(ss)?) * 1000)
}

pub fn from_status(status: u16, headers: &HeaderMap, body: &[u8], now_ms: i64) -> ProviderFailure {
    use FailureClass::*;
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let e = if v[0].is_object() { &v[0]["error"] } else { &v["error"] };
    let text = e["message"].as_str().or(e.as_str()).or(v["message"].as_str()).or(v["detail"].as_str());
    let raw = text.map(String::from).unwrap_or_else(|| String::from_utf8_lossy(&body[..body.len().min(500)]).into_owned());
    let code = [&e["code"], &e["type"], &e["status"]].iter().filter_map(|c| c.as_str()).collect::<Vec<_>>().join(" ");
    let hay = format!("{code} {raw}").to_lowercase();
    let has = |ks: &[&str]| ks.iter().any(|k| hay.contains(k));
    let context = has(&[
        "context_length",
        "context length",
        "context window",
        "maximum context",
        "too many tokens",
        "prompt is too long",
        "input token count",
    ]);
    let class = match status {
        401 => InvalidCredential,
        402 => CreditExhausted,
        403 if has(&["quota", "credit", "billing"]) => CreditExhausted,
        403 => InvalidCredential,
        404 => ModelUnavailable,
        408 => Timeout,
        413 => ContextExceeded,
        429 if has(&["insufficient_quota", "credit", "billing"]) => CreditExhausted,
        429 if has(&["daily", "per day", "perday", "quota exceeded", "quota exhausted", "free-models-per-day"]) => QuotaExhausted,
        429 => RateLimited,
        400 | 422 if context => ContextExceeded,
        400 | 422 if has(&["credit balance"]) => CreditExhausted,
        400 | 422 if has(&["model not found", "model_not_found", "no such model", "unknown model", "does not exist"]) => ModelUnavailable,
        400 | 422 if has(&["api key not valid", "invalid api key", "api_key_invalid"]) => InvalidCredential,
        400 | 422 if has(&["not supported", "unsupported", "does not support"]) => UnsupportedCapability,
        400..=499 => BadRequest,
        300..=399 => Outage,
        _ => Outage,
    };
    let message = if raw.trim().is_empty() { format!("HTTP {status}") } else { format!("HTTP {status}: {}", sanitize(&raw)) };
    ProviderFailure {
        class,
        status: Some(status),
        message,
        retry_after_ms: retry_after_ms(headers, &v, now_ms),
        // An intermediary may have lost a response the provider billed for.
        // 503 and 529 mean the work was refused.
        maybe_billed: matches!(status, 408 | 500 | 502 | 504 | 520..=528),
    }
}

pub fn from_transport(e: &reqwest::Error) -> ProviderFailure {
    use FailureClass::*;
    let mut chain = String::new();
    let mut src: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(s) = src {
        chain = s.to_string();
        src = s.source();
    }
    let l = format!("{e:?}").to_lowercase();
    let class = if e.is_timeout() {
        Timeout
    } else if e.is_connect() {
        if l.contains("dns") || l.contains("resolve") || l.contains("lookup") {
            DnsFailed
        } else if l.contains("certificate") || l.contains("tls") || l.contains("handshake") {
            TlsFailed
        } else {
            ConnectFailed
        }
    } else {
        Interrupted
    };
    // reqwest errors include the URL, which may name internal hosts.
    ProviderFailure::new(class, sanitize(&chain), !e.is_connect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use FailureClass::*;

    fn f(status: u16, body: &str) -> FailureClass {
        from_status(status, &HeaderMap::new(), body.as_bytes(), 0).class
    }

    #[test]
    fn distinguishes_failure_kinds() {
        assert_eq!(f(401, "{}"), InvalidCredential);
        assert_eq!(f(429, r#"{"error":{"message":"slow down"}}"#), RateLimited);
        assert_eq!(f(429, r#"{"error":{"message":"Rate limit exceeded: free-models-per-day"}}"#), QuotaExhausted);
        assert_eq!(f(429, r#"{"error":{"code":"insufficient_quota","message":"x"}}"#), CreditExhausted);
        assert_eq!(f(400, r#"{"error":{"message":"maximum context length is 8192"}}"#), ContextExceeded);
        assert_eq!(f(400, r#"{"error":{"message":"tools are not supported"}}"#), UnsupportedCapability);
        assert_eq!(f(400, r#"{"error":{"message":"messages must alternate"}}"#), BadRequest);
        assert_eq!(f(404, "not json"), ModelUnavailable);
        assert_eq!(f(503, ""), Outage);
    }

    #[test]
    fn retry_after_formats() {
        let get = |k: &'static str, v: &str| {
            let mut h = HeaderMap::new();
            h.insert(k, v.parse().unwrap());
            retry_after_ms(&h, &Value::Null, 784_111_770_000)
        };
        assert_eq!(get("retry-after", "2"), Some(2000));
        assert_eq!(get("retry-after", "Sun, 06 Nov 1994 08:49:37 GMT"), Some(7000));
        assert_eq!(get("retry-after-ms", "150"), Some(150));
        assert_eq!(get("x-ratelimit-reset-requests", "6m0s"), Some(360_000));
        assert_eq!(get("x-ratelimit-reset", "784111780"), Some(10_000));
        let g = serde_json::json!({"error":{"details":[{"retryDelay":"34.5s"}]}});
        assert_eq!(retry_after_ms(&HeaderMap::new(), &g, 0), Some(34_500));
    }

    #[test]
    fn secrets_are_redacted() {
        let s = sanitize("Incorrect API key provided: sk-abcdefghijklmnop please check");
        assert!(!s.contains("abcdef") && s.contains("[redacted]"));
    }
}
