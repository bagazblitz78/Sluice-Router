//! Redis coordination for multiple replicas.
//!
//! Redis is authoritative for budget limits, rate limits, and freezes in this
//! mode; each replica still journals its own attempts in SQLite. Any doubt
//! about Redis state fails closed:
//!
//! - unreachable or slow: attempts are refused, never checked locally;
//! - lost data (restart without persistence, failover to an empty replica): the
//!   epoch marker no longer matches and spending stops until an operator
//!   adopts the new state;
//! - failover to a lagging replica: bounded by `wait_replicas`, which requires
//!   acknowledgements before an attempt is dispatched.

use redis::Script;
use redis::aio::ConnectionManager;
use sluice_config::{Coordination, Metric, Window};
use sluice_core::{Money, Usage};
use sluice_store::{BudgetPolicy, Denied, LimitHit, Reserve, StoreError, window_bounds};
use std::future::Future;
use std::time::Duration;

/// KEYS: epoch, freeze, reservation, counters... ARGV: expected epoch, cost,
/// then (limit, amount, ttl_seconds, hard) per counter.
const RESERVE: &str = r"
if redis.call('GET', KEYS[1]) ~= ARGV[1] then return {'epoch'} end
if redis.call('EXISTS', KEYS[3]) == 1 then return {'ok'} end
if tonumber(ARGV[2]) > 0 then
  local f = redis.call('GET', KEYS[2])
  if f then return {'frozen', f} end
end
for i = 4, #KEYS do
  local a = 3 + (i - 4) * 4
  local used = tonumber(redis.call('GET', KEYS[i]) or '0')
  if ARGV[a + 3] == '1' and tonumber(ARGV[a + 1]) > 0 and used + tonumber(ARGV[a + 1]) > tonumber(ARGV[a]) then
    return {'denied', tostring(i - 3), string.format('%.0f', used)}
  end
end
for i = 4, #KEYS do
  local a = 3 + (i - 4) * 4
  redis.call('INCRBY', KEYS[i], ARGV[a + 1])
  if ARGV[a + 2] ~= '0' then redis.call('EXPIRE', KEYS[i], ARGV[a + 2]) end
  redis.call('HSET', KEYS[3], KEYS[i], ARGV[a + 1])
end
redis.call('HSET', KEYS[3], '_', '1')
return {'ok'}
";

/// KEYS: epoch, reservation. ARGV: epoch, then counter key / actual pairs.
/// Deleting the reservation makes settlement idempotent.
const SETTLE: &str = r"
if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 'epoch' end
local held = redis.call('HGETALL', KEYS[2])
if #held == 0 then return 'gone' end
local actual = {}
for i = 2, #ARGV, 2 do actual[ARGV[i]] = tonumber(ARGV[i + 1]) end
for i = 1, #held, 2 do
  if held[i] ~= '_' and redis.call('EXISTS', held[i]) == 1 then
    redis.call('INCRBY', held[i], string.format('%.0f', (actual[held[i]] or 0) - tonumber(held[i + 1])))
  end
end
redis.call('DEL', KEYS[2])
return 'ok'
";

const RATE: &str = r"
local n = redis.call('INCR', KEYS[1])
if n == 1 then redis.call('PEXPIRE', KEYS[1], 60000) end
if n > tonumber(ARGV[1]) then return redis.call('PTTL', KEYS[1]) end
return -1
";

pub struct Redis {
    conn: ConnectionManager,
    prefix: String,
    timeout: Duration,
    wait_replicas: u32,
    epoch: tokio::sync::RwLock<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum CoordError {
    #[error("Redis is unavailable: {0}")]
    Unavailable(String),
    #[error("Redis lost its budget state; an operator must run `sluice budget adopt-redis`")]
    EpochMismatch,
}
impl From<CoordError> for StoreError {
    fn from(e: CoordError) -> Self {
        tracing::error!(error = %e, "coordination failure; refusing to spend");
        StoreError::Closed
    }
}

pub type Counters = Vec<(String, Metric, i64)>;

impl Redis {
    /// `known_epoch` is what this replica saw last. `None` on first contact.
    pub async fn connect(cfg: &Coordination, url: &str, known_epoch: Option<String>) -> Result<Self, String> {
        let client = redis::Client::open(url).map_err(|_| "invalid Redis URL".to_string())?;
        let timeout = Duration::from_millis(cfg.timeout_ms);
        let conn = tokio::time::timeout(Duration::from_secs(5), ConnectionManager::new(client))
            .await
            .map_err(|_| "Redis connection timed out".to_string())?
            .map_err(|e| format!("cannot connect to Redis: {}", e.category()))?;
        let me =
            Self { conn, prefix: format!("{{{}}}", cfg.key_prefix), timeout, wait_replicas: cfg.wait_replicas, epoch: Default::default() };
        let key = me.key("epoch");
        let epoch = match known_epoch {
            Some(e) => e,
            // First contact: join the existing epoch or create one atomically.
            None => {
                let _: Option<String> =
                    me.run(redis::cmd("SET").arg(&key).arg(sluice_core::new_id("epoch")).arg("NX")).await.map_err(|e| e.to_string())?;
                me.run(redis::cmd("GET").arg(&key)).await.map_err(|e| e.to_string())?
            }
        };
        *me.epoch.write().await = epoch;
        Ok(me)
    }

    fn key(&self, k: &str) -> String {
        format!("{}:{k}", self.prefix)
    }

    async fn limit<T>(&self, f: impl Future<Output = redis::RedisResult<T>>) -> Result<T, CoordError> {
        match tokio::time::timeout(self.timeout, f).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(CoordError::Unavailable(e.category().to_string())),
            Err(_) => Err(CoordError::Unavailable("timed out".into())),
        }
    }
    async fn run<T: redis::FromRedisValue>(&self, c: &redis::Cmd) -> Result<T, CoordError> {
        let mut conn = self.conn.clone();
        self.limit(c.query_async(&mut conn)).await
    }

    pub async fn epoch(&self) -> String {
        self.epoch.read().await.clone()
    }
    pub async fn healthy(&self) -> Result<(), CoordError> {
        let e: Option<String> = self.run(redis::cmd("GET").arg(self.key("epoch"))).await?;
        if e.as_deref() == Some(self.epoch().await.as_str()) { Ok(()) } else { Err(CoordError::EpochMismatch) }
    }
    /// Accepts whatever state Redis has now, after operator review.
    pub async fn adopt(&self) -> Result<String, CoordError> {
        let key = self.key("epoch");
        let _: Option<String> = self.run(redis::cmd("SET").arg(&key).arg(sluice_core::new_id("epoch")).arg("NX")).await?;
        let e: String = self.run(redis::cmd("GET").arg(&key)).await?;
        *self.epoch.write().await = e.clone();
        Ok(e)
    }

    fn counters(&self, p: &BudgetPolicy, r: &Reserve, now: i64) -> Vec<(String, usize, i64, (i64, i64))> {
        let mut out: Vec<(String, usize, i64, (i64, i64))> = vec![];
        for (n, l) in p.limits.iter().enumerate() {
            let (Some(e), Some(dim)) = (r.dims.entity(l.scope), r.dims.key(l.scope)) else { continue };
            if l.entity != "*" && l.entity != e {
                continue;
            }
            let b = window_bounds(l.window, now, p.tz);
            let i = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
            let amount = match l.metric {
                Metric::Cost => r.exposure().0,
                Metric::InputTokens | Metric::CachedTokens => i(r.max_input),
                Metric::OutputTokens | Metric::ReasoningTokens => i(r.max_output),
                Metric::TotalTokens => i(r.max_input + r.max_output),
                Metric::ToolResultTokens => i(r.tool_result_tokens),
            };
            // Named by meaning, not position, so reordering limits is harmless.
            let key = self.key(&format!("b:{:?}:{:?}:{}:{dim}:{}", l.metric, l.window, l.hard as u8, b.0));
            match out.iter_mut().find(|c| c.0 == key) {
                // Two limits on one dimension: only the tighter one matters.
                Some(c) if l.value < p.limits[c.1].value => c.1 = n,
                Some(_) => {}
                None => out.push((key, n, amount, b)),
            }
        }
        out
    }

    /// Atomically checks and reserves across all limits. Returns the counters
    /// touched, needed for settlement.
    pub async fn reserve(&self, p: &BudgetPolicy, r: &Reserve, now: i64) -> Result<Result<Counters, Denied>, CoordError> {
        let cs = self.counters(p, r, now);
        let script = Script::new(RESERVE);
        let mut inv = script.prepare_invoke();
        inv.key(self.key("epoch")).key(self.key("freeze")).key(self.key(&format!("r:{}", r.id)));
        inv.arg(self.epoch().await).arg(r.exposure().0);
        for (k, n, amount, b) in &cs {
            let l = &p.limits[*n];
            // Keep closed windows long enough for late settlements.
            let ttl = match l.window {
                Window::Total if l.scope == sluice_config::Scope::Request => 86_400,
                Window::Total => 0,
                _ => (b.1 - now) / 1000 + 172_800,
            };
            inv.key(k).arg(l.value).arg(*amount).arg(ttl).arg(l.hard as u8);
        }
        let mut conn = self.conn.clone();
        let out: Vec<String> = self.limit(inv.invoke_async(&mut conn)).await?;
        match out.first().map(String::as_str) {
            Some("ok") => {}
            Some("epoch") => return Err(CoordError::EpochMismatch),
            Some("frozen") => return Ok(Err(Denied::Frozen(out.get(1).cloned().unwrap_or_default()))),
            _ => {
                let i: usize = out.get(1).and_then(|v| v.parse().ok()).unwrap_or(1);
                let (_, n, requested, b) = &cs[(i - 1).min(cs.len() - 1)];
                let l = &p.limits[*n];
                return Ok(Err(Denied::Limit(LimitHit {
                    limit_id: l.id.clone(),
                    scope: l.scope,
                    window: l.window,
                    metric: l.metric,
                    limit: l.value,
                    used: out.get(2).and_then(|v| v.parse().ok()).unwrap_or(0),
                    requested: *requested,
                    resets_at_ms: (b.1 != i64::MAX).then_some(b.1),
                })));
            }
        }
        let counters: Counters = cs.iter().map(|(k, n, ..)| (k.clone(), p.limits[*n].metric, 0)).collect();
        if self.wait_replicas > 0 {
            let ms = self.timeout.as_millis() as u64;
            let acked: Result<u32, _> = self.run(redis::cmd("WAIT").arg(self.wait_replicas).arg(ms.saturating_sub(50).max(1))).await;
            if !matches!(acked, Ok(n) if n >= self.wait_replicas) {
                // Best effort: an unreleased hold only over-counts.
                let _ = self.settle(&r.id, &counters, None).await;
                return Err(CoordError::Unavailable("reservation was not replicated".into()));
            }
        }
        Ok(Ok(counters))
    }

    /// `None` releases everything. Unsettled reservations stay counted.
    pub async fn settle(&self, id: &str, counters: &Counters, actual: Option<(Money, Usage)>) -> Result<(), CoordError> {
        let script = Script::new(SETTLE);
        let mut inv = script.prepare_invoke();
        inv.key(self.key("epoch")).key(self.key(&format!("r:{id}"))).arg(self.epoch().await);
        for (k, m, _) in counters {
            let v = actual.map_or(0, |(c, u)| match m {
                Metric::Cost => c.0,
                Metric::InputTokens => u.input as i64,
                Metric::OutputTokens => u.output as i64,
                Metric::CachedTokens => u.cached_input as i64,
                Metric::ReasoningTokens => u.reasoning as i64,
                Metric::TotalTokens => u.total() as i64,
                Metric::ToolResultTokens => 0,
            });
            inv.arg(k).arg(v);
        }
        let mut conn = self.conn.clone();
        let out: String = self.limit(inv.invoke_async(&mut conn)).await?;
        if out == "epoch" { Err(CoordError::EpochMismatch) } else { Ok(()) }
    }

    /// Fixed one-minute window shared by all replicas. `Err` is the wait in ms.
    pub async fn rate(&self, key: &str, per_minute: u32) -> Result<Result<(), u64>, CoordError> {
        let script = Script::new(RATE);
        let mut inv = script.prepare_invoke();
        inv.key(self.key(&format!("rl:{key}"))).arg(per_minute);
        let mut conn = self.conn.clone();
        let w: i64 = self.limit(inv.invoke_async(&mut conn)).await?;
        Ok(if w < 0 { Ok(()) } else { Err(w as u64) })
    }

    pub async fn set_freeze(&self, reason: Option<&str>) -> Result<(), CoordError> {
        let k = self.key("freeze");
        match reason {
            Some(r) => self.run::<()>(redis::cmd("SET").arg(k).arg(r)).await,
            None => self.run::<()>(redis::cmd("DEL").arg(k)).await,
        }
    }
    pub async fn freeze_reason(&self) -> Result<Option<String>, CoordError> {
        self.run(redis::cmd("GET").arg(self.key("freeze"))).await
    }
    pub async fn cache_get(&self, key: &str) -> Option<Vec<u8>> {
        self.run::<Option<Vec<u8>>>(redis::cmd("GET").arg(self.key(&format!("c:{key}")))).await.ok()?
    }
    pub async fn cache_put(&self, key: &str, v: Vec<u8>, ttl_s: u64) {
        let _ = self.run::<()>(redis::cmd("SET").arg(self.key(&format!("c:{key}"))).arg(v).arg("EX").arg(ttl_s.max(1))).await;
    }
}
