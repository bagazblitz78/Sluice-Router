//! Management API and dashboard, served on the management listener only.

use crate::api::{Peer, Wire, check_origin, context, error_response, health_routes, parse_json, read_body};
use crate::auth::{Identity, Perm, authenticate};
use crate::state::App;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use axum::{Extension, Router};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sluice_core::*;
use sluice_store::{NewKey, Role as UserRole, TenantRow, UserRow};
use std::collections::HashMap;
use std::sync::Arc;

type Out = Result<Value, GatewayError>;

/// Everything a management operation needs.
struct Call {
    app: Arc<App>,
    id: Identity,
    path: HashMap<String, String>,
    q: HashMap<String, String>,
    body: Value,
}

impl Call {
    fn p(&self, k: &str) -> String {
        self.path.get(k).cloned().unwrap_or_default()
    }
    fn num(&self, k: &str, default: i64) -> Result<i64, GatewayError> {
        self.q.get(k).map_or(Ok(default), |v| v.parse().map_err(|_| GatewayError::invalid(format!("{k} must be an integer"))))
    }
    fn limit(&self) -> Result<u32, GatewayError> {
        Ok(self.num("limit", 100)?.clamp(1, 1000) as u32)
    }
    fn now(&self) -> i64 {
        self.app.clock.now_ms()
    }
    fn parse<T: DeserializeOwned>(&self) -> Result<T, GatewayError> {
        serde_json::from_value(self.body.clone()).map_err(|e| GatewayError::invalid(e.to_string()))
    }
    fn text(&self, k: &str) -> Result<String, GatewayError> {
        self.body[k].as_str().map(String::from).ok_or_else(|| GatewayError::invalid(format!("{k} is required")))
    }
    async fn audit(&self, action: &str, target: &str, detail: Value) -> Result<(), GatewayError> {
        self.app.audit(&self.id.actor(), &self.id.tenant, action, target, detail).await
    }
    /// Tenant a mutation applies to; tenant admins cannot leave their own.
    fn own(&self, tenant: &str) -> Result<(), GatewayError> {
        match self.id.tenant_filter() {
            Some(t) if t != tenant => Err(GatewayError::new(ErrorKind::PermissionDenied, "that tenant is outside your scope")),
            _ => Ok(()),
        }
    }
    fn may_grant(&self, r: UserRole) -> Result<(), GatewayError> {
        if matches!(r, UserRole::SuperAdmin | UserRole::Operator) { self.id.require(Perm::Platform) } else { Ok(()) }
    }
}

struct Route {
    method: &'static str,
    path: &'static str,
    perm: Perm,
    summary: &'static str,
}

macro_rules! routes {
    ($($method:ident $path:literal $perm:ident $summary:literal => |$c:ident| $body:expr;)*) => {
        const ROUTES: &[Route] = &[$(Route { method: stringify!($method), path: $path, perm: Perm::$perm, summary: $summary }),*];
        fn admin_routes() -> Router<Arc<App>> {
            let mut r = Router::new();
            $(r = r.route(concat!("/admin/v1", $path), axum::routing::$method(
                |State(app): State<Arc<App>>, Extension(peer): Extension<Peer>, Path(path): Path<HashMap<String, String>>, Query(q): Query<HashMap<String, String>>, req: Request| async move {
                    run(app, peer, path, q, req, Perm::$perm, stringify!($method) != "get", |$c: Call| async move { $body }).await
                },
            ) as MethodRouter<Arc<App>>);)*
            r
        }
    };
}

async fn admin_identity(app: &App, h: &HeaderMap, peer: Peer, mutating: bool) -> Result<Identity, GatewayError> {
    let snap = app.snap.load_full();
    let id = authenticate(app, &snap.cfg, h, peer.0.ip(), true).await?;
    if id.key_id == "anonymous" {
        // Without credentials, only local pages may call; this also defeats DNS
        // rebinding, where the Host header names the attacker's domain.
        check_origin(h)?;
        let mut as_origin = HeaderMap::new();
        if let Some(host) = h.get(header::HOST) {
            as_origin.insert(header::ORIGIN, host.clone());
        }
        check_origin(&as_origin)?;
        if mutating
            && h.get("x-sluice-admin").is_none()
            && h.get(header::CONTENT_TYPE).is_none_or(|c| !c.as_bytes().starts_with(b"application/json"))
        {
            return Err(GatewayError::new(ErrorKind::PermissionDenied, "send Content-Type: application/json"));
        }
    }
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
async fn run<F: Future<Output = Out>>(
    app: Arc<App>,
    peer: Peer,
    path: HashMap<String, String>,
    q: HashMap<String, String>,
    req: Request,
    perm: Perm,
    mutating: bool,
    f: impl FnOnce(Call) -> F,
) -> Response {
    let rid = new_id("adm");
    let (parts, body) = req.into_parts();
    let r = async {
        let id = admin_identity(&app, &parts.headers, peer, mutating).await?;
        id.require(perm)?;
        let b = if mutating { read_body(&app, body).await? } else { Default::default() };
        let body = if b.is_empty() { json!({}) } else { parse_json(&b)? };
        f(Call { app: app.clone(), id, path, q, body }).await
    };
    match r.await {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => error_response(&e, &rid, Wire::Chat),
    }
}

routes! {
    get "/overview" Read "Dashboard summary" => |c| overview(c).await;
    get "/system" Read "Process, storage, and coordination health" => |c| system(c).await;
    get "/whoami" Any "The calling identity" => |c| Ok(json!(c.id));

    get "/providers" Read "List providers" => |c| Ok(json!({"data": providers(&c.app)}));
    post "/providers" Operate "Add a provider to the configuration file" => |c| add_provider(c).await;
    get "/providers/{name}" Read "Inspect a provider" => |c| {
        providers(&c.app).into_iter().find(|p| p["name"] == c.p("name").as_str()).ok_or_else(|| GatewayError::not_found("provider"))
    };
    post "/providers/{name}/test" Operate "Check connectivity by listing models; no tokens are spent" => |c| {
        let n = c.p("name");
        let t = std::time::Instant::now();
        let models = c.app.discover(&n).await?;
        Ok(json!({"provider": n, "ok": true, "models": models, "latency_ms": t.elapsed().as_millis() as u64}))
    };
    post "/providers/{name}/discover" Operate "Refresh the provider's model list" => |c| {
        let n = c.p("name");
        let models = c.app.discover(&n).await?;
        c.audit("provider.discover", &n, json!({ "models": models })).await?;
        Ok(json!({"provider": n, "models": models}))
    };
    post "/providers/{name}/enable" Operate "Allow requests to a provider" => |c| toggle(c, "provider", false).await;
    post "/providers/{name}/disable" Operate "Stop sending requests to a provider" => |c| toggle(c, "provider", true).await;

    get "/models" Read "List models with live statistics" => |c| {
        let s = c.app.snap.load_full();
        Ok(json!({"data": s.registry.iter().map(|m| model(&c.app, m)).collect::<Vec<_>>()}))
    };
    get "/models/inspect" Read "Inspect one model (?id=)" => |c| {
        let s = c.app.snap.load_full();
        let id = c.q.get("id").cloned().unwrap_or_default();
        s.registry.resolve(&id).map(|m| model(&c.app, m)).ok_or_else(|| GatewayError::not_found("model"))
    };
    post "/models/enable" Operate "Allow requests to a model" => |c| toggle(c, "model", false).await;
    post "/models/disable" Operate "Stop sending requests to a model" => |c| toggle(c, "model", true).await;
    post "/models/benchmark" Operate "Send small prompts to a model. Spends budget" => |c| benchmark(c).await;

    get "/keys" Manage "List API keys (never their secrets)" => |c| {
        let t = c.id.tenant_filter();
        let ids = c.app.store.identities().await?;
        Ok(json!({"data": ids.keys.into_iter().filter(|k| t.as_ref().is_none_or(|t| *t == k.tenant)).collect::<Vec<_>>()}))
    };
    post "/keys" Manage "Create an API key; the secret is shown once" => |c| {
        let n: NewKey = c.parse()?;
        c.own(&n.tenant)?;
        c.may_grant(n.role)?;
        let (k, secret) = c.app.store.create_key(n, c.now()).await?;
        c.audit("key.create", &k.id, json!({"tenant": k.tenant, "role": k.role, "options": k.options})).await?;
        c.app.refresh_auth().await?;
        Ok(json!({"key": k, "secret": secret}))
    };
    post "/keys/{id}/revoke" Manage "Revoke an API key immediately" => |c| {
        let id = c.p("id");
        if !c.app.store.revoke_key(id.clone(), c.id.tenant_filter(), c.now()).await? {
            return Err(GatewayError::not_found("active key"));
        }
        c.app.refresh_auth().await?;
        c.audit("key.revoke", &id, Value::Null).await?;
        Ok(json!({"id": id, "revoked": true}))
    };
    post "/keys/{id}/rotate" Manage "Issue a replacement key; the old one lasts for grace_seconds" => |c| {
        let id = c.p("id");
        let grace = c.body["grace_seconds"].as_i64().unwrap_or(0).clamp(0, 30 * 86_400) * 1000;
        let (k, secret) = c.app.store.rotate_key(id.clone(), c.id.tenant_filter(), grace, c.now()).await?;
        c.app.refresh_auth().await?;
        c.audit("key.rotate", &id, json!({"replacement": k.id, "grace_ms": grace})).await?;
        Ok(json!({"key": k, "secret": secret}))
    };

    get "/users" Manage "List users" => |c| {
        let t = c.id.tenant_filter();
        Ok(json!({"data": c.app.store.identities().await?.users.into_iter().filter(|u| t.as_ref().is_none_or(|t| *t == u.tenant)).collect::<Vec<_>>()}))
    };
    post "/users" Manage "Create or update a user" => |c| {
        let u: UserRow = c.parse()?;
        c.own(&u.tenant)?;
        c.may_grant(u.role)?;
        if let Some(old) = c.app.store.identities().await?.users.iter().find(|x| x.id == u.id) {
            c.own(&old.tenant)?;
            c.may_grant(old.role)?;
        }
        let (id, detail) = (u.id.clone(), json!(u));
        c.app.store.put_user(u, c.now()).await?;
        c.app.refresh_auth().await?;
        c.audit("user.put", &id, detail.clone()).await?;
        Ok(detail)
    };
    get "/tenants" Read "List tenants" => |c| {
        let t = c.id.tenant_filter();
        let s = c.app.snap.load_full();
        let rows = c.app.store.identities().await?.tenants;
        Ok(json!({"data": rows.into_iter().filter(|x| t.as_ref().is_none_or(|t| *t == x.id)).map(|x| {
            let policy = s.cfg.tenants.get(&x.id);
            json!({"id": x.id, "display_name": x.display_name, "enabled": x.enabled, "policy": policy})
        }).collect::<Vec<_>>()}))
    };
    post "/tenants" Platform "Create or update a tenant" => |c| {
        let t: TenantRow = c.parse()?;
        let (id, detail) = (t.id.clone(), json!(t));
        c.app.store.put_tenant(t, c.now()).await?;
        c.app.refresh_auth().await?;
        c.audit("tenant.put", &id, detail.clone()).await?;
        Ok(detail)
    };

    get "/routing" Read "Routing settings, aliases, and canary results" => |c| {
        let s = c.app.snap.load_full();
        let aliases: serde_json::Map<String, Value> = sluice_router::select::alias_names(&s.cfg).into_iter()
            .map(|a| { let v = s.cfg.aliases.get(&a).cloned().or_else(|| sluice_router::select::builtin_alias(&a)); (a, json!(v)) }).collect();
        Ok(json!({"routing": s.cfg.routing, "aliases": aliases, "canary_stats": c.app.router.canary_stats()}))
    };
    post "/routing/simulate" Read "Explain routing for a prompt or request without calling a provider" => |c| simulate(c).await;
    post "/routing/canaries/{name}/reset" Operate "Re-enable a canary that was disabled automatically" => |c| {
        let n = c.p("name");
        let known = c.app.router.reset_canary(&n);
        c.audit("canary.reset", &n, Value::Null).await?;
        Ok(json!({"name": n, "had_state": known}))
    };
    get "/policies" Read "Tenant policies and security settings in force" => |c| {
        let s = c.app.snap.load_full();
        let t = c.id.tenant_filter();
        let tenants: HashMap<_, _> = s.cfg.tenants.iter().filter(|(k, _)| t.as_ref().is_none_or(|t| t == *k)).collect();
        Ok(json!({"tenants": tenants, "security": s.cfg.security, "mcp_default": s.cfg.mcp.default_policy, "caller": c.id.policy(&s.cfg)}))
    };

    get "/budgets" Read "Budget limits with current use" => |c| {
        settled(&c.app).await?;
        let s = c.app.snap.load_full();
        let mine = c.id.tenant_filter();
        let rows = c.app.store.budget_status(s.budget.clone(), c.now()).await?;
        let rows: Vec<_> = rows.into_iter().filter(|b| mine.as_ref().is_none_or(|t| b.entity_key.contains(&format!("tenant:{t}")) || b.entity_key.contains(&format!("{t}/")))).collect();
        Ok(json!({"data": rows, "currency": s.cfg.budget.currency, "timezone": s.cfg.budget.timezone, "strict": s.cfg.budget.strict, "free_only": s.cfg.budget.free_only,
            "frozen": freeze_state(&c.app).await?, "authoritative": if c.app.redis.is_some() { "redis" } else { "sqlite" }}))
    };
    post "/budgets" Operate "Create or replace a limit" => |c| {
        if c.app.redis.is_some() {
            return Err(GatewayError::new(ErrorKind::Conflict, "with several replicas, set limits in the shared configuration file"));
        }
        let l = c.app.store.put_budget(c.parse()?, c.now()).await?;
        c.audit("budget.put", &l.id, json!(l)).await?;
        Ok(json!(l))
    };
    delete "/budgets/{id}" Operate "Remove a limit created through the API" => |c| {
        let id = c.p("id");
        if !c.app.store.delete_budget(id.clone()).await? {
            return Err(GatewayError::not_found("budget"));
        }
        c.audit("budget.delete", &id, Value::Null).await?;
        Ok(json!({"id": id, "deleted": true}))
    };
    post "/budgets/freeze" Operate "Refuse all paid requests at once" => |c| {
        let r = c.body["reason"].as_str().unwrap_or("frozen by an operator").to_string();
        c.app.set_freeze(Some(r.clone())).await?;
        c.audit("budget.freeze", "global", json!({ "reason": r })).await?;
        Ok(json!({"frozen": r}))
    };
    post "/budgets/unfreeze" Operate "Allow paid requests again" => |c| {
        c.app.set_freeze(None).await?;
        c.audit("budget.unfreeze", "global", Value::Null).await?;
        Ok(json!({"frozen": null}))
    };
    get "/budgets/unresolved" Operate "Reservations whose final cost is unknown" => |c| {
        settled(&c.app).await?;
        Ok(json!({"data": c.app.store.unresolved(c.limit()?).await?}))
    };
    post "/budgets/reconcile/{id}" Operate "Set the true cost of an unresolved reservation; omit amount to release it" => |c| {
        let id = c.p("id");
        let amount: Option<Money> = match c.body.get("amount") {
            None | Some(Value::Null) => None,
            Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| GatewayError::invalid(e.to_string()))?),
        };
        if !c.app.store.reconcile(id.clone(), amount, c.id.actor(), c.now()).await? {
            return Err(GatewayError::not_found("unresolved reservation"));
        }
        c.audit("budget.reconcile", &id, json!({ "amount": amount })).await?;
        Ok(json!({"id": id, "amount": amount}))
    };
    post "/budgets/verify" Operate "Compare budget counters with the ledger" => |c| {
        settled(&c.app).await?;
        let bad = c.app.store.verify_counters().await?;
        Ok(json!({"ok": bad.is_empty(), "mismatches": bad}))
    };
    post "/budgets/adopt-redis" Platform "Accept Redis state after data loss, once reviewed" => |c| {
        let r = c.app.redis.as_ref().ok_or_else(|| GatewayError::invalid("coordination mode is not redis"))?;
        let e = r.adopt().await.map_err(|e| GatewayError::new(ErrorKind::StorageUnavailable, e.to_string()))?;
        crate::state::save_epoch(&c.app.store, e.clone()).await?;
        c.audit("budget.adopt_redis", &e, Value::Null).await?;
        Ok(json!({"epoch": e}))
    };
    get "/pricing" Read "Prices in force" => |c| Ok(json!({"prices": c.app.snap.load().registry.prices(), "currency": c.app.snap.load().cfg.budget.currency}));
    get "/pricing/history" Read "Every price list ever in force" => |c| Ok(json!({"data": c.app.store.pricing_versions().await?}));
    get "/usage" Read "Ledger totals (?group=model|provider|tenant|user|api_key|purpose|day|total&from&to in ms)" => |c| {
        settled(&c.app).await?;
        let g = c.q.get("group").cloned().unwrap_or_else(|| "model".into());
        let rows = c.app.store.usage(&g, c.num("from", 0)?, c.num("to", i64::MAX)?, c.id.tenant_filter()).await?;
        Ok(json!({"group": g, "data": rows}))
    };
    get "/costs" Read "Cost report by model, provider, tenant, and purpose" => |c| {
        settled(&c.app).await?;
        let (from, to, t) = (c.num("from", c.now() - 30 * 86_400_000)?, c.num("to", i64::MAX)?, c.id.tenant_filter());
        let mut o = json!({"from": from, "currency": c.app.snap.load().cfg.budget.currency});
        for g in ["total", "day", "model", "provider", "tenant", "user", "purpose"] {
            o[g] = json!(c.app.store.usage(g, from, to, t.clone()).await?);
        }
        Ok(o)
    };

    get "/sessions" Read "Recent sessions" => |c| Ok(json!({"data": c.app.store.sessions(c.id.tenant_filter(), c.limit()?).await?}));
    get "/requests" Read "Recent requests (?status&before&limit)" => |c| {
        let rows = c.app.store.requests(c.id.tenant_filter(), c.q.get("status").filter(|s| !s.is_empty()).cloned(), c.num("before", i64::MAX)?, c.limit()?).await?;
        let rows: Vec<Value> = rows.into_iter().map(|r| { let mut v = json!(r); if let Some(o) = v.as_object_mut() { o.remove("detail"); } v }).collect();
        Ok(json!({ "data": rows }))
    };
    get "/requests/live" Read "Requests in progress" => |c| {
        let t = c.id.tenant_filter();
        let mut v: Vec<_> = c.app.live.lock().unwrap_or_else(|p| p.into_inner()).values().filter(|l| t.as_ref().is_none_or(|t| *t == l.tenant)).cloned().collect();
        v.sort_by_key(|l| l.started_at);
        Ok(json!({"data": v, "now": c.now()}))
    };
    get "/traces/{id}" Read "Full trace of one request, by request ID" => |c| {
        settled(&c.app).await?;
        let r = c.app.store.request(c.p("id"), c.id.tenant_filter()).await?.ok_or_else(|| GatewayError::not_found("request"))?;
        let attempts = c.app.store.reservations_for_request(&r.id).await?;
        Ok(json!({"request": r, "reservations": attempts}))
    };
    get "/replay" Read "Requests that can be replayed" => |c| {
        let rows = c.app.store.fixtures(c.id.tenant_filter(), c.limit()?).await?;
        Ok(json!({"capture_enabled": c.app.snap.load().cfg.telemetry.capture_prompts,
            "data": rows.into_iter().map(|(id, tenant, at)| json!({"request_id": id, "tenant": tenant, "at": at})).collect::<Vec<_>>()}))
    };
    post "/replay/{id}" Read "Re-run routing for a recorded request without contacting providers (?against=current|recorded)" => |c| {
        let current = c.q.get("against").is_some_and(|a| a == "current");
        let id = c.p("id");
        let r = crate::replay::replay(&c.app, &id, c.id.tenant_filter().as_deref(), current).await?;
        c.audit("replay.run", &id, json!({ "current": current })).await?;
        Ok(r)
    };

    get "/cache" Read "Response cache statistics" => |c| Ok(json!({"stats": c.app.cache.stats(), "config": c.app.snap.load().cfg.cache}));
    post "/cache/clear" Operate "Empty the response cache" => |c| {
        let n = c.app.cache.clear() + c.app.store.cache_clear().await?;
        c.audit("cache.clear", "all", json!({ "entries": n })).await?;
        Ok(json!({"cleared": n}))
    };
    get "/circuits" Read "Circuit breakers and cooldowns" => |c| Ok(json!({"data": c.app.router.health.list(c.now()), "config": c.app.snap.load().cfg.circuit_breaker}));
    post "/circuits/reset" Operate "Close a breaker and clear its cooldown (body: key)" => |c| {
        let k = c.text("key")?;
        if !c.app.router.health.reset(&k) {
            return Err(GatewayError::not_found("circuit"));
        }
        c.audit("circuit.reset", &k, Value::Null).await?;
        Ok(json!({"key": k, "reset": true}))
    };

    get "/mcp/servers" Read "Configured MCP servers" => |c| {
        let s = c.app.snap.load_full();
        let pins = c.app.store.tool_schemas().await?;
        Ok(json!({"enabled": s.cfg.mcp.enabled, "default_policy": s.cfg.mcp.default_policy, "data": s.cfg.mcp.servers.iter().map(|(n, m)| {
            let mine: Vec<_> = pins.iter().filter(|p| p.server == *n).collect();
            json!({"name": n, "config": m, "known_tools": mine.len(), "schemas": mine})
        }).collect::<Vec<_>>()}))
    };
    get "/mcp/servers/{name}" Operate "Connect to an MCP server and list its tools" => |c| c.app.tools.inspect(&c.app.snap.load_full().cfg.mcp, &c.p("name")).await;
    post "/mcp/servers/{name}/accept" Operate "Accept a tool's changed schema after review (body: tool)" => |c| {
        let (s, t) = (c.p("name"), c.text("tool")?);
        if !c.app.store.accept_tool_schema(s.clone(), t.clone(), c.now()).await? {
            return Err(GatewayError::not_found("pending schema change"));
        }
        c.app.tools.disconnect(&s);
        c.audit("mcp.accept_schema", &format!("{s}__{t}"), Value::Null).await?;
        Ok(json!({"server": s, "tool": t, "accepted": true}))
    };
    get "/mcp/approvals" ApproveTools "Tool calls awaiting or past approval" => |c| Ok(json!({"data": c.app.store.approvals(c.id.tenant_filter(), c.limit()?).await?, "now": c.now()}));
    post "/mcp/approvals/{id}/approve" ApproveTools "Approve one exact invocation" => |c| decide(c, true).await;
    post "/mcp/approvals/{id}/reject" ApproveTools "Reject an invocation" => |c| decide(c, false).await;

    get "/config" Operate "Active configuration with sensitive values masked" => |c| {
        let s = c.app.snap.load_full();
        Ok(json!({"version": s.version, "checksum": s.checksum, "file": c.app.config_path, "config": masked(&s.cfg)}))
    };
    get "/config/history" Operate "Configuration versions" => |c| Ok(json!({"active": c.app.snap.load().version, "data": c.app.store.config_history(c.limit()?).await?}));
    post "/config/validate" Operate "Validate TOML without applying it (body: toml)" => |c| {
        let env: Vec<_> = std::env::vars().filter(|(k, _)| k.starts_with("SLUICE__")).collect();
        match sluice_config::load_str(&c.text("toml")?, &env, &c.app.overrides) {
            Ok(l) => Ok(json!({"valid": true, "checksum": l.checksum, "warnings": l.warnings})),
            Err(e) => Ok(json!({"valid": false, "error": e.to_string()})),
        }
    };
    put "/config" Operate "Validate, save, and apply new TOML (body: toml)" => |c| {
        let r = c.app.replace_config(c.text("toml")?, "api", &c.id.actor()).await?;
        c.audit("config.put", "config", r.clone()).await?;
        Ok(r)
    };
    post "/config/reload" Operate "Re-read the configuration file" => |c| {
        let r = c.app.reload_file("api", &c.id.actor()).await?;
        c.audit("config.reload", "config", r.clone()).await?;
        Ok(r)
    };
    post "/config/rollback/{version}" Operate "Restore an earlier configuration version" => |c| {
        let v: i64 = c.p("version").parse().map_err(|_| GatewayError::invalid("version must be an integer"))?;
        let text = c.app.store.config_source(v).await?.ok_or_else(|| GatewayError::not_found("configuration version"))?;
        let r = c.app.replace_config(text, "rollback", &c.id.actor()).await?;
        c.audit("config.rollback", &v.to_string(), r.clone()).await?;
        Ok(r)
    };

    get "/audit" Audit "Audit log (?before&limit)" => |c| Ok(json!({"data": c.app.store.audit_list(c.id.tenant_filter(), c.num("before", i64::MAX)?, c.limit()?).await?}));
    post "/audit/verify" Audit "Verify the audit chain's signatures" => |c| Ok(json!(c.app.store.audit_verify(&c.app.audit_keys).await?));
    post "/audit/rotate-key" Platform "Start signing with a new audit key" => |c| {
        let id = c.app.audit_keys.rotate()?;
        c.audit("audit.rotate_key", &id, Value::Null).await?;
        Ok(json!({"key_id": id}))
    };
}

/// The freeze in force. With Redis another replica may have set it.
async fn freeze_state(app: &App) -> Result<Option<String>, GatewayError> {
    match &app.redis {
        Some(r) => Ok(r.freeze_reason().await.unwrap_or_else(|_| Some("Redis is unreachable; paid requests are refused".into()))),
        None => Ok(app.store.freeze_reason().await?),
    }
}

/// Waits for queued settlements so that reports include finished requests.
async fn settled(app: &App) -> Result<(), GatewayError> {
    Ok(app.store.write(|_| Ok(())).await?)
}

async fn toggle(c: Call, kind: &'static str, disabled: bool) -> Out {
    let snap = c.app.snap.load_full();
    let key = if kind == "provider" {
        let n = c.p("name");
        snap.cfg.providers.get(&n).ok_or_else(|| GatewayError::not_found("provider"))?;
        format!("provider:{n}")
    } else {
        let id = c.text("id")?;
        format!("model:{}", snap.registry.resolve(&id).ok_or_else(|| GatewayError::not_found("model"))?.id)
    };
    c.app.store.set_override("disabled", key.clone(), disabled.then(|| "true".into()), c.now()).await?;
    c.app.router.health.set_disabled(&key, disabled);
    c.audit(if disabled { "target.disable" } else { "target.enable" }, &key, Value::Null).await?;
    Ok(json!({"key": key, "disabled": disabled}))
}

async fn decide(c: Call, approve: bool) -> Out {
    #[derive(Deserialize, Default)]
    #[serde(default, deny_unknown_fields)]
    struct B {
        max_uses: Option<i64>,
        ttl_seconds: Option<i64>,
    }
    let b: B = c.parse()?;
    let ttl = b.ttl_seconds.unwrap_or(c.app.snap.load().cfg.mcp.approval_ttl_seconds as i64).clamp(1, 86_400) * 1000;
    let a = c
        .app
        .store
        .decide_approval(c.p("id"), c.id.tenant_filter(), approve, b.max_uses.unwrap_or(1).clamp(1, 100), ttl, c.id.actor(), c.now())
        .await?;
    c.audit(
        if approve { "approval.approve" } else { "approval.reject" },
        &a.id,
        json!({"tool": a.tool, "args_hash": a.args_hash, "session": a.session}),
    )
    .await?;
    Ok(json!(a))
}

fn providers(app: &App) -> Vec<Value> {
    let s = app.snap.load_full();
    let circuits = app.router.health.list(app.clock.now_ms());
    s.providers
        .iter()
        .map(|(n, p)| {
            let k = format!("provider:{n}");
            json!({
                "name": n, "type": p.cfg.r#type, "base_url": mask_url(&p.cfg.base_url), "enabled": p.cfg.enabled, "credentials": p.credentials(),
                "missing_credential": p.missing_credential(), "available_permits": p.permits.available_permits(), "max_concurrency": p.cfg.max_concurrency,
                "local": p.cfg.local, "privacy": p.cfg.privacy, "models": s.registry.iter().filter(|m| m.provider == *n).count(),
                "circuit": circuits.iter().find(|b| b.key == k), "last_check": app.discovery_status(n),
            })
        })
        .collect()
}

fn model(app: &App, m: &sluice_router::Model) -> Value {
    let mut v = json!(m);
    v["free"] = json!(m.is_free());
    v["stats"] = json!(app.router.health.stats(&m.id).snapshot());
    let k = format!("model:{}", m.id);
    v["circuit"] = json!(app.router.health.list(app.clock.now_ms()).into_iter().find(|b| b.key == k));
    v
}

fn mask_url(u: &str) -> String {
    match (u.split_once("://"), u.rfind('@')) {
        (Some((s, _)), Some(at)) => format!("{s}://***{}", &u[at..]),
        _ => u.into(),
    }
}

/// Configuration for display. Credentials normally live in environment
/// variables, but header values and URLs may still embed them.
pub fn masked(c: &sluice_config::Config) -> Value {
    let mut c = c.clone();
    for p in c.providers.values_mut() {
        p.headers.values_mut().for_each(|v| *v = "***".into());
        p.base_url = mask_url(&p.base_url);
        p.proxy_url = p.proxy_url.as_deref().map(mask_url);
    }
    for m in c.mcp.servers.values_mut() {
        m.url = m.url.as_deref().map(mask_url);
    }
    json!(c)
}

#[derive(Deserialize)]
struct AddProvider {
    name: String,
    #[serde(flatten)]
    settings: serde_json::Map<String, Value>,
}

async fn add_provider(c: Call) -> Out {
    let a: AddProvider = c.parse()?;
    let path = c.app.config_path.clone().ok_or_else(|| GatewayError::invalid("the gateway was started without a configuration file"))?;
    let text = tokio::fs::read_to_string(&path).await.map_err(|e| GatewayError::invalid(e.to_string()))?;
    let text = append_provider(&text, &a.name, a.settings).map_err(GatewayError::invalid)?;
    let r = c.app.replace_config(text, "api", &c.id.actor()).await?;
    c.audit("provider.add", &a.name, r.clone()).await?;
    Ok(r)
}

/// Appends a provider table, leaving the rest of the file untouched.
pub fn append_provider(text: &str, name: &str, settings: serde_json::Map<String, Value>) -> Result<String, String> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err("provider names may contain only letters, digits, '-' and '_'".into());
    }
    let doc: toml::Table = text.parse().map_err(|e: toml::de::Error| e.message().to_string())?;
    if doc.get("providers").and_then(|p| p.get(name)).is_some() {
        return Err(format!("provider {name:?} already exists"));
    }
    let body = toml::to_string(&settings).map_err(|e| e.to_string())?;
    Ok(format!("{}\n\n[providers.{name}]\n{body}", text.trim_end()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Simulate {
    #[serde(default)]
    prompt: Option<String>,
    /// A Chat Completions request body.
    #[serde(default)]
    request: Option<Value>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    tenant: Option<String>,
}

async fn simulate(c: Call) -> Out {
    let s: Simulate = c.parse()?;
    let snap = c.app.snap.load_full();
    let req = simulated_request(s.prompt, s.request, s.model.or(Some(snap.cfg.routing.default_model.clone())))?;
    let mut id = c.id.clone();
    if let Some(t) = s.tenant {
        c.own(&t)?;
        id.tenant = t;
    }
    let (class, decision) = crate::replay::simulate_live(&c.app, &snap, &id, &req)?;
    Ok(
        json!({"provider_called": false, "classification": class, "decision": decision, "estimated_input_tokens": tokens::estimate_request(&req)}),
    )
}

pub fn simulated_request(prompt: Option<String>, request: Option<Value>, model: Option<String>) -> Result<ChatRequest, GatewayError> {
    match (prompt, request) {
        (Some(p), None) => Ok(ChatRequest {
            model: model.unwrap_or_else(|| "sluice-auto".into()),
            messages: vec![Message::text(Role::User, p)],
            ..Default::default()
        }),
        (None, Some(r)) => sluice_provider::wire::openai::parse_request(r),
        _ => Err(GatewayError::invalid("give either prompt or request")),
    }
}

/// Measures a real model. Goes through the normal pipeline, so budgets apply.
async fn benchmark(c: Call) -> Out {
    let model = c.text("model")?;
    let n = c.body["requests"].as_u64().unwrap_or(3).clamp(1, 20);
    if c.body["confirm_spend"] != true {
        return Err(GatewayError::invalid("this sends real requests to the provider; set confirm_spend to true"));
    }
    let (mut runs, mut cost) = (vec![], Money::ZERO);
    for _ in 0..n {
        let mut ctx = context(&c.app, c.id.clone(), &HeaderMap::new(), new_id("req"), "benchmark");
        ctx.cache.bypass = true;
        ctx.admission = Some(crate::api::admit(&c.app, &c.id).await?);
        let req = ChatRequest {
            model: model.clone(),
            messages: vec![Message::text(Role::User, "Count from 1 to 20.")],
            max_output_tokens: Some(128),
            ..Default::default()
        };
        let t = std::time::Instant::now();
        match crate::pipeline::execute(ctx, req).await {
            Ok(crate::pipeline::Reply::Full(r, h)) => {
                cost = cost.saturating_add(h.cost);
                let ms = t.elapsed().as_millis() as u64;
                let out = r.usage.map(|u| u.output);
                runs.push(json!({"ok": true, "model": h.model, "duration_ms": ms, "output_tokens": out, "tokens_per_second": out.map(|o| o as f64 * 1000.0 / ms.max(1) as f64)}));
            }
            Ok(_) => {}
            Err(e) => runs.push(json!({"ok": false, "error": e.message})),
        }
    }
    c.audit("model.benchmark", &model, json!({"requests": n, "cost": cost})).await?;
    Ok(json!({"model": model, "runs": runs, "cost": cost}))
}

async fn overview(c: Call) -> Out {
    let (app, now) = (&c.app, c.now());
    let t = c.id.tenant_filter();
    let snap = app.snap.load_full();
    let tz: chrono_tz::Tz = snap.budget.tz;
    let day = sluice_store::window_bounds(sluice_config::Window::Day, now, tz).0;
    let month = sluice_store::window_bounds(sluice_config::Window::Month, now, tz).0;
    let (rss, cpu) = crate::telemetry::process_usage();
    let live = app.live.lock().unwrap_or_else(|p| p.into_inner()).values().filter(|l| t.as_ref().is_none_or(|t| *t == l.tenant)).count();
    // Process-wide figures are shown only to platform roles.
    let platform = t.is_none();
    Ok(json!({
        "now": now, "version": env!("CARGO_PKG_VERSION"), "config_version": snap.version, "currency": snap.cfg.budget.currency,
        "active_requests": live, "active_streams": if platform { json!(app.metrics.streams.get()) } else { Value::Null },
        "traffic": if platform { app.recent.summary(now) } else { Value::Null },
        "today": app.store.usage("total", day, i64::MAX, t.clone()).await?.pop(),
        "month": app.store.usage("total", month, i64::MAX, t.clone()).await?.pop(),
        "by_model": app.store.usage("model", day, i64::MAX, t.clone()).await?,
        "by_day": app.store.usage("day", now - 14 * 86_400_000, i64::MAX, t.clone()).await?,
        "cache": if platform { json!(app.cache.stats()) } else { Value::Null },
        "providers": if platform { json!(providers(app)) } else { Value::Null },
        "budgets": if platform { json!(app.store.budget_status(snap.budget.clone(), now).await?.into_iter().filter(|b| b.limit.scope == sluice_config::Scope::Global).collect::<Vec<_>>()) } else { Value::Null },
        "frozen": freeze_state(app).await?,
        "process": if platform { json!({"rss_bytes": rss, "cpu_seconds": cpu, "uptime_seconds": app.started.elapsed().as_secs()}) } else { Value::Null },
    }))
}

async fn system(c: Call) -> Out {
    if c.id.tenant_filter().is_some() {
        return Err(GatewayError::new(ErrorKind::PermissionDenied, "platform roles only"));
    }
    let app = &c.app;
    let snap = app.snap.load_full();
    let (rss, cpu) = crate::telemetry::process_usage();
    let size = std::fs::metadata(app.store.path()).map(|m| m.len()).unwrap_or(0);
    let redis = match &app.redis {
        None => json!({"mode": "single"}),
        Some(r) => match r.healthy().await {
            Ok(()) => json!({"mode": "redis", "ok": true}),
            Err(e) => json!({"mode": "redis", "ok": false, "error": e.to_string()}),
        },
    };
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"), "config_version": snap.version, "uptime_seconds": app.started.elapsed().as_secs(),
        "rss_bytes": rss, "cpu_seconds": cpu, "database": {"path": app.store.path(), "bytes": size, "backlog": app.store.backlog()},
        "coordination": redis, "sessions_tracked": app.sessions.len(), "models": snap.registry.len(), "waiting": app.waiting.load(std::sync::atomic::Ordering::Relaxed),
        "admission_available": app.admission.available_permits(), "listen": snap.cfg.server.listen, "metrics_listen": snap.cfg.server.metrics_listen,
    }))
}

async fn metrics(State(app): State<Arc<App>>) -> Response {
    app.update_gauges().await;
    ([(header::CONTENT_TYPE, "application/openmetrics-text; version=1.0.0; charset=utf-8")], app.metrics.render()).into_response()
}

pub fn metrics_router(app: Arc<App>) -> Router {
    Router::new().route("/metrics", get(metrics)).merge(health_routes()).with_state(app)
}

pub fn router(app: Arc<App>) -> Router {
    let mut r = admin_routes().merge(health_routes()).route("/openapi.json", get(|| async { axum::Json(openapi()) }));
    // Metrics carry tenant-independent operational data; here they need a role.
    r = r.route(
        "/metrics",
        get(|State(app): State<Arc<App>>, Extension(peer): Extension<Peer>, h: HeaderMap| async move {
            match admin_identity(&app, &h, peer, false).await.and_then(|i| i.require(Perm::Read).map(|()| i)) {
                Ok(i) if i.tenant_filter().is_none() => metrics(State(app)).await,
                Ok(_) => error_response(&GatewayError::new(ErrorKind::PermissionDenied, "platform roles only"), &new_id("adm"), Wire::Chat),
                Err(e) => error_response(&e, &new_id("adm"), Wire::Chat),
            }
        }),
    );
    if app.snap.load().cfg.dashboard.enabled {
        r = r.route("/", get(|| asset("index.html"))).route("/assets/{name}", get(|Path(n): Path<String>| async move { asset(&n).await }));
    }
    r.fallback(|| async { error_response(&GatewayError::not_found("route"), &new_id("adm"), Wire::Chat) }).with_state(app)
}

async fn asset(name: &str) -> Response {
    let (body, ty) = match name {
        "index.html" => (include_str!("../dashboard/index.html"), "text/html; charset=utf-8"),
        "app.js" => (include_str!("../dashboard/app.js"), "text/javascript; charset=utf-8"),
        "style.css" => (include_str!("../dashboard/style.css"), "text/css; charset=utf-8"),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let mut r = body.into_response();
    for (k, v) in [
        ("content-type", ty),
        ("cache-control", "no-cache"),
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
    ] {
        r.headers_mut().insert(k, HeaderValue::from_static(v));
    }
    r
}

/// Describes both HTTP surfaces.
pub fn openapi() -> Value {
    let body = |d: &str| json!({"required": true, "content": {"application/json": {"schema": {"type": "object", "description": d}}}});
    let ok = json!({"200": {"description": "Success"}, "default": {"description": "Error", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Error"}}}}});
    let mut paths = json!({});
    for (m, p, s) in [
        ("post", "/v1/chat/completions", "OpenAI Chat Completions"),
        ("post", "/v1/responses", "OpenAI Responses (stateless)"),
        ("post", "/v1/messages", "Anthropic Messages"),
        ("post", "/v1/embeddings", "OpenAI Embeddings"),
        ("get", "/v1/models", "Models and aliases the caller may use"),
        ("get", "/v1/models/{model}", "One model or alias"),
        ("post", "/v1/agent/runs", "Start a managed agent run (when enabled)"),
        ("get", "/v1/agent/runs/{id}", "Managed run status"),
        ("post", "/v1/agent/runs/{id}/resume", "Continue a run after approval"),
        ("post", "/mcp", "MCP Streamable HTTP endpoint"),
        ("get", "/health", "Readiness"),
        ("get", "/health/live", "Liveness"),
        ("get", "/health/ready", "Readiness"),
        ("get", "/version", "Version"),
        ("get", "/metrics", "OpenMetrics (metrics and management listeners)"),
    ] {
        paths[p][m] = json!({"summary": s, "tags": ["gateway"], "responses": ok});
        if m == "post" && !p.ends_with("resume") {
            paths[p][m]["requestBody"] = body("See docs/api.md for supported fields");
        }
    }
    for r in ROUTES {
        let p = format!("/admin/v1{}", r.path);
        let mut op = json!({"summary": r.summary, "tags": ["management"], "x-permission": format!("{:?}", r.perm), "responses": ok});
        if matches!(r.method, "post" | "put") {
            op["requestBody"] = json!({"content": {"application/json": {"schema": {"type": "object"}}}});
        }
        paths[&p][r.method] = op;
    }
    // Path parameters are derived from the templates.
    for (p, ops) in paths.as_object_mut().into_iter().flatten() {
        let params: Vec<Value> = p
            .split('{')
            .skip(1)
            .filter_map(|s| s.split('}').next())
            .map(|n| json!({"name": n, "in": "path", "required": true, "schema": {"type": "string"}}))
            .collect();
        if !params.is_empty() {
            ops["parameters"] = json!(params);
        }
    }
    json!({
        "openapi": "3.1.0",
        "info": {"title": "Sluice", "version": env!("CARGO_PKG_VERSION"), "description": "Gateway paths are served on the API listener; /admin/v1 paths on the management listener.", "license": {"name": "Apache-2.0"}},
        "security": [{"bearer": []}],
        "paths": paths,
        "components": {
            "securitySchemes": {"bearer": {"type": "http", "scheme": "bearer"}},
            "schemas": {"Error": {"type": "object", "properties": {"error": {"type": "object", "properties": {
                "code": {"type": "string"}, "type": {"type": "string"}, "message": {"type": "string"}, "request_id": {"type": "string"}, "retryable": {"type": "boolean"}, "retry_after_seconds": {"type": "integer"}, "details": {}}}}}}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_append() {
        let s = json!({"type": "ollama", "base_url": "http://127.0.0.1:11434"}).as_object().unwrap().clone();
        let t = append_provider("# keep me\n[server]\n", "ol", s.clone()).unwrap();
        assert!(t.starts_with("# keep me") && t.contains("[providers.ol]"));
        assert!(append_provider(&t, "ol", s.clone()).is_err() && append_provider("", "a.b", s).is_err());
    }

    #[test]
    fn masking() {
        assert_eq!(mask_url("http://u:p@h:1/x"), "http://***@h:1/x");
        assert_eq!(mask_url("http://h/x"), "http://h/x");
    }
}
