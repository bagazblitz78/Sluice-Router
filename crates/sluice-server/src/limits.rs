//! Bounded in-memory rate limiting and per-key concurrency.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const MAX_KEYS: usize = 50_000;

#[derive(Default)]
pub struct RateLimiter {
    buckets: Mutex<HashMap<String, (f64, i64)>>,
}

impl RateLimiter {
    /// Token bucket holding one minute of allowance. Returns the wait in
    /// milliseconds when exhausted.
    pub fn check(&self, key: &str, per_minute: u32, now: i64) -> Result<(), u64> {
        if per_minute == 0 {
            return Ok(());
        }
        let cap = per_minute as f64;
        let rate = cap / 60_000.0;
        let mut g = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if g.len() >= MAX_KEYS && !g.contains_key(key) {
            // Buckets idle for a minute are full again and carry no state.
            g.retain(|_, (_, t)| now - *t < 60_000);
            if g.len() >= MAX_KEYS {
                return Err(1000);
            }
        }
        let (tokens, last) = g.entry(key.to_string()).or_insert((cap, now));
        *tokens = (*tokens + (now - *last).max(0) as f64 * rate).min(cap);
        *last = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - *tokens) / rate).ceil() as u64)
        }
    }

    /// True when the key has no allowance left, without consuming any.
    pub fn exhausted(&self, key: &str, per_minute: u32, now: i64) -> bool {
        let g = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        per_minute > 0 && g.get(key).is_some_and(|(t, last)| t + (now - last).max(0) as f64 * per_minute as f64 / 60_000.0 < 1.0)
    }
}

#[derive(Default, Clone)]
pub struct KeyConcurrency(Arc<Mutex<HashMap<String, u32>>>);

pub struct KeyPermit(KeyConcurrency, String);

impl KeyConcurrency {
    pub fn acquire(&self, key: &str, max: u32) -> Option<KeyPermit> {
        let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let n = g.entry(key.to_string()).or_insert(0);
        if max > 0 && *n >= max {
            return None;
        }
        *n += 1;
        Some(KeyPermit(self.clone(), key.to_string()))
    }
}
impl Drop for KeyPermit {
    fn drop(&mut self) {
        let mut g = self.0.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = g.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                g.remove(&self.1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_refills() {
        let r = RateLimiter::default();
        assert!(r.check("k", 2, 0).is_ok() && r.check("k", 2, 0).is_ok());
        assert_eq!(r.check("k", 2, 0), Err(30_000));
        assert!(r.exhausted("k", 2, 0));
        assert!(r.check("k", 2, 30_000).is_ok());
        assert!(r.check("other", 2, 0).is_ok());
    }

    #[test]
    fn concurrency_releases() {
        let c = KeyConcurrency::default();
        let a = c.acquire("k", 1);
        assert!(a.is_some() && c.acquire("k", 1).is_none());
        drop(a);
        assert!(c.acquire("k", 1).is_some());
    }
}
