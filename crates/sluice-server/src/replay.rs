//! Sealed fixtures, side-effect-free routing simulation, and replay.

use crate::auth::Identity;
use crate::pipeline::{repair_format, validate_output};
use crate::state::{App, Snapshot};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use serde_json::{Value, json};
use sluice_config::Config;
use sluice_core::{ChatRequest, ChatResponse, GatewayError, tokens};
use sluice_router::{
    CallerPolicy, Classification, Decision, Model, NeedCaps, Registry, RouteInput, Router, classify, session::conversation_id,
};

/// Encrypts `plain`, bound to `context` so blobs cannot be swapped.
pub fn seal(key: &[u8; 32], context: &str, plain: &[u8]) -> Option<Vec<u8>> {
    let mut nonce = [0u8; 24];
    getrandom::fill(&mut nonce).ok()?;
    let c = XChaCha20Poly1305::new(&Key::from(*key));
    let ct = c.encrypt(&XNonce::from(nonce), Payload { msg: plain, aad: context.as_bytes() }).ok()?;
    Some([nonce.as_slice(), &ct].concat())
}
pub fn unseal(key: &[u8; 32], context: &str, blob: &[u8]) -> Option<Vec<u8>> {
    let (nonce, ct) = blob.split_first_chunk::<24>()?;
    XChaCha20Poly1305::new(&Key::from(*key)).decrypt(&XNonce::from(*nonce), Payload { msg: ct, aad: context.as_bytes() }).ok()
}

pub struct Sim<'a> {
    pub cfg: &'a Config,
    pub registry: &'a Registry,
    pub router: &'a Router,
    pub version: &'a str,
    pub policy: &'a CallerPolicy,
    pub tenant: &'a str,
    pub user: &'a str,
    pub session_id: Option<&'a str>,
    pub now: i64,
    pub seed: u64,
    pub object: &'a dyn Fn(&Model) -> Option<String>,
}

/// Classifies and routes without contacting anything or recording anything.
pub fn simulate(s: &Sim<'_>, req: &ChatRequest) -> Result<(Classification, Decision), GatewayError> {
    let input = tokens::estimate_request(req);
    let class = classify(req, input);
    let conversation = conversation_id(req);
    let b = &s.cfg.budget;
    let d = s.router.route(
        s.cfg,
        s.registry,
        s.version,
        &RouteInput {
            request: req,
            class: &class,
            need: NeedCaps::of(req),
            policy: s.policy,
            session: None,
            input_estimate: input,
            input_bound: if b.strict { tokens::upper_bound_request(req, b.image_token_bound) } else { input * 5 / 4 },
            max_output: req.max_output_tokens,
            default_max_output: b.default_max_output_tokens,
            request_budget: b.request_limit.filter(|_| b.enabled),
            allow_unknown_pricing: b.allow_unknown_pricing,
            tenant: s.tenant,
            user: s.user,
            session_id: s.session_id.unwrap_or(&conversation),
            now: s.now,
            seed: s.seed,
            object: s.object,
        },
    )?;
    Ok((class, d))
}

/// Simulates against live health, breakers, and credentials.
pub fn simulate_live(app: &App, snap: &Snapshot, id: &Identity, req: &ChatRequest) -> Result<(Classification, Decision), GatewayError> {
    let now = app.clock.now_ms();
    let object = |m: &Model| crate::pipeline::objection(app, snap, m, req, now);
    // Shares the live router for its health data. The only state this can move
    // is the round-robin position.
    let s = Sim {
        cfg: &snap.cfg,
        registry: &snap.registry,
        router: &app.router,
        version: &snap.checksum[..12],
        policy: &id.policy(&snap.cfg),
        tenant: &id.tenant,
        user: id.user_or_key(),
        session_id: None,
        now,
        seed: 0,
        object: &object,
    };
    simulate(&s, req)
}

/// Re-runs a recorded request. No provider or tool is ever contacted: the
/// recorded response stands in for the upstream.
pub async fn replay(app: &App, request_id: &str, tenant: Option<&str>, against_current: bool) -> Result<Value, GatewayError> {
    let missing = || GatewayError::not_found(format!("replay fixture for {request_id}"));
    let (owner, sealed) = app.store.fixture(request_id.to_string()).await?.ok_or_else(missing)?;
    if tenant.is_some_and(|t| t != owner) {
        return Err(missing());
    }
    let f = unseal(&app.payload_key, request_id, &sealed)
        .ok_or_else(|| GatewayError::internal("fixture cannot be decrypted with the current payload key"))?;
    let f: Value = serde_json::from_slice(&f).map_err(|_| GatewayError::internal("fixture is damaged"))?;
    let bad = |_| GatewayError::internal("fixture was recorded by an incompatible version");
    let req: ChatRequest = serde_json::from_value(f["request"].clone()).map_err(bad)?;
    let snap = app.snap.load_full();
    let cfg: Config = if against_current { (*snap.cfg).clone() } else { serde_json::from_value(f["config"].clone()).map_err(bad)? };
    let registry = if against_current {
        snap.registry.clone()
    } else {
        Registry::from_models(serde_json::from_value(f["models"].clone()).map_err(bad)?)
    };
    let mut policy = CallerPolicy::from_tenant(cfg.tenants.get(&owner));
    let o = &f["identity"]["options"];
    policy.key_models = serde_json::from_value(o["allow_models"].clone()).unwrap_or_default();
    policy.free_only |= o["free_only"] == true;
    // Recorded exclusions such as cooldowns are not reproduced; those are state,
    // not policy, and are reported in the original decision.
    let s = Sim {
        cfg: &cfg,
        registry: &registry,
        router: &Router::default(),
        version: "replay",
        policy: &policy,
        tenant: &owner,
        user: f["identity"]["user"].as_str().or(f["identity"]["key_id"].as_str()).unwrap_or_default(),
        session_id: f["session_id"].as_str().or(f["conversation"].as_str()),
        now: f["now"].as_i64().unwrap_or(0),
        seed: f["seed"].as_u64().unwrap_or(0),
        object: &|_| None,
    };
    let (class, d) = simulate(&s, &req)?;
    let validation = serde_json::from_value::<ChatResponse>(f["response"].clone()).ok().map(|r| {
        let v = validate_output(&req.response_format, &r.text);
        json!({"valid": v.is_ok(), "error": v.err(), "deterministic_repair_applies": repair_format(&r.text).is_some()})
    });
    let original = &f["decision"];
    let same = original["selected"]["model"] == json!(d.selected.as_ref().map(|s| &s.model));
    Ok(json!({
        "request_id": request_id, "tenant": owner, "against": if against_current { "current" } else { "recorded" },
        "side_effects": false, "same_model": same, "same_classification": f["class"] == json!(class),
        "original": {"decision": original, "classification": f["class"]}, "replayed": {"decision": d, "classification": class},
        "recorded_response_validation": validation,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealing_binds_context() {
        let k = [7; 32];
        let b = seal(&k, "a", b"secret").unwrap();
        assert!(!b.windows(6).any(|w| w == b"secret"));
        assert_eq!(unseal(&k, "a", &b).unwrap(), b"secret");
        assert!(unseal(&k, "b", &b).is_none() && unseal(&[8; 32], "a", &b).is_none() && unseal(&k, "a", b"short").is_none());
    }
}
