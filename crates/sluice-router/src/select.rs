//! Eligibility filtering and scoring.
//!
//! Hard rules run first and can only remove models. Scoring then orders what is
//! left. Every component is normalized to [0, 1] across the eligible set:
//!
//! - cost preference    = 1 - cost / max(cost)
//! - latency preference = 1 - ttft / max(ttft), 0.5 when unmeasured
//! - reliability        = configured score blended with the live success rate
//! - availability       = 1 - active / max_concurrency

use crate::classify::{Category, Classification, Risk};
use crate::health::Health;
use crate::registry::{Model, Registry, UNKNOWN_CONTEXT};
use crate::session::SessionView;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sluice_config::{Alias, Canary, Capability, Config, Privacy, Strategy, Tenant, glob_match};
use sluice_core::{ChatRequest, ErrorKind, GatewayError, Money, ResponseFormat};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Trusted restrictions resolved from the caller's identity.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CallerPolicy {
    pub allow_models: Vec<String>,
    pub deny_models: Vec<String>,
    pub key_models: Vec<String>,
    pub min_privacy: Privacy,
    pub residency: Vec<String>,
    pub free_only: bool,
}

impl CallerPolicy {
    pub fn from_tenant(t: Option<&Tenant>) -> Self {
        let d = Tenant::default();
        let t = t.unwrap_or(&d);
        Self {
            allow_models: t.allow_models.clone(),
            deny_models: t.deny_models.clone(),
            key_models: vec![],
            min_privacy: t.min_privacy,
            residency: t.residency.clone(),
            free_only: t.free_only,
        }
    }
    /// Whether policy lets this caller know about and use the model.
    pub fn permits(&self, id: &str) -> bool {
        let any = |l: &[String]| l.iter().any(|g| glob_match(g, id));
        any(&self.allow_models) && !any(&self.deny_models) && (self.key_models.is_empty() || any(&self.key_models))
    }
}

/// Capabilities the request cannot do without.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NeedCaps(pub Vec<Capability>);

impl NeedCaps {
    pub fn of(r: &ChatRequest) -> Self {
        let mut v = vec![];
        let mut add = |c, on| {
            if on {
                v.push(c)
            }
        };
        add(Capability::Tools, !r.tools.is_empty());
        add(Capability::ParallelTools, r.parallel_tool_calls == Some(true) && !r.tools.is_empty());
        add(Capability::Streaming, r.stream);
        add(Capability::JsonMode, r.response_format == ResponseFormat::JsonObject);
        add(Capability::JsonSchema, matches!(r.response_format, ResponseFormat::JsonSchema { .. }));
        add(Capability::Vision, r.has_images());
        add(Capability::Audio, r.has_audio());
        add(Capability::Reasoning, r.reasoning_effort.as_deref().is_some_and(|e| e != "none"));
        Self(v)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Candidate {
    pub model: String,
    pub provider: String,
    pub score: f64,
    /// Likely cost, for comparison only.
    pub estimated_cost: Option<Money>,
    /// Most this attempt could cost; what gets reserved.
    pub max_cost: Option<Money>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Excluded {
    pub model: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Decision {
    pub requested: String,
    pub category: Category,
    pub level: u8,
    pub risk: Risk,
    pub confidence: f64,
    pub strategy: Strategy,
    pub selected: Option<Candidate>,
    pub fallbacks: Vec<Candidate>,
    pub excluded: Vec<Excluded>,
    pub min_quality: f64,
    pub canary: Option<String>,
    pub affinity: bool,
    pub notes: Vec<String>,
    pub policy_version: String,
    pub duration_us: u64,
}

pub struct RouteInput<'a> {
    pub request: &'a ChatRequest,
    pub class: &'a Classification,
    pub need: NeedCaps,
    pub policy: &'a CallerPolicy,
    pub session: Option<&'a SessionView>,
    /// Likely and maximum token counts.
    pub input_estimate: u64,
    pub input_bound: u64,
    /// Client-requested output cap, if any.
    pub max_output: Option<u64>,
    pub default_max_output: u64,
    pub request_budget: Option<Money>,
    pub allow_unknown_pricing: bool,
    /// Stable identities for canary hashing.
    pub tenant: &'a str,
    pub user: &'a str,
    pub session_id: &'a str,
    pub now: i64,
    /// Drives weighted-random choice; recorded for replay.
    pub seed: u64,
    /// Adapter- or provider-level objections (unsupported field, no credential).
    pub object: &'a dyn Fn(&Model) -> Option<String>,
}

impl RouteInput<'_> {
    /// Output cap that will actually be sent to this model.
    pub fn output_cap(&self, m: &Model) -> u64 {
        let want = self.max_output.unwrap_or(self.default_max_output);
        match (self.max_output, m.max_output_tokens) {
            (None, Some(limit)) => want.min(limit),
            _ => want,
        }
    }
}

#[derive(Default, Debug, Clone, Serialize)]
pub struct CanaryStats {
    pub samples: u64,
    pub errors: u64,
    pub ttft_sum_ms: f64,
    pub cost: Money,
    pub disabled_reason: Option<String>,
}

/// Mutable routing state that outlives configuration reloads.
#[derive(Default)]
pub struct Router {
    pub health: Health,
    rr: AtomicU64,
    canaries: Mutex<HashMap<String, CanaryStats>>,
}

fn unit_hash(parts: &[&str]) -> f64 {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    let d = h.finalize();
    let n = u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]);
    (n >> 11) as f64 / (1u64 << 53) as f64
}

/// Built-in aliases, used unless configuration defines the same name.
pub fn builtin_alias(name: &str) -> Option<Alias> {
    let a = Alias::default();
    Some(match name {
        "sluice-auto" => a,
        "sluice-fast" => Alias { strategy: Some(Strategy::LowestLatency), ..a },
        "sluice-cheap" => Alias { strategy: Some(Strategy::Cheapest), ..a },
        "sluice-free" => Alias { free_only: true, ..a },
        "sluice-balanced" => Alias { strategy: Some(Strategy::Balanced), ..a },
        "sluice-smart" => Alias { strategy: Some(Strategy::HighestQuality), ..a },
        "sluice-coder" => Alias { strategy: Some(Strategy::BestValue), tags: vec!["coding".into()], ..a },
        "sluice-reasoning" => Alias { strategy: Some(Strategy::HighestQuality), require: vec![Capability::Reasoning], ..a },
        "sluice-agent" => Alias { strategy: Some(Strategy::Balanced), require: vec![Capability::Tools], ..a },
        "sluice-long-context" => Alias { min_context: 128_000, ..a },
        "sluice-private" => Alias { strategy: Some(Strategy::PrivacyFirst), min_privacy: Some(Privacy::NoTraining), ..a },
        "sluice-local" => Alias { local_only: true, ..a },
        _ => return None,
    })
}
pub const BUILTIN_ALIASES: [&str; 12] = [
    "sluice-auto",
    "sluice-fast",
    "sluice-cheap",
    "sluice-free",
    "sluice-balanced",
    "sluice-smart",
    "sluice-coder",
    "sluice-reasoning",
    "sluice-agent",
    "sluice-long-context",
    "sluice-private",
    "sluice-local",
];

/// All alias names available under a configuration.
pub fn alias_names(cfg: &Config) -> Vec<String> {
    let mut v: Vec<String> = BUILTIN_ALIASES.iter().map(|s| s.to_string()).collect();
    v.extend(cfg.aliases.keys().filter(|k| !BUILTIN_ALIASES.contains(&k.as_str())).cloned());
    v
}

struct Scored {
    model: Arc<Model>,
    quality: f64,
    est: Option<Money>,
    max: Option<Money>,
}

impl Router {
    pub fn route(&self, cfg: &Config, reg: &Registry, version: &str, i: &RouteInput<'_>) -> Result<Decision, GatewayError> {
        let started = std::time::Instant::now();
        let name = if i.request.model.is_empty() || i.request.model == "auto" {
            cfg.routing.default_model.as_str()
        } else {
            i.request.model.as_str()
        };
        let alias = cfg.aliases.get(name).cloned().or_else(|| builtin_alias(name));
        let explicit = if alias.is_none() { reg.resolve(name).cloned() } else { None };
        // Denied and unknown models are indistinguishable to the caller.
        if alias.is_none() && explicit.as_ref().is_none_or(|m| !i.policy.permits(&m.id)) {
            return Err(GatewayError::new(ErrorKind::NotFound, format!("model {name:?} not found")));
        }
        let mut notes = vec![];
        let mut level = i.class.level;
        if i.class.confidence < cfg.routing.min_confidence && level < 5 {
            level += 1;
            notes.push("low-confidence classification: using the next level".into());
        }
        if let Some(s) = i.session.filter(|s| s.escalation > 0) {
            level = (level + s.escalation).min(6);
            notes.push(format!("session escalated by {} after repeated failures", s.escalation));
        }
        let mut a = alias.clone().unwrap_or_default();
        let level_floor = cfg.routing.min_quality_by_level[level.min(6) as usize];
        // Naming a model is an informed choice; floors apply to alias routing.
        let min_quality = if explicit.is_some() { 0.0 } else { a.min_quality.max(level_floor) };

        // The built-in coder alias prefers models tagged "coding" but must also
        // work before anyone has tagged one.
        if name == "sluice-coder"
            && !cfg.aliases.contains_key(name)
            && !reg.iter().any(|m| i.policy.permits(&m.id) && a.tags.iter().all(|t| m.tags.contains(t)))
        {
            a.tags.clear();
            notes.push("no model is tagged \"coding\": considering all models".into());
        }

        let mut excluded = vec![];
        let mut hidden = 0usize;
        let mut ok: Vec<Scored> = vec![];
        for m in reg.iter() {
            if !i.policy.permits(&m.id) {
                hidden += 1;
                continue;
            }
            if let Some(e) = &explicit {
                if m.id != e.id && !cfg.routing.fallback_for_explicit_model {
                    continue;
                }
            } else if (!a.models.is_empty() && !a.models.iter().any(|g| glob_match(g, &m.id))) || !a.tags.iter().all(|t| m.tags.contains(t))
            {
                excluded.push(Excluded { model: m.id.clone(), reason: "not in alias pool".into() });
                continue;
            }
            match self.eligible(cfg, m, &a, min_quality, i) {
                Ok(s) => ok.push(s),
                Err(reason) => excluded.push(Excluded { model: m.id.clone(), reason }),
            }
        }
        if hidden > 0 {
            notes.push(format!("{hidden} models hidden by tenant or key policy"));
        }

        let strategy = a.strategy.unwrap_or(cfg.routing.strategy);
        let mut ranked = self.rank(cfg, strategy, ok, i);
        let mut canary = None;
        let mut affinity = false;
        if let Some(e) = &explicit {
            promote(&mut ranked, &e.id);
        } else {
            let sticky = (cfg.routing.session_affinity || strategy == Strategy::SessionAffinity)
                .then_some(i.session)
                .flatten()
                .filter(|s| s.alias.as_deref() == Some(name) && i.now - s.last_at < cfg.routing.session_affinity_ttl_seconds as i64 * 1000);
            if let Some(m) = sticky.and_then(|s| s.model.as_deref()) {
                affinity = promote(&mut ranked, m);
            }
            if let Some(c) = self.canary_for(&cfg.routing.canaries, name, i) {
                if promote(&mut ranked, &c.model) {
                    canary = Some(c.name.clone());
                    affinity = false;
                } else {
                    notes.push(format!("canary {:?} matched but {} is not eligible", c.name, c.model));
                }
            }
        }
        if i.class.risk >= Risk::High
            && !cfg.routing.allow_capability_downgrade
            && let Some(q) = ranked.first().map(|(s, _)| s.quality)
        {
            let before = ranked.len();
            ranked.retain(|(s, _)| s.quality + 1e-9 >= q);
            if ranked.len() < before {
                notes.push("sensitive task: lower-quality fallbacks removed".into());
            }
        }
        let mut it = ranked.into_iter().map(|(s, score)| Candidate {
            model: s.model.id.clone(),
            provider: s.model.provider.clone(),
            score: (score * 1e4).round() / 1e4,
            estimated_cost: s.est,
            max_cost: s.max,
        });
        Ok(Decision {
            requested: name.to_string(),
            category: i.class.category,
            level,
            risk: i.class.risk,
            confidence: i.class.confidence,
            strategy,
            selected: it.next(),
            fallbacks: it.take(8).collect(),
            excluded,
            min_quality,
            canary,
            affinity,
            notes,
            policy_version: version.to_string(),
            duration_us: started.elapsed().as_micros() as u64,
        })
    }

    fn eligible(&self, cfg: &Config, m: &Arc<Model>, a: &Alias, min_quality: f64, i: &RouteInput<'_>) -> Result<Scored, String> {
        let p = cfg.providers.get(&m.provider).ok_or("provider not configured")?;
        if !p.enabled {
            return Err("provider disabled".into());
        }
        if !m.enabled {
            return Err("model disabled".into());
        }
        for c in i.need.0.iter().chain(&a.require) {
            if !m.capabilities.contains(c) {
                return Err(format!(
                    "lacks capability {}",
                    serde_json::to_value(c).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
                ));
            }
        }
        if a.local_only && !m.local {
            return Err("not a local model".into());
        }
        let floor = i.policy.min_privacy.max(a.min_privacy.unwrap_or_default());
        if m.privacy < floor {
            return Err(format!("privacy {:?} is below required {floor:?}", m.privacy));
        }
        if !i.policy.residency.is_empty() && !m.residency.as_ref().is_some_and(|r| i.policy.residency.contains(r)) {
            return Err("data residency not permitted".into());
        }
        let free_only = i.policy.free_only || a.free_only || cfg.budget.free_only;
        if free_only && !m.is_free() {
            return Err(if m.pricing.is_none() {
                "price unknown and only free models are allowed"
            } else {
                "paid model and only free models are allowed"
            }
            .into());
        }
        if m.pricing.is_none() && !i.allow_unknown_pricing {
            return Err("price unknown under strict spending policy".into());
        }
        let out = i.output_cap(m);
        if m.max_output_tokens.is_some_and(|l| out > l) {
            return Err(format!("requested {out} output tokens but the model allows {}", m.max_output_tokens.unwrap_or(0)));
        }
        if m.context() < a.min_context || i.input_estimate + out > m.context() {
            let unknown = if m.context_window.is_none() { format!(" (unknown window, assuming {UNKNOWN_CONTEXT})") } else { String::new() };
            return Err(format!("context window {} is insufficient for about {} tokens{unknown}", m.context(), i.input_estimate + out));
        }
        let quality = quality_for(m, i.class.category);
        if quality + 1e-9 < min_quality && !cfg.routing.allow_capability_downgrade {
            return Err(format!("quality {quality:.2} is below the {min_quality:.2} required for this task"));
        }
        let max = m.pricing.map(|p| p.max_exposure(i.input_bound, out));
        if let (Some(c), Some(b)) = (max, i.request_budget)
            && c > b
        {
            return Err(format!("could cost up to {c}, above the {b} request limit"));
        }
        for key in [format!("provider:{}", m.provider), format!("model:{}", m.id)] {
            if let Some(why) = self.health.blocked(&key, &cfg.circuit_breaker, i.now) {
                return Err(format!("{}: {why}", key.split(':').next().unwrap_or_default()));
            }
        }
        if let Some(why) = (i.object)(m) {
            return Err(why);
        }
        let est_out = i.class.features.estimated_output_tokens.min(out);
        let est = m.pricing.map(|p| p.charge(&sluice_core::Usage { input: i.input_estimate, output: est_out, ..Default::default() }));
        Ok(Scored { model: m.clone(), quality, est, max })
    }

    fn rank(&self, cfg: &Config, strategy: Strategy, v: Vec<Scored>, i: &RouteInput<'_>) -> Vec<(Scored, f64)> {
        // Unknown prices (only possible when policy allows them) rank as costliest.
        let known = v.iter().filter_map(|s| s.est).map(|m| m.0).max().unwrap_or(0) as f64;
        let max_cost = if v.iter().any(|s| s.est.is_none()) { known.max(1.0) * 2.0 } else { known };
        let cost = |s: &Scored| s.est.map_or(max_cost, |m| m.0 as f64);
        let live: BTreeMap<&str, _> = v
            .iter()
            .map(|s| {
                let st = self.health.stats(&s.model.id);
                (s.model.id.as_str(), (st.snapshot(), st.active.load(Ordering::Relaxed)))
            })
            .collect();
        let max_ttft = live.values().filter_map(|(s, _)| s.ttft_ms).fold(0.0, f64::max);
        let w = &cfg.routing.weights;
        let total = w.cost + w.quality + w.latency + w.reliability + w.availability;
        let rr_total: u64 = v.iter().map(|s| s.model.weight as u64).sum::<u64>().max(1);
        let rr_slot = if strategy == Strategy::WeightedRoundRobin { self.rr.fetch_add(1, Ordering::Relaxed) % rr_total } else { 0 };
        let mut acc = 0u64;
        let scores: Vec<f64> = v
            .iter()
            .map(|s| {
                let (st, active) = live[s.model.id.as_str()];
                let cost_pref = if max_cost > 0.0 { 1.0 - cost(s) / max_cost } else { 1.0 };
                let latency = st.ttft_ms.map_or(0.5, |t| if max_ttft > 0.0 { 1.0 - t / max_ttft } else { 1.0 });
                let reliability = st.success.map_or(s.model.reliability, |x| (s.model.reliability + x) / 2.0);
                let cap = s.model.max_concurrency.or(cfg.providers.get(&s.model.provider).map(|p| p.max_concurrency)).unwrap_or(1).max(1);
                let avail = (1.0 - active as f64 / cap as f64).max(0.0);
                let balanced = (w.quality * s.quality
                    + w.reliability * reliability
                    + w.latency * latency
                    + w.cost * cost_pref
                    + w.availability * avail)
                    / total;
                match strategy {
                    Strategy::Balanced | Strategy::SessionAffinity => balanced,
                    Strategy::Cheapest => cost_pref + balanced * 1e-3,
                    Strategy::LowestLatency => latency + balanced * 1e-3,
                    Strategy::HighestQuality => s.quality + balanced * 1e-3,
                    // Quality per unit of relative cost; free models divide by a floor.
                    Strategy::BestValue => s.quality / (0.1 + 0.9 * (1.0 - cost_pref)),
                    Strategy::HighestAvailability => (reliability + avail) / 2.0 + balanced * 1e-3,
                    // Efraimidis-Spirakis: ordering by u^(1/w) samples by weight.
                    Strategy::WeightedRandom => unit_hash(&[&i.seed.to_string(), &s.model.id]).powf(1.0 / s.model.weight.max(1) as f64),
                    Strategy::WeightedRoundRobin => {
                        let start = acc;
                        acc += s.model.weight as u64;
                        // The slot owner ranks first; the rest follow in rotation.
                        if (start..acc).contains(&rr_slot) {
                            1.0
                        } else {
                            1.0 - ((start + rr_total - rr_slot) % rr_total + 1) as f64 / (rr_total + 1) as f64
                        }
                    }
                    Strategy::LeastActive => 1.0 / (1.0 + active as f64) + balanced * 1e-3,
                    Strategy::LeastCompletionTime => {
                        let tps = st.tokens_per_second.unwrap_or(30.0).max(0.1);
                        1.0 / (1.0 + st.ttft_ms.unwrap_or(1000.0) / 1000.0 + i.class.features.estimated_output_tokens as f64 / tps)
                    }
                    Strategy::LocalFirst => s.model.local as u8 as f64 + balanced * 0.5,
                    Strategy::FreeFirst => s.model.is_free() as u8 as f64 + balanced * 0.5,
                    Strategy::PrivacyFirst => s.model.privacy as u8 as f64 + balanced * 0.5,
                    Strategy::Priority => s.model.priority as f64 + balanced * 1e-3,
                }
            })
            .collect();
        let mut out: Vec<_> = v.into_iter().zip(scores).collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.model.id.cmp(&b.0.model.id)));
        out
    }

    fn canary_for<'c>(&self, list: &'c [Canary], alias: &str, i: &RouteInput<'_>) -> Option<&'c Canary> {
        let g = self.canaries.lock().unwrap_or_else(|p| p.into_inner());
        list.iter().find(|c| {
            let id = match c.hash_by.as_str() {
                "tenant" => i.tenant,
                "user" => i.user,
                _ => i.session_id,
            };
            c.enabled
                && c.alias == alias
                && g.get(&c.name).is_none_or(|s| s.disabled_reason.is_none())
                && unit_hash(&[&c.name, id]) * 100.0 < c.percent
        })
    }

    /// Feeds a canary result; returns the reason if this disables it.
    pub fn record_canary(&self, c: &Canary, ok: bool, ttft_ms: Option<f64>, cost: Money) -> Option<String> {
        let mut g = self.canaries.lock().unwrap_or_else(|p| p.into_inner());
        let s = g.entry(c.name.clone()).or_default();
        s.samples += 1;
        s.errors += !ok as u64;
        s.ttft_sum_ms += ttft_ms.unwrap_or(0.0);
        s.cost = s.cost.saturating_add(cost);
        if s.disabled_reason.is_some() {
            return None;
        }
        let n = s.samples as f64;
        let why = if c.max_cost.is_some_and(|m| s.cost > m) {
            format!("spent {}", s.cost)
        } else if s.samples < c.min_samples {
            return None;
        } else if s.errors as f64 / n > c.max_error_rate {
            format!("error rate {:.2}", s.errors as f64 / n)
        } else if c.max_mean_ttft_ms.is_some_and(|m| s.ttft_sum_ms / n > m as f64) {
            format!("mean TTFT {:.0} ms", s.ttft_sum_ms / n)
        } else {
            return None;
        };
        s.disabled_reason = Some(why.clone());
        Some(why)
    }

    pub fn canary_stats(&self) -> HashMap<String, CanaryStats> {
        self.canaries.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
    pub fn reset_canary(&self, name: &str) -> bool {
        self.canaries.lock().unwrap_or_else(|p| p.into_inner()).remove(name).is_some()
    }
}

pub fn quality_for(m: &Model, c: Category) -> f64 {
    if c.is_coding() {
        m.coding.unwrap_or(m.quality)
    } else if c.is_reasoning() {
        m.reasoning_score.unwrap_or(m.quality)
    } else {
        m.quality
    }
}

fn promote(v: &mut Vec<(Scored, f64)>, id: &str) -> bool {
    match v.iter().position(|(s, _)| s.model.id == id) {
        Some(i) => {
            let x = v.remove(i);
            v.insert(0, x);
            true
        }
        None => false,
    }
}
