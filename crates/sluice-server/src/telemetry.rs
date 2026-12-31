//! Prometheus metrics, per-request spans, and OTLP/HTTP JSON export.
//! Everything here is best effort; financial records never pass through it.

use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::registry::Registry;
use serde::Serialize;
use serde_json::{Value, json};
use sluice_config::Telemetry as Cfg;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub type Labels = Vec<(&'static str, String)>;
type CounterVec = Family<Labels, Counter>;
type HistVec = Family<Labels, Histogram, fn() -> Histogram>;
type FloatGauge = Gauge<f64, AtomicU64>;

fn slow_hist() -> Histogram {
    Histogram::new([0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0])
}
fn fast_hist() -> Histogram {
    Histogram::new([0.00005, 0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.009, 0.025, 0.1])
}

pub fn l1(k: &'static str, v: &str) -> Labels {
    vec![(k, v.to_string())]
}
pub fn l2(a: &'static str, x: &str, b: &'static str, y: &str) -> Labels {
    vec![(a, x.to_string()), (b, y.to_string())]
}

macro_rules! metrics {
    ($($f:ident : $t:ty = $init:expr, $name:literal, $help:literal;)*) => {
        pub struct Metrics { registry: Mutex<Registry>, $(pub $f: $t),* }
        impl Default for Metrics {
            fn default() -> Self {
                let mut r = Registry::with_prefix("sluice");
                $(let $f: $t = $init; r.register($name, $help, $f.clone());)*
                Self { registry: Mutex::new(r), $($f),* }
            }
        }
    };
}

// Labels are limited to configured names and fixed vocabularies. The client
// library appends `_total` to counters.
metrics! {
    requests: CounterVec = Default::default(), "requests", "Finished requests by model and status";
    active: Gauge = Default::default(), "requests_active", "Requests being processed";
    streams: Gauge = Default::default(), "streams_active", "Open client streams";
    queued: Gauge = Default::default(), "queue_depth", "Requests waiting for admission";
    duration: HistVec = Family::new_with_constructor(slow_hist as fn() -> Histogram), "request_duration_seconds", "End-to-end duration";
    routing: Histogram = fast_hist(), "routing_duration_seconds", "Classification and model selection";
    overhead: Histogram = fast_hist(), "gateway_overhead_seconds", "Gateway processing before dispatch, excluding storage and upstream";
    accounting: Histogram = slow_hist(), "accounting_duration_seconds", "Durable budget reservation latency";
    queue: Histogram = slow_hist(), "queue_duration_seconds", "Time waiting for admission";
    ttft: HistVec = Family::new_with_constructor(slow_hist as fn() -> Histogram), "ttft_seconds", "Upstream time to first token";
    interruptions: CounterVec = Default::default(), "stream_interruptions", "Streams broken after output began";
    input_tokens: CounterVec = Default::default(), "input_tokens", "Settled input tokens";
    output_tokens: CounterVec = Default::default(), "output_tokens", "Settled output tokens";
    reasoning_tokens: CounterVec = Default::default(), "reasoning_tokens", "Settled reasoning tokens";
    cost: Family<Labels, Counter<f64, AtomicU64>> = Default::default(), "cost_microunits", "Settled cost in millionths of the budget currency";
    budget_rejections: CounterVec = Default::default(), "budget_rejections", "Attempts refused by a budget";
    budget_reserved: FloatGauge = Default::default(), "budget_reserved_microunits", "Unresolved reservations";
    budget_ratio: Family<Labels, FloatGauge> = Default::default(), "budget_utilization_ratio", "Used plus reserved over limit, for global limits";
    provider_errors: CounterVec = Default::default(), "provider_errors", "Failed attempts by provider and class";
    retries: CounterVec = Default::default(), "provider_retries", "Repeat attempts on the same model";
    failovers: CounterVec = Default::default(), "provider_failovers", "Attempts moved to another model";
    hedges: Counter = Default::default(), "hedged_attempts", "Speculative second attempts";
    breaker: Family<Labels, Gauge> = Default::default(), "circuit_breaker_state", "0 closed, 1 half-open, 2 open, 3 disabled";
    cache_hits: CounterVec = Default::default(), "cache_hits", "Response cache hits";
    cache_misses: Counter = Default::default(), "cache_misses", "Response cache misses";
    tokens_saved: Counter = Default::default(), "context_tokens_saved", "Tokens removed by compaction";
    tool_calls: CounterVec = Default::default(), "tool_calls", "Gateway-executed tool calls by server and outcome";
    tool_rejections: CounterVec = Default::default(), "tool_rejections", "Tool calls refused by policy";
    schema_repairs: CounterVec = Default::default(), "schema_repairs", "Structured output repairs by stage and outcome";
    reloads: CounterVec = Default::default(), "config_reload", "Configuration reloads by result";
    dropped: CounterVec = Default::default(), "telemetry_dropped", "Telemetry records discarded under pressure";
    auth_failures: Counter = Default::default(), "auth_failures", "Rejected credentials";
    db_backlog: Gauge = Default::default(), "database_backlog", "Jobs waiting for the database writer";
    db_errors: Counter = Default::default(), "database_errors", "Failed accounting writes";
    rss: Gauge = Default::default(), "process_resident_memory_bytes", "Resident memory";
}

impl Metrics {
    pub fn render(&self) -> String {
        let mut s = String::new();
        let _ = encode(&mut s, &self.registry.lock().unwrap_or_else(|p| p.into_inner()));
        s
    }
}

/// (resident bytes, cumulative CPU seconds) of this process.
pub fn process_usage() -> (u64, f64) {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        // Fields after the parenthesized command name, which may contain spaces.
        let f: Vec<&str> = stat.rsplit(')').next().unwrap_or_default().split_whitespace().collect();
        let n = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        // SAFETY: sysconf has no preconditions.
        let (tick, page) = unsafe { (libc::sysconf(libc::_SC_CLK_TCK), libc::sysconf(libc::_SC_PAGESIZE)) };
        (n(21) * page.max(1) as u64, (n(11) + n(12)) as f64 / tick.max(1) as f64)
    }
    #[cfg(not(target_os = "linux"))]
    (0, 0.0)
}

#[derive(Debug, Clone, Serialize)]
pub struct Span {
    pub name: &'static str,
    pub start_us: u64,
    pub duration_us: u64,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub attributes: Value,
}

/// Collects the spans of one request.
pub struct Trace {
    pub id: String,
    pub parent: Option<String>,
    pub start_ms: i64,
    started: Instant,
    spans: Mutex<Vec<Span>>,
}

impl Trace {
    pub fn new(traceparent: Option<&str>, start_ms: i64) -> Self {
        let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit()) && s.bytes().any(|b| b != b'0');
        let p: Vec<&str> = traceparent.unwrap_or_default().split('-').collect();
        let (id, parent) = match p[..] {
            [_, t, s, _] if hex(t, 32) && hex(s, 16) => (t.to_lowercase(), Some(s.to_lowercase())),
            _ => (uuid_hex(), None),
        };
        Self { id, parent, start_ms, started: Instant::now(), spans: Default::default() }
    }
    pub fn add(&self, name: &'static str, from: Instant, attributes: Value) {
        self.spans.lock().unwrap_or_else(|p| p.into_inner()).push(Span {
            name,
            start_us: from.saturating_duration_since(self.started).as_micros() as u64,
            duration_us: from.elapsed().as_micros() as u64,
            attributes,
        });
    }
    pub fn spans(&self) -> Vec<Span> {
        self.spans.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
    pub fn started(&self) -> Instant {
        self.started
    }
}

fn uuid_hex() -> String {
    let id = sluice_core::new_id("t");
    id[2..].to_string()
}

struct Finished {
    trace: Arc<Trace>,
    duration: Duration,
    attributes: Value,
    ok: bool,
}

pub struct Exporter(Option<mpsc::Sender<Finished>>, f64);

impl Exporter {
    pub fn start(cfg: &Cfg, http: reqwest::Client, metrics: Arc<Metrics>) -> Self {
        let Some(base) = cfg.otlp_endpoint.clone().filter(|_| cfg.enabled) else { return Self(None, 0.0) };
        let (tx, mut rx) = mpsc::channel::<Finished>(cfg.span_queue.max(1));
        let url = format!("{}/v1/traces", base.trim_end_matches('/'));
        tokio::spawn(async move {
            let mut batch = vec![];
            while rx.recv_many(&mut batch, 128).await > 0 {
                let n = batch.len() as u64;
                let body = otlp(&batch);
                batch.clear();
                let r = http.post(&url).timeout(Duration::from_secs(10)).json(&body).send().await;
                if !r.is_ok_and(|r| r.status().is_success()) {
                    metrics.dropped.get_or_create(&l1("kind", "span")).inc_by(n);
                }
                // Lets traffic accumulate into larger batches.
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
        Self(Some(tx), cfg.otlp_sample_ratio)
    }

    pub fn export(&self, trace: Arc<Trace>, attributes: Value, ok: bool, metrics: &Metrics) {
        let Some(tx) = &self.0 else { return };
        // Trace-ID based sampling keeps decisions consistent across services.
        let bucket = u32::from_str_radix(&trace.id[24..], 16).unwrap_or(0) as f64 / u32::MAX as f64;
        if bucket > self.1 {
            return;
        }
        let duration = trace.elapsed();
        if tx.try_send(Finished { trace, duration, attributes, ok }).is_err() {
            metrics.dropped.get_or_create(&l1("kind", "span")).inc();
        }
    }
}

fn attrs(v: &Value) -> Value {
    v.as_object()
        .into_iter()
        .flatten()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| {
            let val = match v {
                Value::Bool(b) => json!({ "boolValue": b }),
                Value::Number(n) if n.is_f64() => json!({ "doubleValue": n }),
                Value::Number(n) => json!({"intValue": n.to_string()}),
                Value::String(s) => json!({ "stringValue": s }),
                other => json!({"stringValue": other.to_string()}),
            };
            json!({"key": k, "value": val})
        })
        .collect()
}

fn otlp(batch: &[Finished]) -> Value {
    let mut spans = vec![];
    for f in batch {
        let t = &f.trace;
        let base = t.start_ms as u128 * 1_000_000;
        let root = uuid_hex()[16..].to_string();
        let mut r = json!({"traceId": t.id, "spanId": root, "name": "sluice.request", "kind": 2,
            "startTimeUnixNano": base.to_string(), "endTimeUnixNano": (base + f.duration.as_nanos()).to_string(),
            "attributes": attrs(&f.attributes), "status": {"code": if f.ok { 1 } else { 2 }}});
        if let Some(p) = &t.parent {
            r["parentSpanId"] = json!(p);
        }
        spans.push(r);
        for s in t.spans() {
            let a = base + s.start_us as u128 * 1000;
            spans.push(
                json!({"traceId": t.id, "spanId": uuid_hex()[16..].to_string(), "parentSpanId": root, "name": format!("sluice.{}", s.name),
                "kind": if s.name == "upstream" { 3 } else { 1 }, "startTimeUnixNano": a.to_string(),
                "endTimeUnixNano": (a + s.duration_us as u128 * 1000).to_string(), "attributes": attrs(&s.attributes)}),
            );
        }
    }
    json!({"resourceSpans": [{"resource": {"attributes": attrs(&json!({"service.name": "sluice", "service.version": env!("CARGO_PKG_VERSION")}))},
        "scopeSpans": [{"scope": {"name": "sluice"}, "spans": spans}]}]})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_metric_names() {
        let m = Metrics::default();
        m.requests.get_or_create(&l2("model", "a/b", "status", "ok")).inc();
        m.cost.get_or_create(&l1("model", "a/b")).inc_by(1.5);
        let t = m.render();
        for n in [
            "sluice_requests_total{",
            "sluice_requests_active",
            "sluice_routing_duration_seconds_bucket",
            "sluice_cost_microunits_total{",
            "sluice_budget_reserved_microunits",
        ] {
            assert!(t.contains(n), "{n}\n{t}");
        }
    }

    #[test]
    fn traceparent() {
        let t = Trace::new(Some("00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01"), 0);
        assert_eq!((t.id.as_str(), t.parent.as_deref()), ("4bf92f3577b34da6a3ce929d0e0e4736", Some("00f067aa0ba902b7")));
        for bad in ["", "garbage", "00-00000000000000000000000000000000-00f067aa0ba902b7-01"] {
            let t = Trace::new(Some(bad), 0);
            assert!(t.id.len() == 32 && t.parent.is_none());
        }
    }
}
