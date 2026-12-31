//! `sluice benchmark` and `sluice chaos test`. Both start a private gateway
//! process against an in-process mock provider; nothing external is contacted.

use crate::output::Out;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use sluice_testkit::load::{Host, Stage, Target, process, stage};
use sluice_testkit::{Fault, Mock};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(clap::Args)]
pub struct BenchArgs {
    /// Highest concurrency; stages below it still run.
    #[arg(long, default_value_t = 1000)]
    max_concurrency: usize,
    #[arg(long, default_value_t = 2)]
    seconds_per_stage: u64,
    /// storage.synchronous for the run: full or normal
    #[arg(long, default_value = "full")]
    sync: String,
    /// Also write the results as JSON.
    #[arg(long)]
    report: Option<PathBuf>,
    /// Where the temporary database lives. Use a real disk: tmpfs hides sync cost.
    #[arg(long, default_value = ".")]
    data_dir: PathBuf,
}

struct Gateway {
    child: Child,
    api: String,
    admin: String,
    key: String,
    dir: PathBuf,
    http: reqwest::Client,
    ready_after: Duration,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Removes the scratch directory even when a run fails.
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(parent: &std::path::Path) -> Result<Scratch> {
    let d = parent.canonicalize()?.join(format!(".{}", sluice_core::new_id("sluice-bench")));
    std::fs::create_dir(&d).with_context(|| format!("cannot create {}", d.display()))?;
    Ok(Scratch(d))
}

fn spawn(dir: &std::path::Path) -> Result<(Child, String, String, Duration)> {
    use std::io::BufRead;
    let t = Instant::now();
    let mut child = Command::new(std::env::current_exe()?)
        .arg("serve")
        .arg("--config")
        .arg(dir.join("sluice.toml"))
        .env_remove("SLUICE_LOG")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let err = child.stderr.take().ok_or_else(|| anyhow!("no stderr"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    // Keeps draining so the gateway never blocks on its log pipe.
    std::thread::spawn(move || {
        for l in std::io::BufReader::new(err).lines().map_while(Result::ok) {
            let _ = tx.send(l);
        }
    });
    let mut seen = vec![];
    while let Ok(l) = rx.recv_timeout(Duration::from_secs(15)) {
        let v: Value = serde_json::from_str(&l).unwrap_or_default();
        if let (Some(a), Some(m)) = (v["api"].as_str(), v["admin"].as_str()) {
            return Ok((child, format!("http://{a}"), format!("http://{m}"), t.elapsed()));
        }
        seen.push(l);
    }
    let _ = child.kill();
    let _ = child.wait();
    bail!("the gateway did not start:\n{}", seen.join("\n"))
}

async fn gateway(dir: PathBuf, config: &str) -> Result<Gateway> {
    std::fs::write(dir.join("sluice.toml"), config)?;
    let cfg = sluice_config::load_str(config, &[], &[])?.config;
    let store = crate::local::store(&cfg)?;
    store.put_tenant(serde_json::from_value(json!({"id": "default", "enabled": true, "display_name": ""}))?, 0).await?;
    let (_, key) = store.create_key(serde_json::from_value(json!({"role": "super_admin"}))?, crate::local::now()).await?;
    drop(store);
    let (child, api, admin, ready_after) = spawn(&dir)?;
    let http = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(30)).build()?;
    Ok(Gateway { child, api, admin, key, dir, http, ready_after })
}

fn config(dir: &std::path::Path, mock: &str, extra: &str, models: &[&str]) -> String {
    let models: String = models
        .iter()
        .map(|m| {
            format!("[[models]]\nid = \"mock/{m}\"\ncontext_window = 100000\nmax_output_tokens = 4096\npricing = {{ input = \"1.00\", output = \"2.00\" }}\ncapabilities = [\"tools\", \"streaming\", \"json_mode\", \"json_schema\"]\nquality = 0.8\n")
        })
        .collect();
    format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nadmin_listen = \"127.0.0.1:0\"\nmetrics_listen = \"127.0.0.1:0\"\nmax_concurrent_requests = 2048\nmax_queue_size = 2048\nrequest_timeout_ms = 20000\ngraceful_shutdown_seconds = 2\n\
         [storage]\npath = \"{}/bench.db\"\n[telemetry]\nlog_level = \"warn,sluice_server::serve=info\"\n[cache]\nenabled = true\n\
         [providers.mock]\ntype = \"openai-compatible\"\nbase_url = \"{mock}\"\napi_key_optional = true\nmax_concurrency = 4096\nmax_idle_connections = 1024\n{extra}\n{models}",
        dir.display()
    )
}

fn body(model: &str, extra: Value) -> Value {
    let mut b = json!({"model": model, "messages": [{"role": "user", "content": "hello"}], "max_tokens": 64});
    for (k, v) in extra.as_object().into_iter().flatten() {
        b[k] = v.clone();
    }
    b
}

/// Upper-bound quantile from a Prometheus histogram, in milliseconds.
fn quantile(metrics: &str, name: &str, q: f64) -> Option<f64> {
    let rows: Vec<(f64, f64)> = metrics
        .lines()
        .filter_map(|l| {
            let r = l.strip_prefix(name)?.strip_prefix("_bucket{le=\"")?;
            let (le, n) = r.split_once("\"}")?;
            Some((if le == "+Inf" { f64::INFINITY } else { le.parse().ok()? }, n.split_whitespace().next()?.parse().ok()?))
        })
        .collect();
    let total = rows.last()?.1;
    rows.iter().find(|r| total > 0.0 && r.1 >= total * q).map(|r| r.0 * 1000.0)
}

fn sh(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

pub async fn benchmark(a: BenchArgs, out: Out) -> Result<i32> {
    sluice_server::init_crypto();
    if cfg!(debug_assertions) {
        out.note("warning: this is a debug build; results will be several times slower than a release build");
    }
    let before = Host::read();
    if before.mem_used_percent > 75.0 {
        bail!("host memory is already {:.0}% used; not starting", before.mem_used_percent);
    }
    let dir = scratch(&a.data_dir)?;
    let mock = Mock::with("127.0.0.1:0", 20, false).await?;
    mock.set("slow", Fault::SlowTokens { ms: 100 });
    let g = gateway(
        dir.0.clone(),
        &config(&dir.0, &mock.url, "", &["fast", "slow"]).replace("[telemetry]", &format!("synchronous = \"{}\"\n[telemetry]", a.sync)),
    )
    .await?;
    let pid = g.child.id();
    out.note(&format!("gateway ready in {:?}; measuring idle use", g.ready_after));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let i0 = process(pid).ok_or_else(|| anyhow!("cannot read process statistics; this benchmark needs Linux"))?;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let i1 = process(pid).ok_or_else(|| anyhow!("the gateway exited"))?;
    let idle = json!({"rss_mb": i1.0, "cpu_percent": (i1.1 - i0.1) / 4.0 * 100.0, "startup_ms": g.ready_after.as_millis() as u64});

    let time = Duration::from_secs(a.seconds_per_stage);
    let url = format!("{}/v1/chat/completions", g.api);
    let via = |b: Value| Target { url: url.clone(), key: g.key.clone(), body: b, pid: Some(pid) };
    let unary = body("mock/fast", json!({"temperature": 1}));
    let mut stages: Vec<Stage> = vec![];
    let direct_stream =
        Target { url: format!("{}/chat/completions", mock.url), key: "x".into(), body: body("fast", json!({"stream": true})), pid: None };
    let direct = Target { url: format!("{}/chat/completions", mock.url), key: "x".into(), body: body("fast", json!({})), pid: None };
    stages.push(stage("direct to mock", &direct, 1, time).await);
    stages.push(stage("direct stream", &direct_stream, 1, time).await);
    let plan: [(&str, Value); 3] = [
        ("chat", unary.clone()),
        ("stream", body("mock/fast", json!({"temperature": 1, "stream": true}))),
        ("cached", body("mock/fast", json!({"temperature": 0}))),
    ];
    let show = |s: &Stage| {
        out.note(&format!(
            "{:<16} c={:<5} {:>8.0} req/s  p50 {:>7.2}  p95 {:>7.2}  p99 {:>7.2} ms  errors {}  host cpu {:>3.0}%  rss {:>5.1} MB{}",
            s.scenario,
            s.concurrency,
            s.rps,
            s.p50_ms,
            s.p95_ms,
            s.p99_ms,
            s.errors,
            s.host_cpu_percent,
            s.gateway_rss_mb.unwrap_or(0.0),
            s.stopped_because.as_ref().map(|w| format!("  stopped: {w}")).unwrap_or_default()
        ))
    };
    stages.iter().for_each(show);
    let mut light = String::new();
    for (name, b) in plan {
        for c in [1, 10, 25, 50, 100, 250, 500, 1000].into_iter().filter(|c| *c <= a.max_concurrency) {
            // Cache hits only need a few points.
            if name == "cached" && ![1, 100].contains(&c) {
                continue;
            }
            let s = stage(name, &via(b.clone()), c, time).await;
            show(&s);
            let stop = s.stopped_because.is_some();
            stages.push(s);
            if name == "chat" && c == 10 {
                // Histogram before saturation, so it reflects processing rather
                // than CPU contention with the load generator.
                light = metrics(&g).await?;
            }
            if stop {
                break;
            }
        }
    }
    // Every stream lasts two seconds, so the concurrency is really held open.
    let s = stage(
        "held streams",
        &via(body("mock/slow", json!({"temperature": 1, "stream": true}))),
        a.max_concurrency,
        Duration::from_secs(5),
    )
    .await;
    show(&s);
    stages.push(s);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = process(pid).map(|p| p.0);
    let q = |n: &str| json!({"p50": quantile(&light, n, 0.5), "p95": quantile(&light, n, 0.95), "p99": quantile(&light, n, 0.99)});
    let cpu = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let report = json!({
        "generated_at": crate::output::time(crate::local::now()),
        "environment": {
            "cpu": cpu.lines().find(|l| l.starts_with("model name")).and_then(|l| l.split(": ").nth(1)), "cores": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
            "memory_used_percent_before": before.mem_used_percent, "os": sh("uname", &["-sr"]), "rustc": sh("rustc", &["--version"]), "git_revision": sh("git", &["rev-parse", "--short", "HEAD"]),
            "build": if cfg!(debug_assertions) { "debug" } else { "release" }, "sync": a.sync, "note": "load generator, mock provider, and gateway share this host",
        },
        "idle": idle, "rss_mb_after_load": after,
        "internal_ms_upper_bounds": {"gateway_overhead_excluding_storage": q("sluice_gateway_overhead_seconds"), "routing": q("sluice_routing_duration_seconds"), "budget_reservation_durable": q("sluice_accounting_duration_seconds")},
        "stages": stages,
    });
    if let Some(p) = &a.report {
        std::fs::write(p, serde_json::to_string_pretty(&report)?)?;
        out.note(&format!("report written to {}", p.display()));
    }
    if a.report.is_none() || out.format == crate::output::Format::Json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(0)
}

async fn metrics(g: &Gateway) -> Result<String> {
    Ok(g.http.get(format!("{}/metrics", g.admin)).bearer_auth(&g.key).send().await?.text().await?)
}

// ---- chaos -----------------------------------------------------------------

type Check = Result<String, String>;

struct Lab {
    g: Gateway,
    mock: Mock,
}

macro_rules! ensure {
    ($c:expr, $($m:tt)*) => { if !$c { return Err(format!($($m)*)); } };
}

fn es(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl Lab {
    async fn chat(&self, model: &str, extra: Value) -> Result<(u16, String), String> {
        let r = self
            .g
            .http
            .post(format!("{}/v1/chat/completions", self.g.api))
            .bearer_auth(&self.g.key)
            .json(&body(model, extra))
            .send()
            .await
            .map_err(es)?;
        Ok((r.status().as_u16(), r.text().await.map_err(es)?))
    }
    async fn stream(&self, model: &str) -> Result<(u16, String), String> {
        self.chat(model, json!({"stream": true})).await
    }
    async fn admin(&self, method: reqwest::Method, path: &str, b: Value) -> Result<Value, String> {
        let r = self
            .g
            .http
            .request(method, format!("{}/admin/v1{path}", self.g.admin))
            .bearer_auth(&self.g.key)
            .json(&b)
            .send()
            .await
            .map_err(es)?;
        r.json().await.map_err(es)
    }
    async fn get(&self, path: &str) -> Result<Value, String> {
        self.admin(reqwest::Method::GET, path, json!({})).await
    }
    /// Money string to nano-units.
    async fn ledger(&self) -> Result<(i64, i64, i64), String> {
        let v = self.get("/usage?group=total").await?;
        let r = &v["data"][0];
        let m = |k: &str| r[k].as_str().and_then(|s| s.parse::<sluice_core::Money>().ok()).map_or(0, |m| m.0);
        Ok((m("settled"), m("unresolved"), r["attempts"].as_i64().unwrap_or(0)))
    }
    async fn settle(&self) -> Result<(), String> {
        for _ in 0..300 {
            if self.get("/requests/live").await?["data"].as_array().is_some_and(|a| a.is_empty()) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err("requests never finished".into())
    }
    async fn reset(&self) -> Result<(), String> {
        for b in self.get("/circuits").await?["data"].as_array().into_iter().flatten() {
            self.admin(reqwest::Method::POST, "/circuits/reset", json!({"key": b["key"]})).await?;
        }
        Ok(())
    }
}

const SCENARIOS: [&str; 22] = [
    "baseline",
    "slow-first-token",
    "slow-tokens",
    "rate-limited",
    "quota-exhausted",
    "server-error-failover",
    "breaker-opens",
    "connection-dropped",
    "stream-interrupted",
    "truncated-json",
    "invalid-tool-call",
    "missing-usage",
    "duplicate-finish",
    "bad-credential",
    "hung-upstream",
    "client-disconnect",
    "invalid-structured-output",
    "cache-stampede",
    "budget-contention",
    "bad-reload-under-load",
    "provider-disabled",
    "kill-and-recover",
];

async fn scenario(name: &str, l: &mut Lab) -> Check {
    let status = |code, m: &str, ra: Option<&str>| Fault::Status { code, message: m.into(), retry_after: ra.map(String::from) };
    let m = format!("mock/{name}");
    let (_, _, a0) = l.ledger().await?;
    let h0 = l.mock.hits();
    let hits = |l: &Lab| l.mock.hits() - h0;
    match name {
        "baseline" => {
            let (s, t) = l.stream(&m).await?;
            ensure!(s == 200 && t.contains("[DONE]"), "{s} {t}");
            Ok("completed and settled".into())
        }
        "slow-first-token" => {
            l.mock.set(name, Fault::SlowFirstToken { ms: 800 });
            let (s, _) = l.chat(&m, json!({})).await?;
            ensure!(s == 200 && hits(l) == 1, "status {s}, {} attempts", hits(l));
            Ok("waited without retrying".into())
        }
        "slow-tokens" => {
            l.mock.set(name, Fault::SlowTokens { ms: 100 });
            let (s, t) = l.stream(&m).await?;
            ensure!(s == 200 && t.contains("[DONE]"), "{s}");
            Ok("stream completed".into())
        }
        "rate-limited" => {
            l.mock.set(name, status(429, "slow down", Some("60")));
            let (s, _) = l.chat(&m, json!({})).await?;
            let (s2, _) = l.chat(&m, json!({})).await?;
            ensure!(s == 429 && s2 == 429 && hits(l) == 1, "{s} {s2}, {} hits", hits(l));
            Ok("cooldown honoured; no second probe".into())
        }
        "quota-exhausted" => {
            l.mock.set(name, status(429, "quota exceeded for this month", None));
            let (s, t) = l.chat(&format!("alias-{name}"), json!({})).await?;
            ensure!(s == 200 && t.contains("backup"), "{s} {t}");
            Ok("moved to the next model".into())
        }
        "server-error-failover" => {
            l.mock.set(name, status(500, "boom", None));
            let (s, t) = l.chat(&format!("alias-{name}"), json!({})).await?;
            ensure!(s == 200 && t.contains("backup"), "{s} {t}");
            Ok("failed over before output".into())
        }
        "breaker-opens" => {
            l.mock.set(name, status(503, "down", None));
            for _ in 0..8 {
                l.chat(&m, json!({})).await?;
            }
            let n = hits(l);
            for _ in 0..5 {
                l.chat(&m, json!({})).await?;
            }
            ensure!(hits(l) == n && n < 16, "{} hits after opening at {n}", hits(l));
            Ok(format!("opened after {n} attempts"))
        }
        "connection-dropped" => {
            l.mock.set(name, Fault::Disconnect);
            let (s, _) = l.chat(&m, json!({})).await?;
            ensure!(s == 502 && hits(l) <= 3, "{s}, {} attempts", hits(l));
            Ok(format!("{} bounded attempts, then a structured error", hits(l)))
        }
        "stream-interrupted" => {
            l.mock.set(name, Fault::Interrupt { after: 2 });
            let (_, t) = l.stream(&format!("alias-{name}")).await?;
            ensure!(t.contains("stream_interrupted") && !t.contains("backup") && !t.contains("[DONE]"), "{t}");
            Ok("error event; generation not switched".into())
        }
        "truncated-json" => {
            l.mock.set(name, Fault::TruncatedJson);
            let (_, t) = l.stream(&m).await?;
            ensure!(t.contains("stream_interrupted"), "{t}");
            Ok("reported as interrupted".into())
        }
        "invalid-tool-call" => {
            l.mock.script(name, [Fault::InvalidToolCall]);
            l.mock.set(name, Fault::ToolCall { name: "f".into(), arguments: "{}".into() });
            let (s, t) =
                l.chat(&m, json!({"tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}]})).await?;
            ensure!(s == 200 && t.contains("\"arguments\":\"{}\"") && hits(l) == 2, "{s} {t}");
            Ok("malformed call retried, valid one returned".into())
        }
        "missing-usage" => {
            l.mock.set(name, Fault::MissingUsage);
            let u0 = l.ledger().await?.1;
            let (s, _) = l.chat(&m, json!({})).await?;
            l.settle().await?;
            let u1 = l.ledger().await?.1;
            ensure!(s == 200 && u1 > u0, "{s} {u0} {u1}");
            Ok("full reservation stays counted".into())
        }
        "duplicate-finish" => {
            l.mock.set(name, Fault::DuplicateFinish);
            let (_, t) = l.stream(&m).await?;
            let n = t.matches("\"finish_reason\":\"stop\"").count();
            ensure!(n == 1, "{n} finish events");
            Ok("one finish event".into())
        }
        "bad-credential" => {
            l.mock.set(name, status(401, "invalid api key", None));
            let (s, t) = l.chat(&m, json!({})).await?;
            ensure!(s >= 500 && hits(l) == 1, "{s}, {} attempts: {t}", hits(l));
            Ok("not retried; credential paused".into())
        }
        "hung-upstream" => {
            l.mock.set(name, Fault::Hang);
            let t = Instant::now();
            let (s, _) = l.chat(&m, json!({})).await?;
            ensure!(s == 504 && t.elapsed() < Duration::from_secs(12), "{s} after {:?}", t.elapsed());
            Ok(format!("deadline enforced after {:.1?}", t.elapsed()))
        }
        "client-disconnect" => {
            l.mock.set(name, Fault::SlowTokens { ms: 300 });
            let mut open = vec![];
            for i in 0..20 {
                let b = body(&m, json!({"stream": true, "user": i.to_string()}));
                let mut r =
                    l.g.http.post(format!("{}/v1/chat/completions", l.g.api)).bearer_auth(&l.g.key).json(&b).send().await.map_err(es)?;
                r.chunk().await.map_err(es)?;
                open.push(r);
            }
            drop(open);
            l.settle().await?;
            for _ in 0..100 {
                if l.mock.open.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                    return Ok("20 upstream streams cancelled".into());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err("upstream streams are still open".into())
        }
        "invalid-structured-output" => {
            l.mock.set(name, Fault::Text { text: "not json".into() });
            let (s, t) = l.chat(&m, json!({"response_format": {"type": "json_object"}})).await?;
            ensure!(s == 422 && t.contains("schema_validation_failed") && hits(l) <= 3, "{s} {t}");
            Ok(format!("refused after {} attempts", hits(l)))
        }
        "cache-stampede" => {
            l.mock.set(name, Fault::SlowFirstToken { ms: 200 });
            let rs = futures_util::future::join_all((0..50).map(|_| l.chat(&m, json!({"temperature": 0})))).await;
            ensure!(rs.iter().all(|r| r.as_ref().is_ok_and(|r| r.0 == 200)) && hits(l) == 1, "{} upstream calls", hits(l));
            Ok("50 identical requests, 1 upstream call".into())
        }
        "budget-contention" => {
            let (s0, u0, _) = l.ledger().await?;
            // Leaves room for about ten attempts at their maximum cost.
            let limit = sluice_core::Money(s0 + u0 + 2_000_000);
            let b = l.admin(reqwest::Method::POST, "/budgets", json!({"scope": "global", "window": "total", "limit": limit})).await?;
            let rs = futures_util::future::join_all((0..200).map(|i| l.chat(&m, json!({"user": i.to_string(), "temperature": 1})))).await;
            l.settle().await?;
            let (s1, u1, _) = l.ledger().await?;
            let ok = rs.iter().filter(|r| r.as_ref().is_ok_and(|r| r.0 == 200)).count();
            let refused = rs.iter().filter(|r| r.as_ref().is_ok_and(|r| r.0 == 402)).count();
            l.admin(reqwest::Method::DELETE, &format!("/budgets/{}", b["id"].as_str().unwrap_or_default()), json!({})).await?;
            ensure!(
                s1 + u1 <= limit.0 && ok + refused == 200 && refused > 0,
                "spent {} of {}; ok {ok}, refused {refused}",
                s1 + u1,
                limit.0
            );
            Ok(format!("200 concurrent requests: {ok} served, {refused} refused, limit held"))
        }
        "bad-reload-under-load" => {
            let path = l.g.dir.join("sluice.toml");
            let good = std::fs::read_to_string(&path).map_err(es)?;
            let load = futures_util::future::join_all((0..40).map(|i| l.chat(&m, json!({"user": i.to_string(), "temperature": 1}))));
            let break_it = async {
                std::fs::write(&path, "[server\nbroken").map_err(es)?;
                let r = l.admin(reqwest::Method::POST, "/config/reload", json!({})).await?;
                std::fs::write(&path, &good).map_err(es)?;
                Ok::<_, String>(r)
            };
            let (rs, r) = tokio::join!(load, break_it);
            let r = r?;
            ensure!(r["error"].is_object(), "broken configuration was accepted: {r}");
            ensure!(rs.iter().all(|r| r.as_ref().is_ok_and(|r| r.0 == 200)), "requests failed during reload");
            Ok("rejected; traffic unaffected".into())
        }
        "provider-disabled" => {
            l.admin(reqwest::Method::POST, "/providers/mock/disable", json!({})).await?;
            let (s, _) = l.chat(&m, json!({})).await?;
            let n = hits(l);
            l.admin(reqwest::Method::POST, "/providers/mock/enable", json!({})).await?;
            ensure!(s == 503 && n == 0, "{s}, {n} calls");
            Ok("no calls while disabled".into())
        }
        "kill-and-recover" => {
            l.mock.set(name, Fault::SlowTokens { ms: 500 });
            let mut open = vec![];
            for i in 0..10 {
                let b = body(&m, json!({"stream": true, "user": i.to_string()}));
                let mut r =
                    l.g.http.post(format!("{}/v1/chat/completions", l.g.api)).bearer_auth(&l.g.key).json(&b).send().await.map_err(es)?;
                r.chunk().await.map_err(es)?;
                open.push(r);
            }
            let before = l.ledger().await?;
            // SIGKILL: no chance to settle or flush.
            l.g.child.kill().map_err(es)?;
            l.g.child.wait().map_err(es)?;
            let (child, api, admin, _) = spawn(&l.g.dir).map_err(es)?;
            (l.g.child, l.g.api, l.g.admin) = (child, api, admin);
            let after = l.ledger().await?;
            ensure!(after == before, "ledger changed across the crash: {before:?} -> {after:?}");
            let v = l.admin(reqwest::Method::POST, "/budgets/verify", json!({})).await?;
            ensure!(v["ok"] == true, "{v}");
            let held = l.get("/budgets/unresolved?limit=1000").await?["data"]
                .as_array()
                .map_or(0, |a| a.iter().filter(|r| r["state"] == "uncertain").count());
            ensure!(held >= 10, "only {held} uncertain reservations");
            ensure!(after.2 >= a0 + 10, "attempts were lost");
            Ok("10 in-flight attempts recovered as uncertain; counters match".into())
        }
        other => Err(format!("unknown scenario {other}")),
    }
}

pub async fn chaos(only: Option<String>, out: Out) -> Result<i32> {
    sluice_server::init_crypto();
    let dir = scratch(&std::env::temp_dir())?;
    let mock = Mock::with("127.0.0.1:0", 5, false).await?;
    let mut models = SCENARIOS.to_vec();
    models.push("backup");
    let aliases: String = SCENARIOS
        .iter()
        .map(|s| format!("[aliases.alias-{s}]\nstrategy = \"priority\"\nmodels = [\"mock/{s}\", \"mock/backup\"]\n"))
        .collect();
    // The backup must rank last within each alias.
    let cfg = config(&dir.0, &mock.url, "timeout_ms = 4000\n[retry]\ninitial_backoff_ms = 10\nmax_backoff_ms = 50\n", &models)
        .replace("id = \"mock/backup\"", "id = \"mock/backup\"\npriority = -1")
        + &aliases;
    let mut lab = Lab { g: gateway(dir.0.clone(), &cfg).await?, mock };
    let mut rows = vec![];
    for name in SCENARIOS.into_iter().filter(|s| only.as_ref().is_none_or(|o| s.contains(o.as_str()))) {
        let t = Instant::now();
        let mut r = scenario(name, &mut lab).await;
        // After every fault the books must balance and nothing may be stuck.
        let after = async {
            lab.settle().await?;
            let v = lab.admin(reqwest::Method::POST, "/budgets/verify", json!({})).await?;
            ensure!(v["ok"] == true, "budget counters diverged: {v}");
            lab.reset().await
        };
        if let Err(e) = after.await {
            r = Err(e);
        }
        let (ok, detail) = match &r {
            Ok(d) => (true, d.clone()),
            Err(e) => (false, e.clone()),
        };
        if out.format != crate::output::Format::Json {
            println!("{} {name:<26} {detail}", out.mark(ok));
        }
        rows.push(json!({"scenario": name, "ok": ok, "detail": detail, "ms": t.elapsed().as_millis() as u64}));
    }
    if rows.is_empty() {
        bail!("no scenario matches");
    }
    let failed = rows.iter().filter(|r| r["ok"] == false).count();
    if out.format == crate::output::Format::Json {
        println!("{}", serde_json::to_string_pretty(&json!({"passed": rows.len() - failed, "failed": failed, "data": rows}))?);
    } else {
        out.note(&format!("{} passed, {failed} failed", rows.len() - failed));
    }
    Ok(if failed == 0 { 0 } else { 7 })
}
