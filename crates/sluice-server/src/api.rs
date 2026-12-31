//! Client-facing inference API.

use crate::accounting;
use crate::auth::{Identity, Perm, authenticate};
use crate::pipeline::{self, Admission, CacheHints, Ctx, EventStream, Head, Reply};
use crate::state::App;
use crate::telemetry::Trace;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use serde_json::{Value, json};
use sluice_core::*;
use sluice_provider::wire::{Encoder, anthropic, openai, responses};
use sluice_router::{NeedCaps, RouteInput, classify};
use sluice_store::{Dims, Outcome, Reserve};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Peer address, set per connection by the listener.
#[derive(Clone, Copy)]
pub struct Peer(pub SocketAddr);

#[derive(Clone, Copy, PartialEq)]
pub enum Wire {
    Chat,
    Messages,
    Responses,
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(|s, p, r| infer(s, p, r, Wire::Chat)))
        .route("/v1/messages", post(|s, p, r| infer(s, p, r, Wire::Messages)))
        .route("/v1/responses", post(|s, p, r| infer(s, p, r, Wire::Responses)))
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/models", get(models))
        .route("/v1/models/{*id}", get(model))
        .route("/v1/agent/runs", post(crate::agent::start))
        .route("/v1/agent/runs/{id}", get(crate::agent::show))
        .route("/v1/agent/runs/{id}/resume", post(crate::agent::resume))
        .route("/mcp", post(crate::mcp::handle))
        .merge(health_routes())
        .route("/openapi.json", get(|| async { axum::Json(crate::admin::openapi()) }))
        .fallback(|| async { error_response(&GatewayError::not_found("route"), &new_id("req"), Wire::Chat) })
        .with_state(app)
}

pub fn health_routes() -> Router<Arc<App>> {
    Router::new()
        .route("/health", get(ready))
        .route("/health/live", get(|| async { axum::Json(json!({"status": "ok"})) }))
        .route("/health/ready", get(ready))
        .route("/version", get(|| async { axum::Json(json!({"name": "sluice", "version": env!("CARGO_PKG_VERSION")})) }))
}

/// Ready means: accepting work, able to account for it, and able to serve it.
async fn ready(State(app): State<Arc<App>>) -> Response {
    let db = tokio::time::timeout(Duration::from_secs(2), app.store.read(|c| Ok(c.query_row("SELECT 1", [], |_| Ok(()))?)))
        .await
        .is_ok_and(|r| r.is_ok());
    let redis = match &app.redis {
        Some(r) => r.healthy().await.is_ok(),
        None => true,
    };
    let stopping = app.shutting_down.is_cancelled();
    let models = app.snap.load().registry.iter().filter(|m| m.enabled).count();
    let ok = db && redis && !stopping;
    let body = json!({"status": if ok { "ok" } else { "unavailable" }, "database": db, "coordination": redis, "shutting_down": stopping, "models_configured": models > 0});
    (if ok { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE }, axum::Json(body)).into_response()
}

pub fn error_response(e: &GatewayError, request_id: &str, wire: Wire) -> Response {
    let mut body = e.body(request_id);
    if wire == Wire::Messages {
        body["type"] = json!("error");
        body["error"]["type"] = json!(anthropic::error_type(e));
        body["request_id"] = json!(request_id);
    }
    let mut r = (StatusCode::from_u16(e.kind.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), axum::Json(body)).into_response();
    let h = r.headers_mut();
    if let Ok(v) = request_id.parse() {
        h.insert("x-sluice-request-id", v);
    }
    if let Some(s) = e.retry_after_s {
        h.insert(header::RETRY_AFTER, s.into());
    }
    if e.kind == ErrorKind::Unauthenticated {
        h.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    r
}

/// Blocks browser pages from driving an unauthenticated local gateway.
pub fn check_origin(h: &HeaderMap) -> Result<(), GatewayError> {
    let Some(o) = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else { return Ok(()) };
    let host = o.split_once("://").map_or(o, |x| x.1);
    let host = host.rsplit_once(':').map_or(host, |x| if x.1.bytes().all(|b| b.is_ascii_digit()) { x.0 } else { host });
    let local = host == "localhost" || host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok_and(|i| i.is_loopback());
    if local { Ok(()) } else { Err(GatewayError::new(ErrorKind::PermissionDenied, "cross-origin requests need an API key")) }
}

pub async fn identify(app: &App, h: &HeaderMap, peer: Peer, p: Perm) -> Result<Identity, GatewayError> {
    let snap = app.snap.load_full();
    let id = authenticate(app, &snap.cfg, h, peer.0.ip(), false).await?;
    if id.key_id == "anonymous" {
        check_origin(h)?;
    }
    id.require(p)?;
    Ok(id)
}

pub async fn read_body(app: &App, body: Body) -> Result<Bytes, GatewayError> {
    let s = app.snap.load().cfg.server.clone();
    let read = tokio::time::timeout(Duration::from_millis(s.request_timeout_ms.min(60_000)), to_bytes(body, s.max_body_bytes));
    match read.await {
        Ok(Ok(b)) => Ok(b),
        Ok(Err(_)) => Err(GatewayError::new(
            ErrorKind::PayloadTooLarge,
            format!("the request body is incomplete or exceeds {} bytes", s.max_body_bytes),
        )),
        Err(_) => Err(GatewayError::invalid("timed out reading the request body")),
    }
}
pub fn parse_json(b: &[u8]) -> Result<Value, GatewayError> {
    serde_json::from_slice(b)
        .map_err(|e| GatewayError::invalid(format!("the body is not valid JSON (line {}, column {})", e.line(), e.column())))
}

async fn rate_limits(app: &App, cfg: &sluice_config::Config, id: &Identity) -> Result<(), GatewayError> {
    let s = &cfg.security;
    let tenant = cfg.tenants.get(&id.tenant).and_then(|t| t.requests_per_minute).unwrap_or(s.requests_per_minute_per_tenant);
    let mut checks = vec![
        ("key", format!("k:{}", id.key_id), id.options.requests_per_minute.unwrap_or(s.requests_per_minute_per_key)),
        ("tenant", format!("t:{}", id.tenant), tenant),
    ];
    if let Some(u) = &id.user {
        checks.push(("user", format!("u:{}/{u}", id.tenant), s.requests_per_minute_per_user));
    }
    let now = app.clock.now_ms();
    for (what, key, max) in checks.into_iter().filter(|c| c.2 > 0) {
        let r = match &app.redis {
            None => app.rate.check(&key, max, now),
            Some(redis) => {
                redis.rate(&key, max).await.map_err(|_| GatewayError::new(ErrorKind::StorageUnavailable, "rate limiting is unavailable"))?
            }
        };
        if let Err(ms) = r {
            return Err(GatewayError::new(ErrorKind::RateLimited, format!("{what} request rate limit of {max} per minute reached"))
                .retry_after(Some(ms.div_ceil(1000))));
        }
    }
    Ok(())
}

struct Waiting<'a>(&'a App);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Applies rate, key-concurrency, and global admission limits.
pub async fn admit(app: &App, id: &Identity) -> Result<Admission, GatewayError> {
    if app.shutting_down.is_cancelled() {
        return Err(GatewayError::new(ErrorKind::ShuttingDown, "the gateway is shutting down").retry_after(Some(5)));
    }
    let snap = app.snap.load_full();
    let cfg = &snap.cfg;
    rate_limits(app, cfg, id).await?;
    let max = id.options.max_concurrency.unwrap_or(cfg.security.max_concurrency_per_key);
    let key = app.key_concurrency.acquire(&id.key_id, max).ok_or_else(|| {
        GatewayError::new(ErrorKind::RateLimited, format!("this key already has {max} requests in progress")).retry_after(Some(1))
    })?;
    let t = Instant::now();
    let global = match app.admission.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            let busy = |m: &str| GatewayError::new(ErrorKind::Overloaded, m).retry_after(Some(1));
            if app.waiting.fetch_add(1, Ordering::Relaxed) >= cfg.server.max_queue_size {
                app.waiting.fetch_sub(1, Ordering::Relaxed);
                return Err(busy("the request queue is full"));
            }
            let _w = Waiting(app);
            let wait = Duration::from_millis(cfg.server.queue_timeout_ms);
            tokio::time::timeout(wait, app.admission.clone().acquire_owned())
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| busy("timed out waiting for capacity"))?
        }
    };
    app.metrics.queue.observe(t.elapsed().as_secs_f64());
    pipeline::earn_retry(app, cfg.retry.budget_ratio);
    Ok(Admission { _global: global, _key: key })
}

/// First configured session header with a sane value.
pub fn session_of(app: &App, h: &HeaderMap) -> Option<String> {
    let cfg = &app.snap.load().cfg;
    let v = cfg.agent.session_headers.iter().find_map(|n| h.get(n.as_str())?.to_str().ok())?;
    let v = v.trim();
    (!v.is_empty() && v.len() <= 128).then(|| v.to_string())
}

fn hints(h: &HeaderMap) -> CacheHints {
    let v = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or_default().to_ascii_lowercase();
    let (cc, s) = (v("cache-control"), v("x-sluice-cache"));
    CacheHints { bypass: cc.contains("no-store") || cc.contains("no-cache") || s == "bypass", opt_in: s == "allow" }
}

pub fn context(app: &Arc<App>, id: Identity, h: &HeaderMap, request_id: String, purpose: &'static str) -> Ctx {
    Ctx {
        app: app.clone(),
        snap: app.snap.load_full(),
        id,
        request_id,
        trace: Arc::new(Trace::new(h.get("traceparent").and_then(|v| v.to_str().ok()), app.clock.now_ms())),
        session: session_of(app, h),
        cache: hints(h),
        purpose,
        admission: None,
    }
}

async fn infer(State(app): State<Arc<App>>, Extension(peer): Extension<Peer>, req: Request, wire: Wire) -> Response {
    let request_id = new_id("req");
    match infer_inner(&app, peer, req, wire, &request_id).await {
        Ok(r) => r,
        Err(e) => error_response(&e, &request_id, wire),
    }
}

async fn infer_inner(app: &Arc<App>, peer: Peer, req: Request, wire: Wire, request_id: &str) -> Result<Response, GatewayError> {
    let (parts, body) = req.into_parts();
    let h = parts.headers;
    // Authentication precedes reading the body.
    let id = identify(app, &h, peer, Perm::Infer).await?;
    let mut c = context(app, id, &h, request_id.to_string(), "completion");
    let started = c.trace.started();
    let raw = parse_json(&read_body(app, body).await?)?;
    let include_usage = raw["stream_options"]["include_usage"] == true;
    let r = match wire {
        Wire::Chat => openai::parse_request(raw),
        Wire::Messages => anthropic::parse_request(raw),
        Wire::Responses => responses::parse_request(raw),
    }?;
    c.trace.add("ingress", started, Value::Null);
    let t = Instant::now();
    c.admission = Some(admit(app, &c.id).await?);
    c.trace.add("admission", t, Value::Null);
    let diagnostics = c.snap.cfg.server.diagnostic_headers;
    let keepalive = Duration::from_secs(c.snap.cfg.server.keepalive_seconds.max(1));
    let created = app.clock.now_ms() / 1000;
    let input = if wire == Wire::Messages { tokens::estimate_request(&r) } else { 0 };
    let rid = request_id.to_string();
    let (mut resp, head) = match pipeline::execute(c, r).await? {
        Reply::Full(r, head) => {
            let body = match wire {
                Wire::Chat => openai::build_response(&r, &rid, &head.model, created),
                Wire::Messages => anthropic::build_response(&r, &rid, &head.model),
                Wire::Responses => responses::build_response(&r, &rid, &head.model, created),
            };
            (axum::Json(body).into_response(), head)
        }
        Reply::Stream(s, head) => {
            let m = head.model.clone();
            let enc: Box<dyn Encoder> = match wire {
                Wire::Chat => Box::new(openai::ChatEncoder::new(rid, m, created, include_usage)),
                Wire::Messages => Box::new(anthropic::MessagesEncoder::new(rid, m, input)),
                Wire::Responses => Box::new(responses::ResponsesEncoder::new(rid, m, created)),
            };
            (sse(s, enc, keepalive), head)
        }
    };
    let h = resp.headers_mut();
    let mut put = |k: &'static str, v: &str| {
        if let Ok(v) = HeaderValue::from_str(v) {
            h.insert(k, v);
        }
    };
    put("x-sluice-request-id", request_id);
    if diagnostics {
        diagnostic_headers(&mut put, &head);
    }
    Ok(resp)
}

fn diagnostic_headers(put: &mut impl FnMut(&'static str, &str), h: &Head) {
    put("x-sluice-model", &h.model);
    put("x-sluice-provider", &h.provider);
    put("x-sluice-cache", h.cache);
    put("x-sluice-routing-time", &format!("{:.3}ms", h.routing_us as f64 / 1000.0));
    put("x-sluice-config-version", &h.config_version.to_string());
}

fn sse(s: EventStream, enc: Box<dyn Encoder>, keepalive: Duration) -> Response {
    // Dropping this state (client gone) cancels the upstream.
    let body = futures_util::stream::unfold(Some((s, enc, false)), move |st| async move {
        let (mut s, mut enc, mut failed) = st?;
        let mut out = String::new();
        let mut done = false;
        match tokio::time::timeout(keepalive, s.rx.recv()).await {
            Err(_) => out.push_str(": keep-alive\n\n"),
            Ok(None) => done = true,
            Ok(Some(e)) => {
                let mut next = Some(e);
                // Coalesce whatever is ready into one write.
                while let Some(e) = next {
                    failed |= matches!(e, StreamEvent::Error(_));
                    enc.event(&e, &mut out);
                    next = if out.len() < 16_384 { s.rx.try_recv().ok() } else { None };
                }
            }
        }
        if done && !failed {
            enc.end(&mut out);
        }
        let next = if done { None } else { Some((s, enc, failed)) };
        Some((Ok::<_, std::convert::Infallible>(Bytes::from(out)), next))
    });
    let mut r = Response::new(Body::from_stream(body));
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    r
}

fn model_json(m: &sluice_router::Model) -> Value {
    json!({"id": m.id, "object": "model", "created": 0, "owned_by": m.provider, "name": m.display_name, "context_length": m.context_window,
        "max_output_tokens": m.max_output_tokens, "capabilities": m.capabilities, "free": m.is_free()})
}
fn alias_json(a: &str) -> Value {
    json!({"id": a, "object": "model", "created": 0, "owned_by": "sluice"})
}

async fn models(State(app): State<Arc<App>>, Extension(peer): Extension<Peer>, h: HeaderMap) -> Response {
    match identify(&app, &h, peer, Perm::Infer).await {
        Ok(id) => {
            let snap = app.snap.load_full();
            let p = id.policy(&snap.cfg);
            let mut data: Vec<Value> = sluice_router::select::alias_names(&snap.cfg).iter().map(|a| alias_json(a)).collect();
            data.extend(
                snap.registry.iter().filter(|m| m.enabled && p.permits(&m.id) && (!p.free_only || m.is_free())).map(|m| model_json(m)),
            );
            axum::Json(json!({"object": "list", "data": data})).into_response()
        }
        Err(e) => error_response(&e, &new_id("req"), Wire::Chat),
    }
}

async fn model(State(app): State<Arc<App>>, Extension(peer): Extension<Peer>, Path(name): Path<String>, h: HeaderMap) -> Response {
    let r = async {
        let id = identify(&app, &h, peer, Perm::Infer).await?;
        let snap = app.snap.load_full();
        if sluice_router::select::alias_names(&snap.cfg).contains(&name) {
            return Ok(alias_json(&name));
        }
        let p = id.policy(&snap.cfg);
        snap.registry
            .resolve(&name)
            .filter(|m| m.enabled && p.permits(&m.id))
            .map(|m| model_json(m))
            .ok_or_else(|| GatewayError::not_found("model"))
    };
    match r.await {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => error_response(&e, &new_id("req"), Wire::Chat),
    }
}

async fn embeddings(State(app): State<Arc<App>>, Extension(peer): Extension<Peer>, req: Request) -> Response {
    let request_id = new_id("req");
    let (parts, body) = req.into_parts();
    // Spawned so that a disconnect cannot skip settlement.
    let (a, rid) = (app.clone(), request_id.clone());
    let r = tokio::spawn(async move {
        let id = identify(&a, &parts.headers, peer, Perm::Infer).await?;
        let raw = parse_json(&read_body(&a, body).await?)?;
        let _admission = admit(&a, &id).await?;
        embed(&a, id, session_of(&a, &parts.headers), raw, &rid).await
    });
    match r.await.unwrap_or_else(|_| Err(GatewayError::internal("request processing failed"))) {
        Ok(v) => ([("x-sluice-request-id", request_id)], axum::Json(v)).into_response(),
        Err(e) => error_response(&e, &request_id, Wire::Chat),
    }
}

/// Embeddings are pinned to one model: vectors from different models are not
/// comparable, so there is no failover and no alias routing.
async fn embed(app: &Arc<App>, id: Identity, session: Option<String>, raw: Value, request_id: &str) -> Result<Value, GatewayError> {
    let started = Instant::now();
    let snap = app.snap.load_full();
    let cfg = &snap.cfg;
    let name = raw["model"].as_str().ok_or_else(|| GatewayError::invalid("model is required"))?;
    let inputs: Vec<String> = match &raw["input"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) if !a.is_empty() && a.len() <= 2048 => a
            .iter()
            .map(|v| v.as_str().map(String::from))
            .collect::<Option<_>>()
            .ok_or_else(|| GatewayError::new(ErrorKind::UnsupportedFeature, "input must be text; token arrays are not supported"))?,
        _ => return Err(GatewayError::invalid("input must be a string or an array of 1 to 2048 strings")),
    };
    if raw.get("encoding_format").is_some_and(|f| f != "float") {
        return Err(GatewayError::new(ErrorKind::UnsupportedFeature, "only encoding_format \"float\" is supported"));
    }
    let m = snap
        .registry
        .resolve(name)
        .cloned()
        .ok_or_else(|| GatewayError::invalid("embeddings need a specific configured model, not an alias"))?;
    let req = ChatRequest { model: m.id.clone(), messages: vec![Message::text(Role::User, inputs.join("\n"))], ..Default::default() };
    let now = app.clock.now_ms();
    let input = tokens::estimate_request(&req);
    let bound = pipeline::input_bound(&snap, &req) + inputs.len() as u64 * 8;
    let class = classify(&req, input);
    let policy = id.policy(cfg);
    let object = |m: &sluice_router::Model| pipeline::objection(app, &snap, m, &ChatRequest::default(), now);
    let d = app.router.route(
        cfg,
        &snap.registry,
        &snap.checksum[..12],
        &RouteInput {
            request: &req,
            class: &class,
            need: NeedCaps(vec![sluice_config::Capability::Embeddings]),
            policy: &policy,
            session: None,
            input_estimate: input,
            input_bound: bound,
            max_output: Some(0),
            default_max_output: 0,
            request_budget: cfg.budget.request_limit.filter(|_| cfg.budget.enabled),
            allow_unknown_pricing: cfg.budget.allow_unknown_pricing,
            tenant: &id.tenant,
            user: id.user_or_key(),
            session_id: request_id,
            now,
            seed: 0,
            object: &object,
        },
    )?;
    if d.selected.as_ref().is_none_or(|s| s.model != m.id) {
        let why = d.excluded.iter().find(|e| e.model == m.id).map_or("not permitted", |e| e.reason.as_str());
        return Err(GatewayError::new(ErrorKind::NoEligibleModel, format!("model {name:?} cannot serve this request: {why}")));
    }
    let provider = snap.providers.get(&m.provider).ok_or_else(|| GatewayError::internal("provider missing"))?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(cfg.server.request_timeout_ms.min(provider.cfg.timeout_ms));
    let _permit = tokio::time::timeout_at(deadline, provider.permits.clone().acquire_owned())
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| GatewayError::new(ErrorKind::Overloaded, "provider is at its concurrency limit"))?;
    let hold = accounting::reserve(
        app,
        &snap,
        Reserve {
            id: new_id("res"),
            attempt: 1,
            purpose: "embedding",
            dims: Dims {
                request: request_id.into(),
                tenant: id.tenant.clone(),
                team: id.options.team.clone(),
                project: id.options.project.clone(),
                user: id.user.clone(),
                api_key: Some(id.key_id.clone()),
                session: session.clone(),
                conversation: None,
                provider: m.provider.clone(),
                model: m.id.clone(),
            },
            pricing: m.pricing.unwrap_or(Pricing::FREE),
            max_input: bound,
            max_output: 0,
            tool_result_tokens: 0,
            free_only: policy.free_only || cfg.budget.free_only,
        },
    )
    .await?;
    let r = provider.embed(0, &m.upstream_id, &inputs, raw["dimensions"].as_u64(), deadline).await;
    let r = r.and_then(|e| {
        if e.vectors.len() == inputs.len() {
            Ok(e)
        } else {
            Err(ProviderFailure::new(FailureClass::Malformed, "wrong number of embeddings", true))
        }
    });
    let (outcome, usage) = match &r {
        Ok(e) => match e.usage {
            Some(u) => (Outcome::Actual(u), u),
            None => {
                let u = Usage { input, ..Default::default() };
                (accounting::unknown_usage(m.is_free(), u), u)
            }
        },
        Err(f) if f.maybe_billed => (Outcome::Uncertain(f.class.as_str().into()), Usage::default()),
        Err(_) => (Outcome::Release, Usage::default()),
    };
    let cost = accounting::resolve(app, hold, outcome).await;
    let h = &app.router.health;
    let key = format!("provider:{}", m.provider);
    match &r {
        Ok(_) => h.success(&key),
        Err(f) if f.class.trips_breaker() => {
            h.failure(&key, f.class, &cfg.circuit_breaker, now);
        }
        Err(_) => {}
    }
    let status = if r.is_ok() { "ok" } else { "error" };
    app.metrics.requests.get_or_create(&crate::telemetry::l2("model", &m.id, "status", status)).inc();
    let row = sluice_store::RequestRow {
        id: request_id.into(),
        trace_id: new_id("t")[2..].into(),
        at: app.clock.now_ms(),
        tenant: id.tenant.clone(),
        user: id.user.clone(),
        api_key: Some(id.key_id.clone()),
        session,
        model: Some(m.id.clone()),
        provider: Some(m.provider.clone()),
        status: status.into(),
        error_code: r.as_ref().err().map(|f| f.class.as_str().into()),
        cost,
        input_tokens: usage.input as i64,
        output_tokens: 0,
        duration_ms: started.elapsed().as_millis() as i64,
        ttft_ms: None,
        detail: json!({"purpose": "embedding", "inputs": inputs.len(), "config_version": snap.version}),
    };
    let _ = app.store.record_request(row, None);
    let e = r.map_err(|f| f.to_gateway())?;
    let data: Vec<Value> =
        e.vectors.into_iter().enumerate().map(|(i, v)| json!({"object": "embedding", "index": i, "embedding": v})).collect();
    Ok(json!({"object": "list", "data": data, "model": m.id, "usage": {"prompt_tokens": usage.input, "total_tokens": usage.input}}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        let c = |o: &str| {
            let mut h = HeaderMap::new();
            h.insert("origin", o.parse().unwrap());
            check_origin(&h).is_ok()
        };
        assert!(c("http://localhost:8788") && c("http://127.0.0.1:8788") && c("http://[::1]:1"));
        assert!(!c("https://evil.example") && !c("null") && !c("http://localhost.evil.example") && !c("http://192.168.1.5"));
        assert!(check_origin(&HeaderMap::new()).is_ok());
    }
}
