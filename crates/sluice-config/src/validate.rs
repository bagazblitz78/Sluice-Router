use crate::*;
use sluice_core::Money;
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};

#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct Issue {
    pub path: String,
    pub message: String,
    pub fatal: bool,
}

struct Sink(Vec<Issue>);
impl Sink {
    fn err(&mut self, path: impl Into<String>, m: impl Into<String>) {
        self.0.push(Issue { path: path.into(), message: m.into(), fatal: true });
    }
    fn warn(&mut self, path: impl Into<String>, m: impl Into<String>) {
        self.0.push(Issue { path: path.into(), message: m.into(), fatal: false });
    }
    fn unit(&mut self, path: &str, v: f64) {
        if !(0.0..=1.0).contains(&v) {
            self.err(path, format!("{v} must be between 0 and 1"));
        }
    }
}

/// Host part of a URL, without credentials, port, or brackets.
fn url_host(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let auth = rest.split(['/', '?', '#']).next()?;
    let host = auth.rsplit('@').next()?;
    let host = match host.strip_prefix('[') {
        Some(h) => h.split(']').next()?,
        None => host.split(':').next()?,
    };
    (!host.is_empty()).then_some((scheme, host))
}

fn is_private_host(h: &str) -> bool {
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v) => v.is_loopback() || v.is_private(),
            IpAddr::V6(v) => v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00,
        };
    }
    // Single-label names are container or LAN service names.
    h == "localhost" || !h.contains('.') || h.ends_with(".internal") || h.ends_with(".local") || h.ends_with(".svc")
}

pub fn validate(c: &Config) -> Vec<Issue> {
    let mut s = Sink(vec![]);

    let mut addrs = HashSet::new();
    for (name, a) in [("listen", &c.server.listen), ("admin_listen", &c.server.admin_listen), ("metrics_listen", &c.server.metrics_listen)]
    {
        let path = format!("server.{name}");
        match a.parse::<SocketAddr>() {
            Ok(sa) => {
                if sa.port() != 0 && !addrs.insert(sa) {
                    s.err(&path, format!("{a} is already used by another listener"));
                }
                if name == "admin_listen" && !sa.ip().is_loopback() {
                    if !c.security.admin_auth_required {
                        s.err(&path, "a non-loopback admin listener requires security.admin_auth_required = true");
                    } else {
                        s.warn(&path, "management API is reachable beyond localhost");
                    }
                }
                if name == "listen" && !sa.ip().is_loopback() && !c.security.require_api_key {
                    s.err(&path, "a non-loopback listener requires security.require_api_key = true");
                }
            }
            Err(_) => s.err(&path, format!("{a:?} is not an ip:port address")),
        }
    }
    for (n, v) in [
        ("max_concurrent_requests", c.server.max_concurrent_requests),
        ("max_body_bytes", c.server.max_body_bytes),
        ("max_connections", c.server.max_connections),
        ("stream_buffer_events", c.server.stream_buffer_events),
    ] {
        if v == 0 {
            s.err(format!("server.{n}"), "must be greater than zero");
        }
    }
    if c.storage.backend != "sqlite" {
        s.err("storage.backend", "only \"sqlite\" is implemented");
    }
    if !c.storage.wal {
        s.err("storage.wal", "WAL mode is required");
    }

    let w = &c.routing.weights;
    let ws = [w.cost, w.quality, w.latency, w.reliability, w.availability];
    if ws.iter().any(|x| !x.is_finite() || *x < 0.0) || ws.iter().sum::<f64>() <= 0.0 {
        s.err("routing.weights", "weights must be non-negative and not all zero");
    }
    for q in c.routing.min_quality_by_level {
        s.unit("routing.min_quality_by_level", q);
    }
    s.unit("routing.min_confidence", c.routing.min_confidence);

    if c.budget.timezone.parse::<chrono_tz::Tz>().is_err() {
        s.err("budget.timezone", format!("{:?} is not an IANA timezone", c.budget.timezone));
    }
    if c.budget.warn_percent > 100 {
        s.err("budget.warn_percent", "must be at most 100");
    }
    if c.budget.default_max_output_tokens == 0 {
        s.err("budget.default_max_output_tokens", "must be greater than zero");
    }
    for (i, l) in c.budget.limits.iter().enumerate() {
        let p = format!("budget.limits[{i}]");
        let ok = if l.metric == Metric::Cost { l.limit.parse::<Money>().is_ok() } else { l.limit.parse::<i64>().is_ok_and(|v| v >= 0) };
        if !ok {
            s.err(&p, format!("limit {:?} is not valid for this metric", l.limit));
        }
        if l.scope == Scope::Request && l.window != Window::Total {
            s.err(&p, "request scope requires window = \"total\"");
        }
    }
    if c.budget.enabled && c.budget.allow_unknown_pricing && c.budget.strict {
        s.err("budget.allow_unknown_pricing", "cannot be combined with strict = true: unknown prices cannot be bounded");
    }

    let r = &c.retry;
    if !(1..=10).contains(&r.max_attempts) {
        s.err("retry.max_attempts", "must be between 1 and 10");
    }
    if r.initial_backoff_ms > r.max_backoff_ms {
        s.err("retry.initial_backoff_ms", "exceeds max_backoff_ms");
    }
    if c.circuit_breaker.failure_threshold == 0 || c.circuit_breaker.half_open_requests == 0 {
        s.err("circuit_breaker", "failure_threshold and half_open_requests must be greater than zero");
    }
    let t = &c.context;
    let th = [t.dedupe_threshold, t.compact_threshold, t.summarize_threshold, t.emergency_threshold];
    if th.windows(2).any(|p| p[0] > p[1]) || th[0] <= 0.0 || th[3] > 1.0 {
        s.err("context", "thresholds must satisfy 0 < dedupe <= compact <= summarize <= emergency <= 1");
    }
    s.unit("cache.semantic_threshold", c.cache.semantic_threshold);
    if c.cache.semantic_enabled && c.cache.semantic_threshold < 0.9 {
        s.err("cache.semantic_threshold", "must be at least 0.9");
    }
    if c.cache.backend == CacheBackend::Redis && c.coordination.mode != CoordinationMode::Redis {
        s.err("cache.backend", "\"redis\" requires coordination.mode = \"redis\"");
    }
    if c.structured_output.max_model_repairs > 2 {
        s.err("structured_output.max_model_repairs", "must be at most 2");
    }

    for (name, p) in &c.providers {
        let path = format!("providers.{name}");
        if name.is_empty() || name.contains(['/', '*', ' ']) {
            s.err(&path, "provider names may not contain '/', '*', or spaces");
        }
        match url_host(&p.base_url) {
            Some(("https", _)) => {}
            Some(("http", h)) => {
                if !is_private_host(h) && !p.allow_insecure_http {
                    s.err(format!("{path}.base_url"), "plain http to a public host requires allow_insecure_http = true");
                }
            }
            _ => s.err(format!("{path}.base_url"), "must be an http:// or https:// URL"),
        }
        if p.base_url.contains('@') {
            s.err(format!("{path}.base_url"), "must not contain credentials");
        }
        for e in p.api_key_env.iter().chain(&p.api_key_envs) {
            if e.is_empty() || !e.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') {
                s.err(format!("{path}.api_key_env"), "must name an environment variable (A-Z, 0-9, _), not contain a key");
            }
        }
        if p.max_concurrency == 0 || p.max_attempts == 0 {
            s.err(&path, "max_concurrency and max_attempts must be greater than zero");
        }
        for h in p.headers.keys() {
            if ["authorization", "x-api-key", "x-goog-api-key"].contains(&h.to_ascii_lowercase().as_str()) {
                s.err(format!("{path}.headers"), format!("{h} is a credential; use api_key_env"));
            }
        }
    }
    if c.providers.values().all(|p| !p.enabled) {
        s.warn("providers", "no provider is enabled; every inference request will be rejected");
    }

    let mut seen = HashSet::new();
    for (i, m) in c.models.iter().enumerate() {
        let path = format!("models[{i}]");
        match m.id.split_once('/') {
            Some((p, rest)) if !rest.is_empty() && !m.id.contains('*') => {
                if !c.providers.contains_key(p) {
                    s.err(&path, format!("references unknown provider {p:?}"));
                }
            }
            _ => s.err(&path, format!("id {:?} must be exactly provider/model", m.id)),
        }
        if !seen.insert(&m.id) {
            s.err(&path, format!("duplicate model {:?}", m.id));
        }
    }
    let mut names = HashSet::new();
    for (list, rules) in [("models", &c.models), ("model_overrides", &c.model_overrides)] {
        for (i, m) in rules.iter().enumerate() {
            let path = format!("{list}[{i}]");
            for (n, v) in
                [("quality", m.quality), ("coding", m.coding), ("reasoning_score", m.reasoning_score), ("reliability", m.reliability)]
            {
                if let Some(v) = v {
                    s.unit(&format!("{path}.{n}"), v);
                }
            }
            if m.context_window == Some(0) || m.max_output_tokens == Some(0) {
                s.err(&path, "token limits must be greater than zero");
            }
            if m.free == Some(true) && m.pricing.is_some_and(|p| !p.is_free()) {
                s.err(&path, "free = true contradicts non-zero pricing");
            }
            for a in &m.aliases {
                if !names.insert(a.as_str()) || c.aliases.contains_key(a) {
                    s.err(&path, format!("alias {a:?} is defined more than once"));
                }
            }
        }
    }
    for (name, a) in &c.aliases {
        s.unit(&format!("aliases.{name}.min_quality"), a.min_quality);
        if name.contains('/') {
            s.err(format!("aliases.{name}"), "alias names may not contain '/'");
        }
    }
    for (i, k) in c.routing.canaries.iter().enumerate() {
        let p = format!("routing.canaries[{i}]");
        if k.name.is_empty() || k.alias.is_empty() || k.model.is_empty() {
            s.err(&p, "name, alias, and model are required");
        }
        if !(0.0..=100.0).contains(&k.percent) {
            s.err(&p, "percent must be between 0 and 100");
        }
        if !["tenant", "user", "session"].contains(&k.hash_by.as_str()) {
            s.err(&p, "hash_by must be tenant, user, or session");
        }
    }
    for (i, k) in c.static_keys.iter().enumerate() {
        if k.sha256.len() != 64 || !k.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            s.err(format!("static_keys[{i}].sha256"), "must be 64 hexadecimal characters");
        }
        if !["super_admin", "tenant_admin", "operator", "developer", "auditor", "viewer"].contains(&k.role.as_str()) {
            s.err(format!("static_keys[{i}].role"), format!("unknown role {:?}", k.role));
        }
    }
    for (name, m) in &c.mcp.servers {
        let p = format!("mcp.servers.{name}");
        if name.contains("__") || name.contains('/') {
            s.err(&p, "server names may not contain '__' or '/'");
        }
        match m.transport {
            McpTransport::Stdio if m.command.is_empty() => s.err(&p, "stdio transport requires command"),
            McpTransport::StreamableHttp if m.url.as_deref().and_then(url_host).is_none() => {
                s.err(&p, "streamable_http transport requires url")
            }
            _ => {}
        }
        if m.transport == McpTransport::Stdio && !m.sandbox.isolate {
            s.warn(&p, "sandbox.isolate = false removes filesystem and network isolation");
        }
    }
    if c.coordination.mode == CoordinationMode::Redis && c.static_keys.is_empty() {
        s.warn("static_keys", "replicas do not share database keys; declare shared keys in [[static_keys]]");
    }
    if c.security.allow_insecure_tls {
        s.warn("security.allow_insecure_tls", "upstream certificates will not be verified");
    }
    s.0
}

#[cfg(test)]
mod tests {
    use crate::load_str;

    fn fails(t: &str, needle: &str) {
        let e = load_str(t, &[], &[]).unwrap_err().to_string();
        assert!(e.contains(needle), "{e}");
    }

    #[test]
    fn semantic_errors() {
        fails("[server]\nlisten='127.0.0.1:8788'", "already used");
        fails("[server]\nlisten='0.0.0.0:80'\n[security]\nrequire_api_key=false", "requires security.require_api_key");
        fails("[providers.x]\nbase_url='http://api.example.com/v1'", "allow_insecure_http");
        fails("[providers.x]\nbase_url='https://a/v1'\napi_key_env='sk-secret'", "must name an environment variable");
        fails("[providers.x]\nbase_url='https://a/v1'\n[providers.x.headers]\nAuthorization='x'", "credential");
        fails("[[models]]\nid='nope/m'", "unknown provider");
        fails("[budget]\ntimezone='Mars/Base'", "IANA");
        fails("[budget]\nallow_unknown_pricing=true", "cannot be combined");
        fails("[context]\ncompact_threshold=0.9", "thresholds");
    }

    #[test]
    fn defaults_are_valid() {
        assert!(load_str("", &[], &[]).is_ok());
        assert!(load_str("[providers.x]\nbase_url='http://127.0.0.1:20128/v1'", &[], &[]).is_ok());
        assert!(load_str("[providers.x]\nbase_url='http://host.docker.internal:1/v1'", &[], &[]).is_ok());
    }
}
