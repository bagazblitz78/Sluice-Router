use crate::output::{Format, Out, csv};
use crate::{bench, daemon, find_config, local};
use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};
use reqwest::Method;
use serde_json::{Value, json};
use std::path::PathBuf;

/// Intelligent routing. Controlled spending. Predictable AI.
#[derive(Parser)]
#[command(
    name = "sluice",
    version,
    after_help = "Exit codes: 0 success, 1 failure, 2 usage, 3 invalid configuration, 4 gateway unreachable, 5 not permitted, 6 not found, 7 a check failed."
)]
pub struct Cli {
    #[command(flatten)]
    g: Global,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Clone)]
struct Global {
    /// Configuration file. Defaults to $SLUICE_CONFIG, ./sluice.toml, then /etc/sluice/sluice.toml.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,
    /// Override a setting, e.g. --set budget.daily_limit=2.00
    #[arg(long = "set", global = true, value_name = "KEY=VALUE")]
    set: Vec<String>,
    /// Management URL. Defaults to server.admin_listen from the configuration.
    #[arg(long, global = true, env = "SLUICE_ADMIN_URL")]
    url: Option<String>,
    /// Admin key. Prefer the environment variable; arguments are visible to other users.
    #[arg(long, global = true, env = "SLUICE_ADMIN_KEY", hide_env_values = true)]
    key: Option<String>,
    /// Extra CA certificate for an HTTPS management URL.
    #[arg(long, global = true, env = "SLUICE_CA_CERT")]
    ca_cert: Option<PathBuf>,
    #[arg(short, long, global = true, value_enum, default_value = "table")]
    output: Format,
    #[arg(short, long, global = true)]
    quiet: bool,
    /// Print request URLs and timings to stderr.
    #[arg(short, long, global = true)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a configuration, a database, and the first admin key.
    Init {
        #[arg(default_value = "sluice.toml")]
        path: PathBuf,
        /// 9router, ollama, openai, or empty
        #[arg(long, default_value = "9router")]
        template: String,
    },
    /// Run the gateway in the foreground.
    Serve,
    Version,
    /// Health and activity of the running gateway.
    Status,
    /// Diagnose configuration, storage, and connectivity. Spends nothing.
    Doctor,
    #[command(subcommand)]
    Config(ConfigCmd),
    #[command(subcommand)]
    Provider(ProviderCmd),
    #[command(subcommand)]
    Model(ModelCmd),
    /// Explain routing without calling any provider.
    #[command(subcommand)]
    Route(RouteCmd),
    /// Manage API keys. Uses the local database unless an admin key is given.
    #[command(subcommand)]
    Key(KeyCmd),
    #[command(subcommand)]
    Budget(BudgetCmd),
    #[command(subcommand)]
    Usage(UsageCmd),
    #[command(subcommand)]
    Cost(CostCmd),
    #[command(subcommand)]
    Cache(CacheCmd),
    #[command(subcommand)]
    Circuit(CircuitCmd),
    #[command(subcommand)]
    Mcp(McpCmd),
    #[command(subcommand)]
    Trace(TraceCmd),
    #[command(subcommand)]
    Audit(AuditCmd),
    /// Re-run a captured request's routing. Never contacts providers or tools.
    Replay {
        request_id: String,
        /// Use today's configuration instead of the recorded one.
        #[arg(long)]
        current: bool,
    },
    /// Load-test this build against a local mock provider.
    Benchmark(bench::BenchArgs),
    #[command(subcommand)]
    Chaos(ChaosCmd),
    #[command(subcommand)]
    Database(DbCmd),
    /// Print a shell completion script.
    Completions {
        shell: clap_complete::Shell,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    Validate {
        file: Option<PathBuf>,
    },
    /// Effective configuration after environment overrides, secrets masked.
    Show,
    Reload,
    History,
    Rollback {
        version: i64,
    },
}
#[derive(Subcommand)]
enum ProviderCmd {
    List,
    /// Append a provider to the configuration file.
    Add {
        name: String,
        #[arg(long = "type")]
        kind: String,
        #[arg(long)]
        base_url: String,
        /// Name of the environment variable holding the key (not the key).
        #[arg(long)]
        api_key_env: Option<String>,
        #[arg(long)]
        discover: bool,
        #[arg(long)]
        local: bool,
        #[arg(long)]
        max_concurrency: Option<u32>,
    },
    Test {
        name: String,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Discover {
        name: String,
    },
}
#[derive(Subcommand)]
enum ModelCmd {
    List,
    Inspect {
        id: String,
    },
    /// Rediscover models from every enabled provider.
    Refresh,
    Enable {
        id: String,
    },
    Disable {
        id: String,
    },
    /// Measure a real model. Sends billable requests.
    Benchmark {
        id: String,
        #[arg(long, default_value_t = 3)]
        requests: u32,
        /// Required: confirms that this may cost money.
        #[arg(long)]
        yes: bool,
    },
}
#[derive(Subcommand)]
enum RouteCmd {
    Test {
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "default")]
        tenant: String,
    },
    /// Explain one Chat Completions request body.
    Explain {
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value = "default")]
        tenant: String,
    },
    /// Route every request in a JSON array or JSON Lines file.
    Simulate {
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value = "default")]
        tenant: String,
    },
}
#[derive(Subcommand)]
enum KeyCmd {
    Create {
        #[arg(long, default_value = "")]
        name: String,
        #[arg(long, default_value = "developer")]
        role: String,
        #[arg(long, default_value = "default")]
        tenant: String,
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        expires_days: Option<i64>,
        /// Model globs such as "ollama/*". Repeatable.
        #[arg(long)]
        allow_model: Vec<String>,
        /// inference, tools, or admin. Repeatable.
        #[arg(long)]
        scope: Vec<String>,
        #[arg(long)]
        free_only: bool,
        #[arg(long)]
        rpm: Option<u32>,
    },
    List,
    Revoke {
        id: String,
    },
    Rotate {
        id: String,
        /// Seconds the old key keeps working.
        #[arg(long, default_value_t = 0)]
        grace: i64,
    },
    /// Hash a key read from stdin, for [[static_keys]].
    Hash,
}
#[derive(Subcommand)]
enum BudgetCmd {
    Show,
    Set {
        #[arg(long, default_value = "global")]
        scope: String,
        #[arg(long, default_value = "*")]
        id: String,
        #[arg(long)]
        window: String,
        #[arg(long, default_value = "cost")]
        metric: String,
        #[arg(long)]
        limit: String,
        /// Warn instead of refusing.
        #[arg(long)]
        soft: bool,
    },
    Delete {
        id: String,
    },
    Freeze {
        #[arg(long, default_value = "frozen from the command line")]
        reason: String,
    },
    Unfreeze,
    /// List unresolved charges, or settle one.
    Reconcile {
        id: Option<String>,
        /// True cost; omit together with --release to refund.
        #[arg(long, conflicts_with = "release")]
        amount: Option<String>,
        #[arg(long)]
        release: bool,
    },
    /// Accept Redis state after data loss.
    AdoptRedis,
}
#[derive(Subcommand)]
enum UsageCmd {
    Today,
    Month,
    Export {
        #[arg(long, default_value = "model")]
        group: String,
        #[arg(long, default_value_t = 30)]
        days: i64,
        #[arg(long)]
        csv: bool,
    },
}
#[derive(Subcommand)]
enum CostCmd {
    Report {
        #[arg(long, default_value_t = 30)]
        days: i64,
    },
}
#[derive(Subcommand)]
enum CacheCmd {
    Stats,
    Clear,
}
#[derive(Subcommand)]
enum CircuitCmd {
    List,
    Reset { key: String },
}
#[derive(Subcommand)]
enum McpCmd {
    List,
    Inspect {
        server: String,
    },
    Approvals,
    Approve {
        id: String,
        #[arg(long, default_value_t = 1)]
        max_uses: i64,
    },
    Reject {
        id: String,
    },
    /// Accept a changed tool schema after reviewing it.
    Accept {
        server: String,
        tool: String,
    },
}
#[derive(Subcommand)]
enum TraceCmd {
    List {
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        status: Option<String>,
    },
    Inspect {
        request_id: String,
    },
}
#[derive(Subcommand)]
enum AuditCmd {
    List {
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    Verify,
}
#[derive(Subcommand)]
enum ChaosCmd {
    /// Inject faults into a private gateway instance and check invariants.
    Test {
        /// Run only scenarios whose name contains this text.
        #[arg(long)]
        only: Option<String>,
    },
}
#[derive(Subcommand)]
enum DbCmd {
    Migrate,
    /// Consistent online copy.
    Backup {
        file: PathBuf,
    },
    /// Replace the database. The gateway must be stopped; the old file is kept.
    Restore {
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
}

/// An error with a specific exit code.
#[derive(Debug)]
struct Exit(i32, String);
impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for Exit {}

struct Api {
    base: String,
    key: Option<String>,
    http: reqwest::Client,
    verbose: bool,
}

impl Api {
    fn new(g: &Global) -> Result<Self> {
        sluice_server::init_crypto();
        let base = match &g.url {
            Some(u) => u.trim_end_matches('/').to_string(),
            None => {
                let c = local::load(&find_config(g.config.clone()), &g.set)?.config;
                format!(
                    "{}://{}",
                    if c.server.tls.is_some() { "https" } else { "http" },
                    c.server.admin_listen.replace("0.0.0.0", "127.0.0.1")
                )
            }
        };
        let mut b = reqwest::Client::builder().no_proxy().timeout(std::time::Duration::from_secs(300));
        if let Some(p) = &g.ca_cert {
            b = b.tls_certs_merge([reqwest::Certificate::from_pem(&std::fs::read(p)?)?]);
        }
        Ok(Self { base, key: g.key.clone(), http: b.build()?, verbose: g.verbose })
    }
    async fn call(&self, m: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let url = format!("{}/admin/v1{path}", self.base);
        let t = std::time::Instant::now();
        let mut r = self.http.request(m.clone(), &url);
        if let Some(k) = &self.key {
            r = r.bearer_auth(k);
        }
        if m != Method::GET {
            r = r.json(&body.unwrap_or_else(|| json!({})));
        }
        let r = r.send().await.map_err(|e| {
            Exit(
                4,
                format!(
                    "cannot reach the gateway at {}: {}",
                    self.base,
                    if e.is_connect() { "connection refused; is sluiced running?" } else { "request failed" }
                ),
            )
        })?;
        let s = r.status();
        if self.verbose {
            eprintln!("{m} {url} -> {s} in {:?}", t.elapsed());
        }
        let v: Value = r.json().await.context("the gateway sent an unexpected response")?;
        if s.is_success() {
            return Ok(v);
        }
        let msg = v["error"]["message"].as_str().unwrap_or("request failed").to_string();
        let hint = if s == 401 && self.key.is_none() { "; set SLUICE_ADMIN_KEY" } else { "" };
        Err(Exit(
            match s.as_u16() {
                401 | 403 => 5,
                404 => 6,
                _ => 1,
            },
            format!("{msg}{hint}"),
        )
        .into())
    }
    async fn get(&self, p: &str) -> Result<Value> {
        self.call(Method::GET, p, None).await
    }
    async fn post(&self, p: &str, b: Value) -> Result<Value> {
        self.call(Method::POST, p, Some(b)).await
    }
}

pub fn run(cli: Cli) -> i32 {
    if let Cmd::Serve = cli.cmd {
        return daemon::main(find_config(cli.g.config), cli.g.set, false);
    }
    if let Cmd::Completions { shell } = cli.cmd {
        clap_complete::generate(shell, &mut Cli::command(), "sluice", &mut std::io::stdout());
        return 0;
    }
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("sluice: {e}");
            return 1;
        }
    };
    match rt.block_on(dispatch(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("sluice: {e:#}");
            match (e.downcast_ref::<Exit>(), e.downcast_ref::<sluice_config::LoadError>()) {
                (Some(x), _) => x.0,
                (_, Some(_)) => 3,
                _ => 1,
            }
        }
    }
}

/// Percent-encodes a path segment or query value.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

const KEY_COLS: &[&str] = &["id", "name", "tenant", "role", "created_at", "expires_at", "revoked_at"];
const USAGE_COLS: &[&str] = &["group", "attempts", "input_tokens", "output_tokens", "settled", "unresolved"];

async fn dispatch(cli: Cli) -> Result<i32> {
    let g = cli.g;
    let out = Out::new(g.output, g.quiet);
    let path = find_config(g.config.clone());
    let api = || Api::new(&g);
    match cli.cmd {
        Cmd::Serve | Cmd::Completions { .. } => unreachable!("handled before the runtime starts"),
        Cmd::Init { path, template } => out.show(&local::init(&path, &template, out).await?, &[]),
        Cmd::Version => out.show(&json!({"name": "sluice", "version": env!("CARGO_PKG_VERSION")}), &[]),
        Cmd::Status => {
            let a = api()?;
            let (o, s) = (a.get("/overview").await?, a.get("/system").await?);
            out.show(&json!({"version": o["version"], "uptime_seconds": s["uptime_seconds"], "active_requests": o["active_requests"], "active_streams": o["active_streams"],
                "traffic": o["traffic"], "today": o["today"], "frozen": o["frozen"], "rss_mb": s["rss_bytes"].as_f64().unwrap_or(0.0) / 1048576.0,
                "providers": o["providers"].as_array().map(|p| p.iter().map(|p| json!({"name": p["name"], "models": p["models"], "circuit": p["circuit"]["state"], "last_check_ok": p["last_check"]["ok"]})).collect::<Vec<_>>())}), &[]);
        }
        Cmd::Doctor => {
            let r = local::doctor(&path, &g.set).await;
            let ok = r.iter().all(|c| c.0);
            if g.output == Format::Json {
                out.show(
                    &json!({"ok": ok, "checks": r.iter().map(|c| json!({"ok": c.0, "check": c.1, "detail": c.2})).collect::<Vec<_>>()}),
                    &[],
                );
            } else {
                r.iter().filter(|c| !(g.quiet && c.0)).for_each(|c| println!("{} {:<24} {}", out.mark(c.0), c.1, c.2));
            }
            return Ok(if ok { 0 } else { 7 });
        }
        Cmd::Config(c) => match c {
            ConfigCmd::Validate { file } => {
                let l = local::load(&file.or(path), &g.set)?;
                out.show(&json!({"valid": true, "checksum": l.checksum, "warnings": l.warnings}), &[]);
            }
            ConfigCmd::Show => {
                let l = local::load(&path, &g.set)?;
                println!("{}", serde_json::to_string_pretty(&sluice_server::admin::masked(&l.config))?);
            }
            ConfigCmd::Reload => out.show(&api()?.post("/config/reload", json!({})).await?, &[]),
            ConfigCmd::History => {
                out.show(&api()?.get("/config/history").await?, &["version", "created_at", "origin", "actor", "checksum"])
            }
            ConfigCmd::Rollback { version } => out.show(&api()?.post(&format!("/config/rollback/{version}"), json!({})).await?, &[]),
        },
        Cmd::Provider(c) => match c {
            ProviderCmd::List => out.show(
                &api()?.get("/providers").await?,
                &["name", "type", "base_url", "enabled", "models", "circuit/state", "last_check/ok"],
            ),
            ProviderCmd::Add { name, kind, base_url, api_key_env, discover, local: is_local, max_concurrency } => {
                let mut s = json!({"type": kind, "base_url": base_url, "discover_models": discover, "local": is_local});
                if let Some(e) = api_key_env {
                    s["api_key_env"] = json!(e);
                }
                if let Some(m) = max_concurrency {
                    s["max_concurrency"] = json!(m);
                }
                let p = path.ok_or_else(|| anyhow!("no configuration file; run sluice init first"))?;
                let text = std::fs::read_to_string(&p)?;
                let text = sluice_server::admin::append_provider(&text, &name, s.as_object().cloned().unwrap_or_default())
                    .map_err(|e| anyhow!(e))?;
                let l = sluice_config::load_str(&text, &[], &g.set)?;
                std::fs::write(&p, text)?;
                out.show(
                    &json!({"added": name, "file": p, "warnings": l.warnings, "note": "a running gateway picks this up automatically"}),
                    &[],
                );
            }
            ProviderCmd::Test { name } => out.show(&api()?.post(&format!("/providers/{}/test", enc(&name)), json!({})).await?, &[]),
            ProviderCmd::Enable { name } => out.show(&api()?.post(&format!("/providers/{}/enable", enc(&name)), json!({})).await?, &[]),
            ProviderCmd::Disable { name } => out.show(&api()?.post(&format!("/providers/{}/disable", enc(&name)), json!({})).await?, &[]),
            ProviderCmd::Discover { name } => out.show(&api()?.post(&format!("/providers/{}/discover", enc(&name)), json!({})).await?, &[]),
        },
        Cmd::Model(c) => match c {
            ModelCmd::List => out.show(
                &api()?.get("/models").await?,
                &["id", "enabled", "free", "context_window", "pricing/input", "pricing/output", "quality", "circuit/state"],
            ),
            ModelCmd::Inspect { id } => out.show(&api()?.get(&format!("/models/inspect?id={}", enc(&id))).await?, &[]),
            ModelCmd::Refresh => {
                let a = api()?;
                let mut rows = vec![];
                for p in a.get("/providers").await?["data"].as_array().into_iter().flatten().filter(|p| p["enabled"] == true) {
                    let n = p["name"].as_str().unwrap_or_default();
                    rows.push(match a.post(&format!("/providers/{}/discover", enc(n)), json!({})).await {
                        Ok(v) => json!({"provider": n, "models": v["models"], "error": null}),
                        Err(e) => json!({"provider": n, "models": 0, "error": e.to_string()}),
                    });
                }
                let failed = rows.iter().any(|r| !r["error"].is_null());
                out.show(&json!({ "data": rows }), &["provider", "models", "error"]);
                return Ok(failed as i32);
            }
            ModelCmd::Enable { id } => out.show(&api()?.post("/models/enable", json!({ "id": id })).await?, &[]),
            ModelCmd::Disable { id } => out.show(&api()?.post("/models/disable", json!({ "id": id })).await?, &[]),
            ModelCmd::Benchmark { id, requests, yes } => {
                if !yes {
                    bail!("this sends {requests} billable requests to {id}; repeat with --yes to confirm");
                }
                out.show(&api()?.post("/models/benchmark", json!({"model": id, "requests": requests, "confirm_spend": true})).await?, &[]);
            }
        },
        Cmd::Route(c) => {
            let (reqs, tenant, single) = match c {
                RouteCmd::Test { prompt, model, tenant } => (
                    vec![
                        json!({"model": model.unwrap_or_else(|| "sluice-auto".into()), "messages": [{"role": "user", "content": prompt}]}),
                    ],
                    tenant,
                    true,
                ),
                RouteCmd::Explain { file, tenant } => (local::read_request(&file)?, tenant, true),
                RouteCmd::Simulate { file, tenant } => (local::read_request(&file)?, tenant, false),
            };
            let mut results = vec![];
            for r in reqs {
                // With an admin key the live gateway's health data is used.
                results.push(if g.key.is_some() {
                    api()?.post("/routing/simulate", json!({"request": r, "tenant": tenant})).await?
                } else {
                    let req = sluice_provider::wire::openai::parse_request(r).map_err(|e| anyhow!("{e}"))?;
                    local::route(&local::load(&path, &g.set)?.config, &tenant, &req).await?
                });
            }
            if single {
                results.iter().for_each(|r| out.show(r, &[]));
            } else {
                out.show(
                    &json!({ "data": results }),
                    &[
                        "classification/category",
                        "decision/level",
                        "decision/risk",
                        "decision/selected/model",
                        "decision/selected/estimated_cost",
                        "decision/selected/max_cost",
                    ],
                );
            }
        }
        Cmd::Key(c) => return key(c, &g, &path, out).await,
        Cmd::Budget(c) => match c {
            BudgetCmd::Show => {
                let v = if g.key.is_some() {
                    api()?.get("/budgets").await?
                } else {
                    let c = local::load(&path, &g.set)?.config;
                    let s = local::store(&c)?;
                    let p = sluice_store::BudgetPolicy {
                        enabled: c.budget.enabled,
                        tz: c.budget.timezone.parse().map_err(|_| anyhow!("unknown time zone"))?,
                        limits: sluice_store::Limit::from_config(&c.budget),
                        warn_percent: c.budget.warn_percent,
                        ttl_ms: c.budget.reservation_ttl_seconds as i64 * 1000,
                    };
                    json!({"data": s.budget_status(p.into(), local::now()).await?, "frozen": s.freeze_reason().await?, "currency": c.budget.currency})
                };
                if g.output == Format::Json {
                    out.show(&v, &[]);
                } else {
                    if let Some(r) = v["frozen"].as_str() {
                        println!("FROZEN: {r}");
                    }
                    // Money is stored in nano-units; show it as currency.
                    let rows: Vec<Value> = v["data"].as_array().into_iter().flatten().map(|b| {
                        let f = |k: &str| if b["metric"] == "cost" { json!(sluice_core::Money(b[k].as_i64().unwrap_or(0))) } else { b[k].clone() };
                        json!({"id": b["id"], "scope": b["scope"], "window": b["window"], "metric": b["metric"], "limit": f("value"), "used": f("used"), "reserved": f("held"), "hard": b["hard"], "resets": b["resets_at_ms"], "entity": b["entity_key"]})
                    }).collect();
                    out.show(
                        &json!({ "data": rows }),
                        &["id", "entity", "window", "metric", "limit", "used", "reserved", "hard", "resets"],
                    );
                }
            }
            BudgetCmd::Set { scope, id, window, metric, limit, soft } => out.show(
                &api()?
                    .post("/budgets", json!({"scope": scope, "id": id, "window": window, "metric": metric, "limit": limit, "hard": !soft}))
                    .await?,
                &[],
            ),
            BudgetCmd::Delete { id } => out.show(&api()?.call(Method::DELETE, &format!("/budgets/{}", enc(&id)), None).await?, &[]),
            BudgetCmd::Freeze { reason } => out.show(&api()?.post("/budgets/freeze", json!({ "reason": reason })).await?, &[]),
            BudgetCmd::Unfreeze => out.show(&api()?.post("/budgets/unfreeze", json!({})).await?, &[]),
            BudgetCmd::Reconcile { id: None, .. } => {
                out.show(&api()?.get("/budgets/unresolved").await?, &["id", "request_id", "model", "state", "cost", "note", "created_at"])
            }
            BudgetCmd::Reconcile { id: Some(id), amount, release } => {
                if amount.is_none() && !release {
                    bail!("give --amount or --release");
                }
                out.show(&api()?.post(&format!("/budgets/reconcile/{}", enc(&id)), json!({ "amount": amount })).await?, &[]);
            }
            BudgetCmd::AdoptRedis => out.show(&api()?.post("/budgets/adopt-redis", json!({})).await?, &[]),
        },
        Cmd::Usage(c) => {
            let c0 = local::load(&path, &g.set).map(|l| l.config).unwrap_or_default();
            let tz = c0.budget.timezone.parse().map_err(|_| anyhow!("unknown time zone"))?;
            let now = local::now();
            let (group, from, as_csv) = match c {
                UsageCmd::Today => ("model".into(), sluice_store::window_bounds(sluice_config::Window::Day, now, tz).0, false),
                UsageCmd::Month => ("model".into(), sluice_store::window_bounds(sluice_config::Window::Month, now, tz).0, false),
                UsageCmd::Export { group, days, csv } => (group, now - days * 86_400_000, csv),
            };
            let v = if g.key.is_some() {
                api()?.get(&format!("/usage?group={}&from={from}", enc(&group))).await?
            } else {
                json!({"data": local::store(&c0)?.usage(&group, from, i64::MAX, None).await?})
            };
            if as_csv {
                print!("{}", csv(v["data"].as_array().map_or(&[][..], |a| a)));
            } else {
                out.show(&v, USAGE_COLS);
            }
        }
        Cmd::Cost(CostCmd::Report { days }) => {
            let v = api()?.get(&format!("/costs?from={}", local::now() - days * 86_400_000)).await?;
            if g.output == Format::Json {
                out.show(&v, &[]);
            } else {
                for s in ["total", "model", "provider", "tenant", "purpose", "day"] {
                    println!("\n{} ({})", s.to_uppercase(), v["currency"].as_str().unwrap_or_default());
                    out.show(&v[s], USAGE_COLS);
                }
            }
        }
        Cmd::Cache(CacheCmd::Stats) => out.show(&api()?.get("/cache").await?["stats"], &[]),
        Cmd::Cache(CacheCmd::Clear) => out.show(&api()?.post("/cache/clear", json!({})).await?, &[]),
        Cmd::Circuit(CircuitCmd::List) => out.show(
            &api()?.get("/circuits").await?,
            &["key", "state", "recent_failures", "open_until", "cooldown_until", "cooldown_reason", "last_error"],
        ),
        Cmd::Circuit(CircuitCmd::Reset { key }) => out.show(&api()?.post("/circuits/reset", json!({ "key": key })).await?, &[]),
        Cmd::Mcp(c) => match c {
            McpCmd::List => out.show(&api()?.get("/mcp/servers").await?, &["name", "config/transport", "config/enabled", "known_tools"]),
            McpCmd::Inspect { server } => {
                let v = api()?.get(&format!("/mcp/servers/{}", enc(&server))).await?;
                out.show(if g.output == Format::Json { &v } else { &v["tools"] }, &["name", "risk", "allowed", "pinned", "fingerprint"]);
            }
            McpCmd::Approvals => {
                out.show(&api()?.get("/mcp/approvals").await?, &["id", "status", "tool", "arguments", "user", "session", "expires_at"])
            }
            McpCmd::Approve { id, max_uses } => {
                out.show(&api()?.post(&format!("/mcp/approvals/{}/approve", enc(&id)), json!({ "max_uses": max_uses })).await?, &[])
            }
            McpCmd::Reject { id } => out.show(&api()?.post(&format!("/mcp/approvals/{}/reject", enc(&id)), json!({})).await?, &[]),
            McpCmd::Accept { server, tool } => {
                out.show(&api()?.post(&format!("/mcp/servers/{}/accept", enc(&server)), json!({ "tool": tool })).await?, &[])
            }
        },
        Cmd::Trace(TraceCmd::List { limit, status }) => out.show(
            &api()?.get(&format!("/requests?limit={limit}&status={}", enc(&status.unwrap_or_default()))).await?,
            &["id", "at", "tenant", "model", "status", "cost", "input_tokens", "output_tokens", "duration_ms"],
        ),
        Cmd::Trace(TraceCmd::Inspect { request_id }) => {
            println!("{}", serde_json::to_string_pretty(&api()?.get(&format!("/traces/{}", enc(&request_id))).await?)?)
        }
        Cmd::Audit(AuditCmd::List { limit }) => {
            out.show(&api()?.get(&format!("/audit?limit={limit}")).await?, &["seq", "at", "actor", "action", "target"])
        }
        Cmd::Audit(AuditCmd::Verify) => {
            let v = api()?.post("/audit/verify", json!({})).await?;
            out.show(&v, &[]);
            return Ok(if v["valid"] == true { 0 } else { 7 });
        }
        Cmd::Replay { request_id, current } => {
            let v = api()?
                .post(&format!("/replay/{}?against={}", enc(&request_id), if current { "current" } else { "recorded" }), json!({}))
                .await?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        Cmd::Benchmark(a) => return bench::benchmark(a, out).await,
        Cmd::Chaos(ChaosCmd::Test { only }) => return bench::chaos(only, out).await,
        Cmd::Database(c) => {
            let cfg = local::load(&path, &g.set)?.config;
            match c {
                DbCmd::Migrate => {
                    let s = local::store(&cfg)?;
                    let v: i64 = s.read(|c| Ok(c.pragma_query_value(None, "user_version", |r| r.get(0))?)).await?;
                    out.show(&json!({"database": cfg.storage.path, "schema_version": v}), &[]);
                }
                DbCmd::Backup { file } => {
                    sluice_store::backup_file(cfg.storage.path.as_ref(), &file)?;
                    out.show(&json!({"backup": file, "note": "also keep audit.key and payload.key from the data directory"}), &[]);
                }
                DbCmd::Restore { file, yes } => {
                    if !yes {
                        bail!("this replaces {}; repeat with --yes to confirm", cfg.storage.path);
                    }
                    let kept = sluice_store::restore_file(&file, cfg.storage.path.as_ref())?;
                    out.show(&json!({"restored": cfg.storage.path, "previous_kept_as": kept}), &[]);
                }
            }
        }
    }
    Ok(0)
}

async fn key(c: KeyCmd, g: &Global, path: &Option<PathBuf>, out: Out) -> Result<i32> {
    if let KeyCmd::Hash = c {
        let mut s = String::new();
        std::io::stdin().read_line(&mut s)?;
        let s = s.trim();
        if s.len() < 32 {
            bail!("the key must have at least 32 characters");
        }
        println!("{}", sluice_core::json::sha256_hex(s.as_bytes()));
        return Ok(0);
    }
    let remote = g.key.is_some();
    let api = || Api::new(g);
    let store = || -> Result<_> { local::store(&local::load(path, &g.set)?.config) };
    let shown_once = "Store the secret now; it cannot be shown again.";
    match c {
        KeyCmd::Create { name, role, tenant, user, expires_days, allow_model, scope, free_only, rpm } => {
            let n = json!({"name": name, "role": role, "tenant": tenant, "user": user, "expires_at": expires_days.map(|d| local::now() + d * 86_400_000),
                "options": {"allow_models": allow_model, "scopes": scope, "free_only": free_only, "requests_per_minute": rpm}});
            let v = if remote {
                api()?.post("/keys", n).await?
            } else {
                let (k, secret) = store()?.create_key(serde_json::from_value(n)?, local::now()).await?;
                local::audit(&local::load(path, &g.set)?.config, "key.create", &k.id).await?;
                json!({"key": k, "secret": secret})
            };
            if out.quiet {
                println!("{}", v["secret"].as_str().unwrap_or_default());
            } else {
                out.note(shown_once);
                out.show(
                    &json!({"id": v["key"]["id"], "tenant": v["key"]["tenant"], "role": v["key"]["role"], "secret": v["secret"]}),
                    &[],
                );
            }
        }
        KeyCmd::List => {
            out.show(&if remote { api()?.get("/keys").await? } else { json!({"data": store()?.identities().await?.keys}) }, KEY_COLS)
        }
        KeyCmd::Revoke { id } => {
            if remote {
                api()?.post(&format!("/keys/{}/revoke", enc(&id)), json!({})).await?;
            } else if !store()?.revoke_key(id.clone(), None, local::now()).await? {
                return Err(Exit(6, "no active key has that ID".into()).into());
            } else {
                local::audit(&local::load(path, &g.set)?.config, "key.revoke", &id).await?;
            }
            out.show(&json!({ "revoked": id }), &[]);
        }
        KeyCmd::Rotate { id, grace } => {
            let v = if remote {
                api()?.post(&format!("/keys/{}/rotate", enc(&id)), json!({ "grace_seconds": grace })).await?
            } else {
                let (k, secret) = store()?.rotate_key(id.clone(), None, grace * 1000, local::now()).await?;
                local::audit(&local::load(path, &g.set)?.config, "key.rotate", &id).await?;
                json!({"key": k, "secret": secret})
            };
            out.note(shown_once);
            out.show(&json!({"replaced": id, "id": v["key"]["id"], "secret": v["secret"]}), &[]);
        }
        KeyCmd::Hash => {}
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_consistent() {
        Cli::command().debug_assert();
        assert_eq!(enc("a/b c"), "a%2Fb%20c");
    }
}
