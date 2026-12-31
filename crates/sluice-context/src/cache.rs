//! Tenant-isolated response cache with request coalescing.

use lru::LruCache;
use serde::Serialize;
use serde_json::{Value, json};
use sluice_config::Cache as Cfg;
use sluice_core::{ChatRequest, ChatResponse, Money, Role, json::canonical_hash};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::watch;

/// Digest over everything that can influence the response or who may see it.
/// `scope` carries tenant, user, and permission identity.
pub fn cache_key(scope: &Value, req: &ChatRequest, versions: &Value) -> String {
    let mut r = serde_json::to_value(req).unwrap_or_default();
    if let Some(o) = r.as_object_mut() {
        // Delivery options do not change content.
        o.remove("stream");
        o.remove("include_usage");
    }
    canonical_hash(&json!([scope, r, versions]))
}

/// Scope for semantic lookup: everything except the final user message.
pub fn semantic_scope(scope: &Value, req: &ChatRequest, versions: &Value) -> Option<(String, String)> {
    let last = req.messages.last().filter(|m| m.role == Role::User && m.content.len() == 1)?;
    let text = last.joined_text();
    let mut r = req.clone();
    r.messages.pop();
    (!text.is_empty()).then(|| (cache_key(scope, &r, versions), text))
}

const DYNAMIC: &[&str] = &[
    "today",
    "now",
    "current",
    "latest",
    "tonight",
    "yesterday",
    "tomorrow",
    "this week",
    "news",
    "weather",
    "price",
    "random",
    "sekarang",
    "terbaru",
    "hari ini",
];

/// Whether a response may be stored and reused. `Err` names the reason.
pub fn cacheable(req: &ChatRequest, cfg: &Cfg, high_risk: bool, opted_in: bool) -> Result<(), &'static str> {
    if !cfg.enabled {
        return Err("disabled");
    }
    if high_risk {
        return Err("sensitive");
    }
    if !req.tools.is_empty() || req.messages.iter().any(|m| m.role == Role::Tool) {
        return Err("tools");
    }
    if cfg.require_deterministic && !opted_in && req.temperature != Some(0.0) {
        return Err("nondeterministic");
    }
    let last = req.messages.iter().rev().find(|m| m.role == Role::User).map(|m| m.joined_text().to_lowercase()).unwrap_or_default();
    let mut words = last.split(|c: char| !c.is_alphanumeric());
    if words.any(|w| DYNAMIC.contains(&w)) || DYNAMIC.iter().any(|d| d.contains(' ') && last.contains(d)) {
        return Err("time-sensitive");
    }
    Ok(())
}

struct Entry {
    response: Arc<ChatResponse>,
    /// What producing it cost, reported as savings on each hit.
    cost: Money,
    expires: i64,
    bytes: usize,
}

struct SemEntry {
    vector: HashMap<u64, f32>,
    /// Numbers and negations must match exactly.
    guard: Vec<String>,
    key: String,
}

#[derive(Default)]
struct Inner {
    entries: Option<LruCache<String, Entry>>,
    bytes: usize,
    semantic: HashMap<String, Vec<SemEntry>>,
    flights: HashMap<String, watch::Receiver<bool>>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CacheStats {
    pub hits: u64,
    pub semantic_hits: u64,
    pub misses: u64,
    pub coalesced: u64,
    pub evictions: u64,
    pub entries: usize,
    pub bytes: usize,
    pub saved: Money,
}

#[derive(Default)]
pub struct ResponseCache {
    inner: Mutex<Inner>,
    hits: AtomicU64,
    semantic_hits: AtomicU64,
    misses: AtomicU64,
    coalesced: AtomicU64,
    evictions: AtomicU64,
    saved: AtomicU64,
}

/// Result of asking to compute a missing key.
pub enum Begin {
    /// This caller computes; dropping the flight wakes any waiters.
    Leader(Flight),
    /// Another caller is computing. Wait, then look again.
    Wait(watch::Receiver<bool>),
}

pub struct Flight {
    cache: Arc<ResponseCache>,
    key: String,
    tx: watch::Sender<bool>,
}
impl Drop for Flight {
    fn drop(&mut self) {
        self.cache.lock().flights.remove(&self.key);
        let _ = self.tx.send(true);
    }
}

impl ResponseCache {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn get(&self, key: &str, now: i64) -> Option<Arc<ChatResponse>> {
        let mut g = self.lock();
        let hit = g.entries.as_mut()?.get(key).filter(|e| e.expires > now).map(|e| (e.response.clone(), e.cost));
        drop(g);
        let (r, cost) = hit?;
        self.hits.fetch_add(1, Ordering::Relaxed);
        self.saved.fetch_add(cost.0.max(0) as u64, Ordering::Relaxed);
        Some(r)
    }

    pub fn miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Approximate lookup within one scope. Conservative by construction:
    /// cosine over hashed word n-grams plus exact agreement on numbers,
    /// negations, and quoted terms.
    pub fn get_semantic(&self, scope: &str, text: &str, threshold: f64, now: i64) -> Option<Arc<ChatResponse>> {
        let (v, guard) = (vectorize(text), guards(text));
        let key = {
            let g = self.lock();
            let best = g
                .semantic
                .get(scope)?
                .iter()
                .filter(|e| e.guard == guard)
                .map(|e| (cosine(&v, &e.vector), &e.key))
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .filter(|(s, _)| *s as f64 >= threshold)?;
            best.1.clone()
        };
        let r = self.get(&key, now)?;
        self.semantic_hits.fetch_add(1, Ordering::Relaxed);
        Some(r)
    }

    pub fn put(&self, key: &str, response: Arc<ChatResponse>, cost: Money, semantic: Option<(String, String)>, cfg: &Cfg, now: i64) {
        let bytes = serde_json::to_vec(&*response).map_or(usize::MAX, |b| b.len()).saturating_add(key.len() + 128);
        let limit = cfg.max_memory_mb << 20;
        if bytes > cfg.max_entry_bytes || bytes > limit {
            return;
        }
        let mut g = self.lock();
        let inner = &mut *g;
        let map = inner.entries.get_or_insert_with(LruCache::unbounded);
        if let Some(old) = map.put(key.to_string(), Entry { response, cost, expires: now + cfg.ttl_seconds as i64 * 1000, bytes }) {
            inner.bytes -= old.bytes;
        }
        inner.bytes += bytes;
        while inner.bytes > limit {
            let Some((_, e)) = map.pop_lru() else { break };
            inner.bytes -= e.bytes;
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }
        if let Some((scope, text)) = semantic {
            if inner.semantic.len() >= 1024 {
                let live: HashSet<String> = map.iter().map(|(k, _)| k.clone()).collect();
                inner.semantic.retain(|_, v| {
                    v.retain(|e| live.contains(&e.key));
                    !v.is_empty()
                });
            }
            if inner.semantic.len() < 4096 {
                let v = inner.semantic.entry(scope).or_default();
                if v.len() >= 64 {
                    v.remove(0);
                }
                v.push(SemEntry { vector: vectorize(&text), guard: guards(&text), key: key.to_string() });
            }
        }
    }

    pub fn begin(self: &Arc<Self>, key: &str) -> Begin {
        let mut g = self.lock();
        if let Some(rx) = g.flights.get(key) {
            self.coalesced.fetch_add(1, Ordering::Relaxed);
            return Begin::Wait(rx.clone());
        }
        let (tx, rx) = watch::channel(false);
        g.flights.insert(key.to_string(), rx);
        Begin::Leader(Flight { cache: self.clone(), key: key.to_string(), tx })
    }

    pub fn clear(&self) -> usize {
        let mut g = self.lock();
        let n = g.entries.as_ref().map_or(0, |e| e.len());
        g.entries = None;
        g.semantic.clear();
        g.bytes = 0;
        n
    }

    pub fn stats(&self) -> CacheStats {
        let g = self.lock();
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        CacheStats {
            hits: l(&self.hits),
            semantic_hits: l(&self.semantic_hits),
            misses: l(&self.misses),
            coalesced: l(&self.coalesced),
            evictions: l(&self.evictions),
            entries: g.entries.as_ref().map_or(0, |e| e.len()),
            bytes: g.bytes,
            saved: Money(l(&self.saved) as i64),
        }
    }
}

fn words(t: &str) -> Vec<String> {
    t.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}
fn hash(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}
fn vectorize(t: &str) -> HashMap<u64, f32> {
    let w = words(t);
    let mut v = HashMap::new();
    for x in &w {
        *v.entry(hash(x)).or_insert(0.0) += 1.0;
    }
    for p in w.windows(2) {
        *v.entry(hash(&p.join(" "))).or_insert(0.0) += 0.5;
    }
    v
}
fn cosine(a: &HashMap<u64, f32>, b: &HashMap<u64, f32>) -> f32 {
    let dot: f32 = a.iter().filter_map(|(k, x)| Some(x * b.get(k)?)).sum();
    let n = |v: &HashMap<u64, f32>| v.values().map(|x| x * x).sum::<f32>().sqrt();
    dot / (n(a) * n(b)).max(f32::EPSILON)
}
fn guards(t: &str) -> Vec<String> {
    const NEG: &[&str] = &["not", "no", "never", "without", "except", "t", "tidak", "bukan", "jangan"];
    let mut g: Vec<String> = words(t).into_iter().filter(|w| NEG.contains(&w.as_str()) || w.chars().any(|c| c.is_numeric())).collect();
    g.extend(t.split(['"', '`']).skip(1).step_by(2).map(String::from));
    g
}

#[cfg(test)]
mod tests {
    use super::*;
    use sluice_core::{FinishReason, Message};

    fn req(t: &str) -> ChatRequest {
        ChatRequest { model: "m".into(), messages: vec![Message::text(Role::User, t)], temperature: Some(0.0), ..Default::default() }
    }
    fn resp(t: &str) -> Arc<ChatResponse> {
        Arc::new(ChatResponse {
            text: t.into(),
            reasoning: String::new(),
            thinking: vec![],
            tool_calls: vec![],
            finish: FinishReason::Stop,
            usage: None,
        })
    }

    #[test]
    fn key_covers_identity_and_parameters() {
        let base = cache_key(&json!({"tenant":"a","user":"u"}), &req("x"), &json!(1));
        assert_ne!(base, cache_key(&json!({"tenant":"b","user":"u"}), &req("x"), &json!(1)));
        assert_ne!(base, cache_key(&json!({"tenant":"a","user":"v"}), &req("x"), &json!(1)));
        assert_ne!(base, cache_key(&json!({"tenant":"a","user":"u"}), &req("x"), &json!(2)));
        for f in [
            |r: &mut ChatRequest| r.temperature = Some(0.5),
            |r: &mut ChatRequest| r.max_output_tokens = Some(1),
            |r: &mut ChatRequest| r.model = "n".into(),
            |r: &mut ChatRequest| {
                r.extra.insert("top_k".into(), json!(1));
            },
        ] {
            let mut r = req("x");
            f(&mut r);
            assert_ne!(base, cache_key(&json!({"tenant":"a","user":"u"}), &r, &json!(1)));
        }
        let streamed = ChatRequest { stream: true, ..req("x") };
        assert_eq!(base, cache_key(&json!({"tenant":"a","user":"u"}), &streamed, &json!(1)));
    }

    #[test]
    fn policy() {
        let c = Cfg::default();
        assert_eq!(cacheable(&req("define entropy"), &c, false, false), Ok(()));
        assert_eq!(cacheable(&req("define entropy"), &c, true, true), Err("sensitive"));
        assert_eq!(cacheable(&req("What is the weather?"), &c, false, true), Err("time-sensitive"));
        assert_eq!(cacheable(&ChatRequest { temperature: None, ..req("x") }, &c, false, false), Err("nondeterministic"));
    }

    #[test]
    fn expiry_and_memory_bound() {
        let c = Cfg { max_memory_mb: 1, ..Default::default() };
        let k = ResponseCache::default();
        k.put("a", resp("x"), Money(5), None, &c, 0);
        assert!(k.get("a", 299_999).is_some() && k.get("a", 300_000).is_none());
        for i in 0..50 {
            k.put(&i.to_string(), resp(&"y".repeat(100_000)), Money(0), None, &c, 0);
        }
        let s = k.stats();
        assert!(s.bytes <= 1 << 20 && s.evictions > 0 && s.saved == Money(5));
    }

    #[test]
    fn semantic_is_conservative_and_scoped() {
        let (c, k, v) = (Cfg::default(), ResponseCache::default(), json!(1));
        let a = json!("tenant-a");
        let q = "Explain how a hash map resolves collisions between keys";
        k.put("k", resp("r"), Money(0), semantic_scope(&a, &req(q), &v), &c, 0);
        let look = |s: &Value, t: &str| {
            let (scope, text) = semantic_scope(s, &req(t), &v).unwrap();
            k.get_semantic(&scope, &text, 0.97, 0).is_some()
        };
        assert!(look(&a, "explain how a hash map resolves collisions between keys?"));
        assert!(!look(&a, "Explain how a hash map does not resolve collisions between keys"));
        assert!(!look(&a, "Explain how 2 hash map resolves collisions between keys"));
        assert!(!look(&json!("tenant-b"), q), "never crosses tenants");
    }

    #[tokio::test]
    async fn coalesces_and_wakes_waiters() {
        let k = Arc::new(ResponseCache::default());
        let Begin::Leader(f) = k.begin("x") else { panic!() };
        let Begin::Wait(mut rx) = k.begin("x") else { panic!() };
        drop(f);
        rx.changed().await.unwrap();
        assert!(matches!(k.begin("x"), Begin::Leader(_)));
    }
}
