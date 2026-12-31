//! Process-wide state and configuration snapshots.

use crate::auth::{AuthTable, OidcVerifier};
use crate::coord::Redis;
use crate::limits::{KeyConcurrency, RateLimiter};
use crate::telemetry::{Exporter, Metrics, l1};
use arc_swap::ArcSwap;
use serde_json::{Value, json};
use sluice_config::{CacheBackend, Config, CoordinationMode, Loaded, UncertainPolicy};
use sluice_context::ResponseCache;
use sluice_core::{Clock, GatewayError, json::canonical_hash};
use sluice_provider::Provider;
use sluice_router::{Discovered, Registry, Router, SessionTracker};
use sluice_store::{AuditKeys, BudgetPolicy, InstanceLock, Limit, Store, StoreOptions};
use sluice_tools::ToolGate;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;

/// One consistent view of configuration. A request keeps the snapshot it
/// started with, so reloads never disturb requests in flight.
pub struct Snapshot {
    pub cfg: Arc<Config>,
    pub checksum: String,
    pub version: i64,
    pub registry: Registry,
    pub providers: HashMap<String, Arc<Provider>>,
    pub budget: Arc<BudgetPolicy>,
}

/// Rolling window behind the dashboard's rates and percentiles.
#[derive(Default)]
pub struct Recent {
    items: Mutex<VecDeque<Finished>>,
}
/// (finished at ms, duration ms, ttft ms, ok)
type Finished = (i64, u64, Option<u64>, bool);
const RECENT_MAX: usize = 5000;
impl Recent {
    pub fn push(&self, at: i64, ms: u64, ttft: Option<u64>, ok: bool) {
        let mut g = self.items.lock().unwrap_or_else(|p| p.into_inner());
        if g.len() == RECENT_MAX {
            g.pop_front();
        }
        g.push_back((at, ms, ttft, ok));
    }
    pub fn summary(&self, now: i64) -> Value {
        let g = self.items.lock().unwrap_or_else(|p| p.into_inner());
        let v: Vec<_> = g.iter().filter(|x| now - x.0 < 300_000).copied().collect();
        drop(g);
        let last_minute = v.iter().filter(|x| now - x.0 < 60_000).count();
        // Under load the buffer covers less than a minute; divide by what it covers.
        let covered = if v.len() == RECENT_MAX { (now - v[0].0).clamp(1, 60_000) } else { 60_000 };
        let mut d: Vec<u64> = v.iter().map(|x| x.1).collect();
        d.sort_unstable();
        let p = |q: f64| if d.is_empty() { Value::Null } else { json!(d[((d.len() - 1) as f64 * q).round() as usize]) };
        let t: Vec<u64> = v.iter().filter_map(|x| x.2).collect();
        json!({
            "window_seconds": 300, "samples": v.len(), "requests_per_second": last_minute as f64 * 1000.0 / covered as f64,
            "p50_ms": p(0.5), "p95_ms": p(0.95), "p99_ms": p(0.99),
            "mean_ttft_ms": if t.is_empty() { Value::Null } else { json!(t.iter().sum::<u64>() / t.len() as u64) },
            "error_rate": if v.is_empty() { Value::Null } else { json!(v.iter().filter(|x| !x.3).count() as f64 / v.len() as f64) }
        })
    }
}

/// A request currently being processed, for the live view.
#[derive(Clone, serde::Serialize)]
pub struct Live {
    pub id: String,
    pub tenant: String,
    pub started_at: i64,
    pub requested: String,
    pub model: Option<String>,
    pub stream: bool,
    pub phase: &'static str,
}

pub struct App {
    pub snap: ArcSwap<Snapshot>,
    pub store: Store,
    pub clock: Arc<dyn Clock>,
    pub router: Router,
    pub sessions: SessionTracker,
    pub cache: Arc<ResponseCache>,
    pub auth: ArcSwap<AuthTable>,
    pub oidc: OidcVerifier,
    pub rate: RateLimiter,
    pub key_concurrency: KeyConcurrency,
    pub audit_keys: AuditKeys,
    pub payload_key: [u8; 32],
    pub metrics: Arc<Metrics>,
    pub exporter: Exporter,
    pub redis: Option<Arc<Redis>>,
    pub tools: ToolGate,
    pub http: reqwest::Client,
    pub admission: Arc<Semaphore>,
    pub waiting: AtomicUsize,
    pub recent: Recent,
    pub live: Mutex<HashMap<String, Live>>,
    pub retry_tokens: Mutex<f64>,
    pub config_path: Option<PathBuf>,
    pub overrides: Vec<String>,
    pub started: std::time::Instant,
    pub shutting_down: tokio_util::sync::CancellationToken,
    model_permits: Mutex<HashMap<String, (usize, Arc<Semaphore>)>>,
    discovered: Mutex<HashMap<String, Vec<Discovered>>>,
    discovery_status: Mutex<HashMap<String, Value>>,
    reload_lock: tokio::sync::Mutex<()>,
    _lock: InstanceLock,
}

fn sibling(db: &Path, name: &str) -> PathBuf {
    db.with_file_name(name)
}

/// Loads or creates a 256-bit key file readable only by the owner.
fn key_file(path: &Path) -> std::io::Result<[u8; 32]> {
    use std::io::Write;
    if let Ok(b) = std::fs::read(path) {
        return b.try_into().map_err(|_| std::io::Error::other(format!("{} is not a 32-byte key", path.display())));
    }
    let mut k = [0u8; 32];
    getrandom::fill(&mut k).map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut o = std::fs::OpenOptions::new();
    o.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)?.write_all(&k)?;
    Ok(k)
}

fn budget_policy(c: &Config) -> BudgetPolicy {
    BudgetPolicy {
        enabled: c.budget.enabled,
        tz: c.budget.timezone.parse().unwrap_or(chrono_tz::UTC),
        limits: Limit::from_config(&c.budget),
        warn_percent: c.budget.warn_percent,
        ttl_ms: c.budget.reservation_ttl_seconds as i64 * 1000,
    }
}

/// Settings read once at startup. Changing them needs a restart.
fn restart_only(a: &Config, b: &Config) -> Vec<&'static str> {
    let mut v = vec![];
    let (x, y) = (&a.server, &b.server);
    if (&x.listen, &x.admin_listen, &x.metrics_listen, &x.tls) != (&y.listen, &y.admin_listen, &y.metrics_listen, &y.tls) {
        v.push("server listeners and TLS");
    }
    if (x.max_concurrent_requests, x.max_connections, x.worker_threads) != (y.max_concurrent_requests, y.max_connections, y.worker_threads)
    {
        v.push("server concurrency");
    }
    if a.storage != b.storage {
        v.push("storage");
    }
    if a.coordination != b.coordination {
        v.push("coordination");
    }
    if a.telemetry != b.telemetry {
        v.push("telemetry");
    }
    v
}

impl App {
    pub async fn new(
        loaded: Loaded,
        source: String,
        config_path: Option<PathBuf>,
        overrides: Vec<String>,
        clock: Arc<dyn Clock>,
    ) -> anyhow::Result<Arc<Self>> {
        crate::init_crypto();
        let cfg = Arc::new(loaded.config);
        let db = PathBuf::from(&cfg.storage.path);
        let lock = InstanceLock::acquire(&db)?;
        let store = Store::open(StoreOptions {
            path: db.clone(),
            busy_timeout_ms: cfg.storage.busy_timeout_ms,
            full_sync: cfg.storage.synchronous == sluice_config::Synchronous::Full,
        })?;
        let now = clock.now_ms();
        let recovered = store.recover_reservations(now).await?;
        let tools_recovered = store.recover_executions().await?;
        if recovered + tools_recovered > 0 {
            tracing::warn!(reservations = recovered, tool_executions = tools_recovered, "marked interrupted work as uncertain");
        }
        // Configured tenants must exist before keys can reference them.
        for id in cfg.tenants.keys().map(String::as_str).chain(["default"]) {
            let known = store.identities().await?.tenants.iter().any(|t| t.id == id);
            if !known {
                store.put_tenant(sluice_store::TenantRow { id: id.into(), display_name: String::new(), enabled: true }, now).await?;
            }
        }
        let http =
            reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(15)).no_proxy().build()?;
        let metrics = Arc::new(Metrics::default());
        let redis = match cfg.coordination.mode {
            CoordinationMode::Single => None,
            CoordinationMode::Redis => {
                let url = std::env::var(&cfg.coordination.redis_url_env)
                    .map_err(|_| anyhow::anyhow!("{} is not set", cfg.coordination.redis_url_env))?;
                let known =
                    store.read(|c| Ok(c.query_row("SELECT value FROM meta WHERE key='redis_epoch'", [], |r| r.get(0)).ok())).await?;
                let r = Redis::connect(&cfg.coordination, &url, known).await.map_err(anyhow::Error::msg)?;
                let e = r.epoch().await;
                save_epoch(&store, e).await?;
                Some(Arc::new(r))
            }
        };
        let version = store.record_config(loaded.checksum.clone(), source, "startup".into(), "system".into(), now).await?;
        let router = Router::default();
        for (kind, id, value) in store.overrides().await? {
            if kind == "disabled" && value == "true" {
                router.health.set_disabled(&id, true);
            }
        }
        let mut discovered: HashMap<String, Vec<Discovered>> = HashMap::new();
        for (p, _, v) in store.load_discovered().await? {
            if let Ok(d) = serde_json::from_value(v) {
                discovered.entry(p).or_default().push(d);
            }
        }
        let snap = build_snapshot(cfg.clone(), loaded.checksum, version, &HashMap::new(), &discovered).map_err(anyhow::Error::msg)?;
        let auth = AuthTable::build(store.identities().await?, &cfg);
        let app = Arc::new(Self {
            exporter: Exporter::start(&cfg.telemetry, http.clone(), metrics.clone()),
            tools: ToolGate::new(store.clone(), clock.clone()),
            audit_keys: AuditKeys::open(&sibling(&db, "audit.key"))?,
            payload_key: key_file(&sibling(&db, "payload.key"))?,
            sessions: SessionTracker::new(cfg.agent.max_tracked_sessions),
            admission: Arc::new(Semaphore::new(cfg.server.max_concurrent_requests)),
            snap: ArcSwap::from_pointee(snap),
            auth: ArcSwap::from_pointee(auth),
            store,
            clock,
            router,
            cache: Default::default(),
            oidc: Default::default(),
            rate: Default::default(),
            key_concurrency: Default::default(),
            metrics,
            redis,
            http,
            waiting: AtomicUsize::new(0),
            recent: Default::default(),
            live: Default::default(),
            retry_tokens: Mutex::new(10.0),
            config_path,
            overrides,
            started: std::time::Instant::now(),
            shutting_down: Default::default(),
            model_permits: Default::default(),
            discovered: Mutex::new(discovered),
            discovery_status: Default::default(),
            reload_lock: Default::default(),
            _lock: lock,
        });
        app.record_pricing().await;
        Ok(app)
    }

    async fn record_pricing(&self) {
        let p = self.snap.load().registry.prices();
        if let Err(e) = self.store.record_pricing(canonical_hash(&p), p, self.clock.now_ms()).await {
            tracing::error!(error = %e, "pricing snapshot was not recorded");
        }
    }

    pub async fn refresh_auth(&self) -> Result<(), GatewayError> {
        let ids = self.store.identities().await?;
        self.auth.store(Arc::new(AuthTable::build(ids, &self.snap.load().cfg)));
        Ok(())
    }

    /// Validates and atomically installs a configuration. On any error the
    /// running snapshot is untouched.
    pub async fn apply(&self, loaded: Loaded, source: String, origin: &str, actor: &str) -> Result<Value, GatewayError> {
        let _g = self.reload_lock.lock().await;
        let old = self.snap.load_full();
        let result: Result<_, GatewayError> = async {
            if loaded.checksum == old.checksum {
                return Ok((old.version, vec![]));
            }
            let cfg = Arc::new(loaded.config);
            let discovered = self.discovered.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let mut snap =
                build_snapshot(cfg.clone(), loaded.checksum.clone(), 0, &old.providers, &discovered).map_err(GatewayError::invalid)?;
            let restart = restart_only(&old.cfg, &cfg);
            snap.version = self.store.record_config(loaded.checksum, source, origin.into(), actor.into(), self.clock.now_ms()).await?;
            let v = snap.version;
            self.snap.store(Arc::new(snap));
            Ok((v, restart))
        }
        .await;
        self.metrics.reloads.get_or_create(&l1("result", if result.is_ok() { "ok" } else { "error" })).inc();
        let (version, restart) = result?;
        self.refresh_auth().await?;
        self.record_pricing().await;
        if !restart.is_empty() {
            tracing::warn!(settings = restart.join(", "), "some changes take effect only after a restart");
        }
        tracing::info!(version, origin, "configuration active");
        Ok(json!({"version": version, "checksum": self.snap.load().checksum, "restart_required_for": restart, "warnings": loaded.warnings}))
    }

    /// Re-reads the configuration file.
    pub async fn reload_file(&self, origin: &str, actor: &str) -> Result<Value, GatewayError> {
        let Some(p) = &self.config_path else { return Err(GatewayError::invalid("the gateway was started without a configuration file")) };
        let loaded = sluice_config::load(Some(p), &self.overrides).map_err(|e| {
            self.metrics.reloads.get_or_create(&l1("result", "error")).inc();
            GatewayError::invalid(e.to_string())
        })?;
        let source = tokio::fs::read_to_string(p).await.map_err(|e| GatewayError::invalid(e.to_string()))?;
        self.apply(loaded, source, origin, actor).await
    }

    /// Validates `text`, writes it over the configuration file, and applies it.
    pub async fn replace_config(&self, text: String, origin: &str, actor: &str) -> Result<Value, GatewayError> {
        let env: Vec<_> = std::env::vars().filter(|(k, _)| k.starts_with("SLUICE__")).collect();
        let loaded = sluice_config::load_str(&text, &env, &self.overrides).map_err(|e| GatewayError::invalid(e.to_string()))?;
        if let Some(p) = &self.config_path {
            // Write-then-rename so a crash cannot leave a partial file.
            let tmp = p.with_extension("toml.new");
            let write = async {
                tokio::fs::write(&tmp, &text).await?;
                tokio::fs::rename(&tmp, p).await
            };
            write.await.map_err(|e| GatewayError::invalid(format!("cannot write {}: {e}", p.display())))?;
        }
        self.apply(loaded, text, origin, actor).await
    }

    /// Queries one provider's model list and refreshes the registry.
    pub async fn discover(&self, name: &str) -> Result<usize, GatewayError> {
        let p = self.snap.load().providers.get(name).cloned().ok_or_else(|| GatewayError::not_found(format!("provider {name:?}")))?;
        let now = self.clock.now_ms();
        let r = p.list_models(Instant::now() + Duration::from_secs(20)).await;
        let status = match &r {
            Ok(l) => json!({"ok": true, "models": l.len(), "at": now}),
            Err(e) => json!({"ok": false, "error": e.message, "class": e.class, "at": now}),
        };
        self.discovery_status.lock().unwrap_or_else(|p| p.into_inner()).insert(name.into(), status);
        let list = r.map_err(|e| e.to_gateway())?;
        let list: Vec<Discovered> = list
            .into_iter()
            .map(|m| Discovered {
                provider: name.into(),
                id: m.id,
                display_name: m.display_name,
                context_window: m.context_window,
                max_output_tokens: m.max_output_tokens,
                pricing: m.pricing,
            })
            .collect();
        let n = list.len();
        let rows = list.iter().map(|d| (d.id.clone(), serde_json::to_value(d).unwrap_or_default())).collect();
        let _g = self.reload_lock.lock().await;
        let all = {
            let mut g = self.discovered.lock().unwrap_or_else(|p| p.into_inner());
            if g.get(name) == Some(&list) {
                return Ok(n);
            }
            g.insert(name.into(), list);
            g.clone()
        };
        self.store.save_discovered(name.into(), rows, now).await?;
        let old = self.snap.load_full();
        let flat: Vec<Discovered> = all.into_values().flatten().collect();
        self.snap.store(Arc::new(Snapshot {
            registry: Registry::build(&old.cfg, &flat),
            cfg: old.cfg.clone(),
            checksum: old.checksum.clone(),
            version: old.version,
            providers: old.providers.clone(),
            budget: old.budget.clone(),
        }));
        self.record_pricing().await;
        Ok(n)
    }

    pub fn discovery_status(&self, name: &str) -> Value {
        self.discovery_status.lock().unwrap_or_else(|p| p.into_inner()).get(name).cloned().unwrap_or(Value::Null)
    }

    pub fn model_permits(&self, model: &str, max: usize) -> Arc<Semaphore> {
        let mut g = self.model_permits.lock().unwrap_or_else(|p| p.into_inner());
        match g.get(model) {
            Some((m, s)) if *m == max => s.clone(),
            _ => {
                let s = Arc::new(Semaphore::new(max));
                g.insert(model.into(), (max, s.clone()));
                s
            }
        }
    }

    /// Appends to the audit chain and the optional SIEM export file.
    pub async fn audit(&self, actor: &str, tenant: &str, action: &str, target: &str, detail: Value) -> Result<(), GatewayError> {
        let e = self.store.audit(&self.audit_keys, self.clock.now_ms(), actor, tenant, action, target, detail).await?;
        if let Some(p) = &self.snap.load().cfg.telemetry.audit_export_path {
            use tokio::io::AsyncWriteExt;
            let line = format!("{}\n", serde_json::to_string(&e).unwrap_or_default());
            let r = async { tokio::fs::OpenOptions::new().create(true).append(true).open(p).await?.write_all(line.as_bytes()).await };
            if let Err(e) = r.await {
                tracing::error!(error = %e, "audit export failed");
                self.metrics.dropped.get_or_create(&l1("kind", "audit_export")).inc();
            }
        }
        Ok(())
    }

    pub async fn set_freeze(&self, reason: Option<String>) -> Result<(), GatewayError> {
        if let Some(r) = &self.redis {
            r.set_freeze(reason.as_deref())
                .await
                .map_err(|e| GatewayError::new(sluice_core::ErrorKind::StorageUnavailable, e.to_string()))?;
        }
        Ok(self.store.set_freeze(reason).await?)
    }

    /// Refreshes gauges that are computed on demand.
    pub async fn update_gauges(&self) {
        use sluice_router::BreakerState::*;
        let now = self.clock.now_ms();
        for b in self.router.health.list(now) {
            let v = match b.state {
                Closed => 0,
                HalfOpen => 1,
                Open => 2,
                Disabled => 3,
            };
            self.metrics.breaker.get_or_create(&l1("target", &b.key)).set(v);
        }
        self.metrics.db_backlog.set(self.store.backlog() as i64);
        self.metrics.queued.set(self.waiting.load(Ordering::Relaxed) as i64);
        self.metrics.rss.set(crate::telemetry::process_usage().0 as i64);
        if let Ok(rows) = self.store.budget_status(self.snap.load().budget.clone(), now).await {
            for b in rows.iter().filter(|b| b.limit.scope == sluice_config::Scope::Global && b.limit.value > 0) {
                self.metrics.budget_ratio.get_or_create(&l1("limit", &b.limit.id)).set((b.used + b.held) as f64 / b.limit.value as f64);
            }
        }
        let held = self.store.read(|c| {
            Ok(c.query_row("SELECT coalesce(sum(cost),0) FROM reservations WHERE state IN ('held','uncertain')", [], |r| {
                r.get::<_, i64>(0)
            })?)
        });
        if let Ok(h) = held.await {
            self.metrics.budget_reserved.set(h as f64 / 1000.0);
        }
    }

    /// Starts periodic work. Tasks stop when shutdown begins.
    pub fn spawn_background(self: &Arc<Self>) {
        let every = |secs: u64, app: Arc<App>, f: fn(Arc<App>) -> futures_util::future::BoxFuture<'static, ()>| {
            tokio::spawn(async move {
                let mut t = tokio::time::interval(Duration::from_secs(secs));
                t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = app.shutting_down.cancelled() => return,
                        _ = t.tick() => f(app.clone()).await,
                    }
                }
            });
        };
        every(30, self.clone(), |a| {
            Box::pin(async move {
                let charge = a.snap.load().cfg.budget.uncertain == UncertainPolicy::ChargeMax;
                match a.store.sweep_reservations(charge, a.clock.now_ms()).await {
                    Ok((0, 0)) => {}
                    Ok((marked, charged)) => tracing::warn!(marked, charged, "expired reservations processed"),
                    Err(e) => tracing::error!(error = %e, "reservation sweep failed"),
                }
            })
        });
        every(3600, self.clone(), |a| {
            Box::pin(async move {
                let c = a.snap.load().cfg.clone();
                let day = 86_400_000;
                if let Err(e) = a
                    .store
                    .cleanup(c.storage.retention_days as i64 * day, c.storage.ledger_retention_days as i64 * day, a.clock.now_ms())
                    .await
                {
                    tracing::error!(error = %e, "retention cleanup failed");
                }
            })
        });
        self.spawn_watchers();
        self.spawn_discovery();
    }

    /// Notices edits to the configuration file and identity changes made by
    /// other processes such as the offline CLI.
    fn spawn_watchers(self: &Arc<Self>) {
        let app = self.clone();
        tokio::spawn(async move {
            let mtime = |p: &Option<PathBuf>| p.as_ref().and_then(|p| std::fs::metadata(p).ok()?.modified().ok());
            let (mut seen, mut db) = (mtime(&app.config_path), app.store.data_version().await.unwrap_or(0));
            loop {
                tokio::select! {
                    _ = app.shutting_down.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                let m = mtime(&app.config_path);
                if m != seen && m.is_some() {
                    seen = m;
                    if let Err(e) = app.reload_file("file", "watcher").await {
                        tracing::error!(error = %e, "configuration change rejected; previous version stays active");
                    }
                }
                if let Ok(v) = app.store.data_version().await
                    && v != db
                {
                    db = v;
                    let _ = app.refresh_auth().await;
                }
            }
        });
    }

    fn spawn_discovery(self: &Arc<Self>) {
        let app = self.clone();
        tokio::spawn(async move {
            let mut due: HashMap<String, Instant> = HashMap::new();
            loop {
                let snap = app.snap.load_full();
                for (name, p) in &snap.providers {
                    let every = match (p.cfg.discover_models, p.cfg.health_check_seconds) {
                        _ if !p.cfg.enabled => continue,
                        (true, 0) => p.cfg.discovery_ttl_seconds,
                        (true, h) => h.min(p.cfg.discovery_ttl_seconds),
                        (false, 0) => continue,
                        (false, h) => h,
                    };
                    if due.get(name).is_some_and(|t| *t > Instant::now()) {
                        continue;
                    }
                    let ok = app.discover(name).await;
                    if let Err(e) = &ok {
                        tracing::warn!(provider = name.as_str(), error = %e, "provider check failed");
                    }
                    // Look again soon after a failure so recovery is noticed.
                    due.insert(
                        name.clone(),
                        Instant::now() + Duration::from_secs(if ok.is_ok() { every.max(5) } else { every.clamp(5, 30) }),
                    );
                }
                tokio::select! {
                    _ = app.shutting_down.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        });
    }

    pub fn cache_l2(&self, cfg: &Config) -> Option<CacheBackend> {
        (cfg.cache.backend != CacheBackend::Memory).then_some(cfg.cache.backend)
    }
}

pub async fn save_epoch(store: &Store, e: String) -> Result<(), sluice_store::StoreError> {
    store
        .write(move |c| {
            Ok(c.execute("INSERT INTO meta(key,value) VALUES('redis_epoch',?1) ON CONFLICT(key) DO UPDATE SET value=?1", [e])
                .map(|_| ())?)
        })
        .await
}

fn build_snapshot(
    cfg: Arc<Config>,
    checksum: String,
    version: i64,
    old: &HashMap<String, Arc<Provider>>,
    discovered: &HashMap<String, Vec<Discovered>>,
) -> Result<Snapshot, String> {
    let mut providers = HashMap::new();
    for (name, p) in &cfg.providers {
        // Unchanged providers keep their connection pools and permits.
        let p = match old.get(name).filter(|o| o.cfg == *p) {
            Some(o) => o.clone(),
            None => Arc::new(
                Provider::new(name, p, cfg.security.allow_insecure_tls, |k| std::env::var(k).ok())
                    .map_err(|e| format!("providers.{name}: {e}"))?,
            ),
        };
        providers.insert(name.clone(), p);
    }
    let flat: Vec<Discovered> = discovered.values().flatten().cloned().collect();
    Ok(Snapshot { registry: Registry::build(&cfg, &flat), budget: Arc::new(budget_policy(&cfg)), cfg, checksum, version, providers })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn request_rate_is_right_when_the_window_overflows() {
        let r = Recent::default();
        for i in 0..20_000 {
            r.push(100_000 + i / 2, 5, None, true); // 2000 per second
        }
        let rps = r.summary(110_000)["requests_per_second"].as_f64().unwrap();
        assert!((rps - 2000.0).abs() < 10.0, "{rps}");
        let quiet = Recent::default();
        quiet.push(100_000, 5, None, true);
        assert_eq!(quiet.summary(100_001)["requests_per_second"].as_f64().unwrap(), 1.0 / 60.0);
    }
}
