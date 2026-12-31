use serde::{Deserialize, Serialize};
use sluice_config::{Capability, Config, ModelRule, Privacy, ProviderKind, glob_match};
use sluice_core::Pricing;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// Context window assumed when neither the operator nor the provider says.
pub const UNKNOWN_CONTEXT: u64 = 8_192;

/// Facts reported by a provider's model list. Untrusted: only limits are used
/// directly, and capabilities never come from here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Discovered {
    pub provider: String,
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub pricing: Option<Pricing>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Model {
    /// `provider/upstream-id`.
    pub id: String,
    pub provider: String,
    pub upstream_id: String,
    pub display_name: String,
    pub aliases: Vec<String>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub pricing: Option<Pricing>,
    pub capabilities: BTreeSet<Capability>,
    pub quality: f64,
    pub coding: Option<f64>,
    pub reasoning_score: Option<f64>,
    pub reliability: f64,
    pub privacy: Privacy,
    pub residency: Option<String>,
    pub local: bool,
    pub max_concurrency: Option<usize>,
    pub priority: i32,
    pub weight: u32,
    pub tags: Vec<String>,
    pub enabled: bool,
    pub discovered: bool,
}

impl Model {
    pub fn is_free(&self) -> bool {
        self.pricing.is_some_and(|p| p.is_free())
    }
    pub fn context(&self) -> u64 {
        self.context_window.unwrap_or(UNKNOWN_CONTEXT)
    }

    fn patch(&mut self, r: &ModelRule) {
        macro_rules! set {
            ($($f:ident),*) => { $(if let Some(v) = &r.$f { self.$f = v.clone(); })* };
        }
        macro_rules! set_opt {
            ($($f:ident),*) => { $(if r.$f.is_some() { self.$f = r.$f.clone(); })* };
        }
        set!(enabled, display_name, quality, reliability, privacy, priority, weight);
        set_opt!(context_window, max_output_tokens, pricing, coding, reasoning_score, residency, max_concurrency);
        if r.free == Some(true) {
            self.pricing = Some(Pricing::FREE);
        }
        if let Some(c) = &r.capabilities {
            self.capabilities = c.iter().copied().collect();
        }
        self.aliases.extend(r.aliases.iter().cloned());
        self.tags.extend(r.tags.iter().cloned());
    }
}

#[derive(Debug, Clone, Default)]
pub struct Registry {
    models: BTreeMap<String, Arc<Model>>,
    names: HashMap<String, String>,
}

impl Registry {
    /// Order of authority: provider defaults, discovery, overrides, then
    /// explicit `[[models]]` entries.
    pub fn build(cfg: &Config, discovered: &[Discovered]) -> Self {
        let mut models: BTreeMap<String, Model> = BTreeMap::new();
        let base = |provider: &str, upstream: &str| -> Option<Model> {
            let p = cfg.providers.get(provider)?;
            let local = p.local || matches!(p.r#type, ProviderKind::Ollama | ProviderKind::LlamaCpp);
            Some(Model {
                id: format!("{provider}/{upstream}"),
                provider: provider.into(),
                upstream_id: upstream.into(),
                display_name: upstream.into(),
                aliases: vec![],
                context_window: None,
                max_output_tokens: None,
                // Inference on the operator's own hardware has no per-token bill.
                pricing: local.then_some(Pricing::FREE),
                capabilities: [Capability::Streaming].into(),
                quality: 0.5,
                coding: None,
                reasoning_score: None,
                reliability: 0.9,
                privacy: if local { Privacy::Local } else { p.privacy },
                residency: p.residency.clone(),
                local,
                max_concurrency: None,
                priority: 0,
                weight: 1,
                tags: vec![],
                enabled: true,
                discovered: false,
            })
        };
        for d in discovered {
            let Some(p) = cfg.providers.get(&d.provider) else { continue };
            if !p.discover_models || !p.discover_include.iter().any(|g| glob_match(g, &d.id)) {
                continue;
            }
            let Some(mut m) = base(&d.provider, &d.id) else { continue };
            m.discovered = true;
            m.context_window = d.context_window.filter(|c| *c > 0);
            m.max_output_tokens = d.max_output_tokens.filter(|c| *c > 0);
            if let Some(n) = &d.display_name {
                m.display_name = n.clone();
            }
            if p.trust_discovered_pricing && d.pricing.is_some() {
                m.pricing = d.pricing;
            }
            models.insert(m.id.clone(), m);
        }
        for r in &cfg.models {
            if let Some((p, up)) = r.id.split_once('/')
                && !models.contains_key(&r.id)
                && let Some(m) = base(p, up)
            {
                models.insert(r.id.clone(), m);
            }
        }
        for m in models.values_mut() {
            for r in &cfg.model_overrides {
                if glob_match(&r.id, &m.id) {
                    m.patch(r);
                }
            }
        }
        for r in &cfg.models {
            if let Some(m) = models.get_mut(&r.id) {
                m.patch(r);
            }
        }
        let mut names = HashMap::new();
        for m in models.values() {
            for a in &m.aliases {
                names.entry(a.clone()).or_insert_with(|| m.id.clone());
            }
        }
        // Bare upstream IDs resolve when they are unambiguous.
        let mut bare: HashMap<&str, Vec<&str>> = HashMap::new();
        for m in models.values() {
            bare.entry(&m.upstream_id).or_default().push(&m.id);
        }
        for (k, v) in bare {
            if let [only] = v[..]
                && !models.contains_key(k)
            {
                names.entry(k.to_string()).or_insert_with(|| only.to_string());
            }
        }
        Self { models: models.into_iter().map(|(k, m)| (k, Arc::new(m))).collect(), names }
    }

    /// Rebuilds a registry from recorded models, for replay.
    pub fn from_models(models: Vec<Model>) -> Self {
        let names = models.iter().flat_map(|m| m.aliases.iter().map(|a| (a.clone(), m.id.clone()))).collect();
        Self { models: models.into_iter().map(|m| (m.id.clone(), Arc::new(m))).collect(), names }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Model>> {
        self.models.values()
    }
    pub fn len(&self) -> usize {
        self.models.len()
    }
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }
    pub fn resolve(&self, name: &str) -> Option<&Arc<Model>> {
        self.models.get(name).or_else(|| self.models.get(self.names.get(name)?))
    }
    /// Price list as an auditable JSON document.
    pub fn prices(&self) -> serde_json::Value {
        self.models
            .values()
            .filter_map(|m| Some((m.id.clone(), serde_json::to_value(m.pricing?).ok()?)))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }
}
