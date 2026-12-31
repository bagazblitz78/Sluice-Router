//! Commands that work directly on local files, without a running gateway.

use crate::output::Out;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use sluice_config::{Config, Loaded};
use sluice_core::{ChatRequest, Clock, SystemClock};
use sluice_router::{CallerPolicy, Discovered, Model, Registry, Router};
use sluice_server::replay::{Sim, simulate};
use sluice_store::{Store, StoreOptions};
use std::path::{Path, PathBuf};

pub fn load(path: &Option<PathBuf>, set: &[String]) -> Result<Loaded> {
    Ok(sluice_config::load(path.as_deref(), set)?)
}

/// Opens the configured database. Safe while the gateway runs: it notices
/// outside changes within a second.
pub fn store(c: &Config) -> Result<Store> {
    let o = StoreOptions { path: PathBuf::from(&c.storage.path), busy_timeout_ms: c.storage.busy_timeout_ms, full_sync: true };
    Store::open(o).with_context(|| format!("cannot open {}", c.storage.path))
}

pub fn now() -> i64 {
    SystemClock.now_ms()
}

/// Records a change made directly on the database.
pub async fn audit(c: &Config, action: &str, target: &str) -> Result<()> {
    let keys = sluice_store::AuditKeys::open(&Path::new(&c.storage.path).with_file_name("audit.key"))?;
    store(c)?.audit(&keys, now(), "local-cli", "default", action, target, Value::Null).await?;
    Ok(())
}

const COMMON: &str = r#"
[server]
listen = "127.0.0.1:8787"
admin_listen = "127.0.0.1:8788"
metrics_listen = "127.0.0.1:9091"

[storage]
path = "./data/sluice.db"

[budget]
currency = "USD"
timezone = "UTC"
daily_limit = "5.00"
monthly_limit = "100.00"
request_limit = "0.10"
strict = true
"#;

pub fn template(name: &str) -> Result<String> {
    let provider = match name {
        "9router" => {
            r#"
# Requests go OpenCode -> Sluice -> 9Router. Put the 9Router key in the
# environment: export NINEROUTER_API_KEY=...
[providers.ninerouter]
type = "ninerouter"
base_url = "http://127.0.0.1:20128/v1"
api_key_env = "NINEROUTER_API_KEY"
discover_models = true
max_concurrency = 16
# 9Router already retries internally; avoid multiplying attempts.
max_attempts = 1
"#
        }
        "ollama" => {
            r#"
[providers.ollama]
type = "ollama"
base_url = "http://127.0.0.1:11434"
discover_models = true
local = true
max_concurrency = 2
timeout_ms = 300000
"#
        }
        "openai" => {
            r#"
[providers.openai]
type = "openai"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"

# Declare each model with its current price; models without a known price are
# refused in strict budget mode.
# [[models]]
# id = "openai/<model>"
# context_window = 128000
# pricing = { input = "<USD per 1M tokens>", output = "<USD per 1M tokens>" }
# capabilities = ["tools", "streaming", "json_schema"]
"#
        }
        "empty" => "\n# Add a provider: sluice provider add <name> --type ... --base-url ...\n",
        o => bail!("unknown template {o:?}; use 9router, ollama, openai, or empty"),
    };
    Ok(format!("# Sluice configuration. Reference: docs/configuration.md\n{}{provider}", COMMON))
}

pub async fn init(path: &Path, name: &str, out: Out) -> Result<Value> {
    if path.exists() {
        bail!("{} already exists; nothing was changed", path.display());
    }
    let text = template(name)?;
    let l = sluice_config::load_str(&text, &[], &[])?;
    std::fs::write(path, &text).with_context(|| format!("cannot write {}", path.display()))?;
    let s = store(&l.config)?;
    let n = serde_json::from_value(json!({"name": "initial admin", "role": "super_admin"}))?;
    s.put_tenant(serde_json::from_value(json!({"id": "default", "display_name": "", "enabled": true}))?, now()).await?;
    let (k, secret) = s.create_key(n, now()).await?;
    audit(&l.config, "key.create", &k.id).await?;
    out.note("Store this key now; it cannot be shown again.");
    Ok(json!({"config": path, "database": l.config.storage.path, "admin_key_id": k.id, "admin_key": secret,
        "next": format!("export SLUICE_ADMIN_KEY=<key>; sluiced --config {}", path.display())}))
}

pub fn read_request(file: &Path) -> Result<Vec<Value>> {
    let text = if file == Path::new("-") {
        std::io::read_to_string(std::io::stdin())?
    } else {
        std::fs::read_to_string(file).with_context(|| file.display().to_string())?
    };
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        return Ok(match v {
            Value::Array(a) => a,
            v => vec![v],
        });
    }
    // JSON Lines
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .enumerate()
        .map(|(i, l)| serde_json::from_str(l).with_context(|| format!("line {}", i + 1)))
        .collect()
}

/// Routes with configuration and discovered models only. Nothing is contacted
/// and nothing is spent.
pub async fn route(cfg: &Config, tenant: &str, req: &ChatRequest) -> Result<Value> {
    let mut discovered: Vec<Discovered> = vec![];
    if Path::new(&cfg.storage.path).exists() {
        for (_, _, v) in store(cfg)?.load_discovered().await? {
            discovered.extend(serde_json::from_value(v).ok());
        }
    }
    let registry = Registry::build(cfg, &discovered);
    let policy = CallerPolicy::from_tenant(cfg.tenants.get(tenant));
    let no_key = |m: &Model| {
        let p = cfg.providers.get(&m.provider)?;
        let envs: Vec<&String> = p.api_key_env.iter().chain(&p.api_key_envs).collect();
        (!envs.is_empty() && !p.api_key_optional && envs.iter().all(|e| std::env::var(e).is_err()))
            .then(|| "provider credential is not set in this shell".to_string())
    };
    let s = Sim {
        cfg,
        registry: &registry,
        router: &Router::default(),
        version: "offline",
        policy: &policy,
        tenant,
        user: "cli",
        session_id: None,
        now: now(),
        seed: 0,
        object: &no_key,
    };
    let (class, d) = simulate(&s, req).map_err(|e| anyhow!("{e}"))?;
    Ok(json!({"provider_called": false, "offline": true, "classification": class, "decision": d}))
}

/// Environment checks. `true` in the first field means healthy.
pub async fn doctor(path: &Option<PathBuf>, set: &[String]) -> Vec<(bool, String, String)> {
    let mut r = vec![];
    let mut add = |ok: bool, what: &str, detail: String| r.push((ok, what.to_string(), detail));
    let l = match load(path, set) {
        Ok(l) => {
            add(true, "configuration", path.as_ref().map_or("built-in defaults".into(), |p| p.display().to_string()));
            l
        }
        Err(e) => {
            add(false, "configuration", format!("{e:#}"));
            return r;
        }
    };
    for w in &l.warnings {
        add(true, "warning", format!("{}: {}", w.path, w.message));
    }
    let c = &l.config;
    match store(c) {
        Ok(s) => {
            let bad = s.integrity_check().await.unwrap_or_else(|e| vec![e.to_string()]);
            add(bad.is_empty(), "database", if bad.is_empty() { c.storage.path.clone() } else { bad.join("; ") });
            let bad = s.verify_counters().await.unwrap_or_else(|e| vec![e.to_string()]);
            add(bad.is_empty(), "budget counters", if bad.is_empty() { "match the ledger".into() } else { bad.join("; ") });
            let keys = s.identities().await.map(|i| i.keys.iter().filter(|k| k.active(now())).count()).unwrap_or(0) + c.static_keys.len();
            add(keys > 0 || !c.security.require_api_key, "API keys", format!("{keys} active"));
        }
        Err(e) => add(false, "database", format!("{e:#}")),
    }
    #[cfg(unix)]
    for f in ["audit.key", "payload.key"] {
        use std::os::unix::fs::PermissionsExt;
        let p = Path::new(&c.storage.path).with_file_name(f);
        if let Ok(m) = std::fs::metadata(&p) {
            let mode = m.permissions().mode() & 0o777;
            add(mode & 0o077 == 0, "key file", format!("{} mode {mode:o}", p.display()));
        }
    }
    sluice_server::init_crypto();
    add(!c.providers.is_empty(), "providers", format!("{} configured", c.providers.len()));
    for (n, p) in c.providers.iter().filter(|(_, p)| p.enabled) {
        let what = format!("provider {n}");
        let pr = match sluice_provider::Provider::new(n, p, c.security.allow_insecure_tls, |k| std::env::var(k).ok()) {
            Ok(p) => p,
            Err(e) => {
                add(false, &what, e);
                continue;
            }
        };
        if pr.missing_credential() {
            add(false, &what, format!("set {}", p.api_key_env.as_deref().unwrap_or("its API key variable")));
            continue;
        }
        match pr.list_models(tokio::time::Instant::now() + std::time::Duration::from_secs(8)).await {
            Ok(m) => add(true, &what, format!("reachable, {} models listed", m.len())),
            Err(e) => add(false, &what, format!("{}: {}", e.class.as_str(), e.message)),
        }
    }
    if c.mcp.enabled && c.mcp.servers.values().any(|s| s.enabled && !s.command.is_empty() && s.sandbox.isolate) {
        let ok =
            std::process::Command::new("bwrap").args(["--ro-bind", "/", "/", "--unshare-all", "true"]).status().is_ok_and(|s| s.success());
        add(
            ok,
            "tool sandbox",
            if ok {
                "bubblewrap works".into()
            } else {
                "bubblewrap is missing or user namespaces are disabled; isolated tools will not start".into()
            },
        );
    }
    r
}
