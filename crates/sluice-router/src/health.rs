//! Circuit breakers, quota cooldowns, and live performance statistics.

use serde::Serialize;
use sluice_config::Breaker as Cfg;
use sluice_core::FailureClass;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
    Disabled,
}

#[derive(Debug, Default)]
struct Entry {
    failures: VecDeque<i64>,
    open_until: Option<i64>,
    /// Consecutive trips without a success, driving the adaptive cooldown.
    trips: u32,
    probes: u32,
    disabled: bool,
    /// Quota or rate-limit pause, independent of health.
    cooldown: Option<(i64, FailureClass)>,
    last_error: Option<FailureClass>,
}

impl Entry {
    fn state(&self, now: i64) -> BreakerState {
        match self.open_until {
            _ if self.disabled => BreakerState::Disabled,
            None => BreakerState::Closed,
            Some(t) if now < t => BreakerState::Open,
            Some(_) => BreakerState::HalfOpen,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BreakerView {
    pub key: String,
    pub state: BreakerState,
    pub recent_failures: usize,
    pub open_until: Option<i64>,
    pub cooldown_until: Option<i64>,
    pub cooldown_reason: Option<FailureClass>,
    pub last_error: Option<FailureClass>,
}

#[derive(Debug, Default)]
pub struct Stats {
    pub active: AtomicUsize,
    inner: Mutex<StatsInner>,
}
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct StatsInner {
    pub ttft_ms: Option<f64>,
    pub tokens_per_second: Option<f64>,
    /// Exponentially weighted success rate.
    pub success: Option<f64>,
    pub samples: u64,
}
impl Stats {
    pub fn snapshot(&self) -> StatsInner {
        *lock(&self.inner)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}
fn ewma(old: Option<f64>, new: f64) -> Option<f64> {
    Some(old.map_or(new, |o| o * 0.8 + new * 0.2))
}

/// Keys look like `provider:x`, `model:x/y`, and `credential:x#0`.
#[derive(Debug, Default)]
pub struct Health {
    entries: Mutex<HashMap<String, Entry>>,
    stats: Mutex<HashMap<String, Arc<Stats>>>,
}

impl Health {
    /// Why the key cannot be used now, without claiming a probe slot.
    pub fn blocked(&self, key: &str, cfg: &Cfg, now: i64) -> Option<String> {
        let g = lock(&self.entries);
        let e = g.get(key)?;
        if e.disabled {
            return Some("administratively disabled".into());
        }
        if let Some((t, why)) = e.cooldown
            && now < t
        {
            return Some(format!("{} for another {}s", why.as_str(), ((t - now) as u64).div_ceil(1000)));
        }
        if !cfg.enabled {
            return None;
        }
        match e.state(now) {
            BreakerState::Open => Some("circuit open".into()),
            BreakerState::HalfOpen if e.probes >= cfg.half_open_requests => Some("circuit half-open, probes in flight".into()),
            _ => None,
        }
    }

    /// Claims permission for one attempt; half-open circuits admit a bounded
    /// number of probes. Balance with `success`, `failure`, or `release`.
    pub fn acquire(&self, key: &str, cfg: &Cfg, now: i64) -> bool {
        if self.blocked(key, cfg, now).is_some() {
            return false;
        }
        let mut g = lock(&self.entries);
        if let Some(e) = g.get_mut(key)
            && cfg.enabled
            && e.state(now) == BreakerState::HalfOpen
        {
            if e.probes >= cfg.half_open_requests {
                return false;
            }
            e.probes += 1;
        }
        true
    }

    pub fn release(&self, key: &str) {
        if let Some(e) = lock(&self.entries).get_mut(key) {
            e.probes = e.probes.saturating_sub(1);
        }
    }

    pub fn success(&self, key: &str) {
        if let Some(e) = lock(&self.entries).get_mut(key) {
            // An administrative disable outlives any in-flight success.
            *e = Entry { disabled: e.disabled, cooldown: e.cooldown, ..Entry::default() };
        }
    }

    /// Records a health failure. Returns true when this trips the breaker.
    pub fn failure(&self, key: &str, class: FailureClass, cfg: &Cfg, now: i64) -> bool {
        let mut g = lock(&self.entries);
        let e = g.entry(key.to_string()).or_default();
        e.last_error = Some(class);
        let half_open = e.state(now) == BreakerState::HalfOpen;
        e.probes = e.probes.saturating_sub(1);
        e.failures.push_back(now);
        let horizon = now - cfg.window_seconds as i64 * 1000;
        while e.failures.front().is_some_and(|t| *t < horizon) || e.failures.len() > 1024 {
            e.failures.pop_front();
        }
        let already_open = e.state(now) == BreakerState::Open;
        if already_open || !(half_open || e.failures.len() >= cfg.failure_threshold as usize) {
            return false;
        }
        let secs = cfg.cooldown_seconds.saturating_mul(1 << e.trips.min(16)).min(cfg.max_cooldown_seconds.max(cfg.cooldown_seconds));
        e.trips += 1;
        e.open_until = Some(now + secs as i64 * 1000);
        e.probes = 0;
        e.failures.clear();
        true
    }

    /// Pauses use until `until` because of quota or rate limits.
    pub fn cooldown(&self, key: &str, until: i64, why: FailureClass) {
        let mut g = lock(&self.entries);
        let e = g.entry(key.to_string()).or_default();
        if e.cooldown.is_none_or(|(t, _)| t < until) {
            e.cooldown = Some((until, why));
        }
        e.last_error = Some(why);
    }

    /// Earliest time any of the keys leaves a cooldown.
    pub fn cooldown_until(&self, key: &str, now: i64) -> Option<i64> {
        lock(&self.entries).get(key)?.cooldown.map(|c| c.0).filter(|t| *t > now)
    }

    pub fn set_disabled(&self, key: &str, disabled: bool) {
        lock(&self.entries).entry(key.to_string()).or_default().disabled = disabled;
    }

    /// Manual reset; keeps an administrative disable in place.
    pub fn reset(&self, key: &str) -> bool {
        match lock(&self.entries).get_mut(key) {
            Some(e) => {
                *e = Entry { disabled: e.disabled, ..Entry::default() };
                true
            }
            None => false,
        }
    }

    pub fn list(&self, now: i64) -> Vec<BreakerView> {
        let mut v: Vec<_> = lock(&self.entries)
            .iter()
            .map(|(k, e)| BreakerView {
                key: k.clone(),
                state: e.state(now),
                recent_failures: e.failures.len(),
                open_until: e.open_until.filter(|t| *t > now),
                cooldown_until: e.cooldown.map(|c| c.0).filter(|t| *t > now),
                cooldown_reason: e.cooldown.filter(|c| c.0 > now).map(|c| c.1),
                last_error: e.last_error,
            })
            .collect();
        v.sort_by(|a, b| a.key.cmp(&b.key));
        v
    }

    pub fn stats(&self, model: &str) -> Arc<Stats> {
        let mut g = lock(&self.stats);
        if let Some(s) = g.get(model) {
            return s.clone();
        }
        g.entry(model.to_string()).or_default().clone()
    }

    pub fn observe(&self, model: &str, ok: bool, ttft_ms: Option<f64>, tps: Option<f64>) {
        let s = self.stats(model);
        let mut g = lock(&s.inner);
        g.samples += 1;
        g.success = ewma(g.success, if ok { 1.0 } else { 0.0 });
        if let Some(t) = ttft_ms {
            g.ttft_ms = ewma(g.ttft_ms, t);
        }
        if let Some(t) = tps {
            g.tokens_per_second = ewma(g.tokens_per_second, t);
        }
    }
}

/// Counts an in-flight request against a model for as long as it lives.
pub struct ActiveGuard(Arc<Stats>);
impl ActiveGuard {
    pub fn new(s: Arc<Stats>) -> Self {
        s.active.fetch_add(1, Ordering::Relaxed);
        Self(s)
    }
}
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FailureClass::Outage;

    fn cfg() -> Cfg {
        Cfg {
            failure_threshold: 3,
            cooldown_seconds: 10,
            window_seconds: 60,
            half_open_requests: 2,
            max_cooldown_seconds: 30,
            ..Default::default()
        }
    }

    #[test]
    fn opens_probes_and_recovers() {
        let (h, c) = (Health::default(), cfg());
        assert!(!h.failure("k", Outage, &c, 0));
        assert!(!h.failure("k", Outage, &c, 1));
        assert!(h.acquire("k", &c, 2));
        assert!(h.failure("k", Outage, &c, 2));
        assert!(!h.acquire("k", &c, 3));
        // Cooldown over: exactly two probes are admitted.
        assert!(h.acquire("k", &c, 10_002) && h.acquire("k", &c, 10_002));
        assert!(!h.acquire("k", &c, 10_002));
        h.release("k");
        assert!(h.acquire("k", &c, 10_002));
        // A failed probe reopens for twice as long.
        assert!(h.failure("k", Outage, &c, 10_003));
        assert!(!h.acquire("k", &c, 30_002));
        assert!(h.acquire("k", &c, 30_003));
        h.success("k");
        assert_eq!(h.list(30_003)[0].state, BreakerState::Closed);
    }

    #[test]
    fn old_failures_age_out() {
        let (h, c) = (Health::default(), cfg());
        h.failure("k", Outage, &c, 0);
        h.failure("k", Outage, &c, 1);
        assert!(!h.failure("k", Outage, &c, 61_000));
    }

    #[test]
    fn disable_survives_success_and_reset() {
        let (h, c) = (Health::default(), cfg());
        h.set_disabled("k", true);
        h.success("k");
        h.reset("k");
        assert!(!h.acquire("k", &c, 0));
        h.set_disabled("k", false);
        assert!(h.acquire("k", &c, 0));
    }

    #[test]
    fn cooldown_survives_unrelated_success() {
        let (h, c) = (Health::default(), cfg());
        h.cooldown("k", 5_000, FailureClass::QuotaExhausted);
        h.success("k");
        assert!(h.blocked("k", &c, 4_999).unwrap().contains("quota_exhausted"));
        assert!(h.blocked("k", &c, 5_000).is_none());
    }
}
