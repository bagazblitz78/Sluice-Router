//! Optional managed agent mode: a bounded loop of model calls and gated tool
//! calls with durable checkpoints.

use crate::api::{Peer, Wire, admit, context, error_response, identify, parse_json, read_body};
use crate::auth::{Identity, Perm};
use crate::mcp::{call_tool, caller};
use crate::pipeline::{Reply, execute};
use crate::state::App;
use axum::Extension;
use axum::extract::{Path, Request, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sluice_config::glob_match;
use sluice_core::*;
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    #[serde(default)]
    model: Option<String>,
    input: String,
    #[serde(default)]
    instructions: Option<String>,
    /// Globs over exposed tool names. Policy still applies.
    #[serde(default = "all")]
    tools: Vec<String>,
    /// Selects a model from `agent.phase_models`.
    #[serde(default)]
    phase: Option<String>,
    #[serde(default)]
    max_iterations: Option<u32>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
}
fn all() -> Vec<String> {
    vec!["*".into()]
}

#[derive(Serialize, Deserialize)]
struct Run {
    id: String,
    model: String,
    messages: Vec<Message>,
    tools: Vec<String>,
    max_iterations: u32,
    max_output_tokens: Option<u64>,
    session: String,
    iterations: u32,
    tool_calls: u32,
    cost: Money,
    active_ms: u64,
    /// Calls from the last model turn that have not finished.
    pending: Vec<ToolCall>,
    /// Hash and repeat count of the most recent call-and-result pair.
    repeat: (String, u32),
    steps: Vec<Value>,
}

enum End {
    Completed(String),
    Limit(String),
    Approval(Value),
    Failed(GatewayError),
}

pub async fn start(State(app): State<Arc<App>>, Extension(peer): Extension<Peer>, req: Request) -> Response {
    let rid = new_id("req");
    let (parts, body) = req.into_parts();
    let r = async {
        let id = check(&app, &parts.headers, peer).await?;
        let s: Start =
            serde_json::from_value(parse_json(&read_body(&app, body).await?)?).map_err(|e| GatewayError::invalid(e.to_string()))?;
        let snap = app.snap.load_full();
        let a = &snap.cfg.agent;
        let model = match (&s.phase, s.model) {
            (_, Some(m)) => m,
            (Some(p), None) => a.phase_models.get(p).cloned().ok_or_else(|| GatewayError::invalid(format!("unknown phase {p:?}")))?,
            _ => "sluice-agent".into(),
        };
        let mut messages: Vec<Message> = s.instructions.iter().map(|i| Message::text(Role::System, i.clone())).collect();
        messages.push(Message::text(Role::User, s.input));
        let run_id = new_id("run");
        let run = Run {
            session: run_id.clone(),
            id: run_id,
            model,
            messages,
            tools: s.tools,
            max_iterations: s.max_iterations.unwrap_or(a.max_iterations).min(a.max_iterations),
            max_output_tokens: s.max_output_tokens,
            iterations: 0,
            tool_calls: 0,
            cost: Money::ZERO,
            active_ms: 0,
            pending: vec![],
            repeat: Default::default(),
            steps: vec![],
        };
        Ok(drive(app.clone(), id, parts.headers, run).await)
    };
    respond(r.await, &rid)
}

pub async fn resume(State(app): State<Arc<App>>, Extension(peer): Extension<Peer>, Path(run): Path<String>, h: HeaderMap) -> Response {
    let r = async {
        let id = check(&app, &h, peer).await?;
        let sealed = app.store.claim_agent_run(run.clone(), id.tenant.clone(), id.user_or_key().into(), app.clock.now_ms()).await?;
        let sealed =
            sealed.ok_or_else(|| GatewayError::new(ErrorKind::Conflict, "the run does not exist or is not waiting for approval"))?;
        let plain = crate::replay::unseal(&app.payload_key, &run, &sealed)
            .ok_or_else(|| GatewayError::internal("checkpoint cannot be decrypted"))?;
        let state: Run = serde_json::from_slice(&plain).map_err(|_| GatewayError::internal("checkpoint is incompatible"))?;
        Ok(drive(app.clone(), id, h, state).await)
    };
    respond(r.await, &new_id("req"))
}

pub async fn show(State(app): State<Arc<App>>, Extension(peer): Extension<Peer>, Path(run): Path<String>, h: HeaderMap) -> Response {
    let r = async {
        let id = check(&app, &h, peer).await?;
        app.store.agent_run(run, id.tenant.clone(), id.user_or_key().into()).await?.ok_or_else(|| GatewayError::not_found("run"))
    };
    respond(r.await, &new_id("req"))
}

fn respond(r: Result<Value, GatewayError>, rid: &str) -> Response {
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => error_response(&e, rid, Wire::Chat),
    }
}

async fn check(app: &App, h: &HeaderMap, peer: Peer) -> Result<Identity, GatewayError> {
    let id = identify(app, h, peer, Perm::Infer).await?;
    id.require(Perm::Tools)?;
    if !app.snap.load().cfg.agent.managed_enabled {
        return Err(GatewayError::new(ErrorKind::PermissionDenied, "managed agent mode is disabled (agent.managed_enabled)"));
    }
    Ok(id)
}

/// Runs until completion, a limit, a failure, or a needed approval, saving a
/// checkpoint after every step.
async fn drive(app: Arc<App>, id: Identity, h: HeaderMap, mut run: Run) -> Value {
    let started = std::time::Instant::now();
    let prior = run.active_ms;
    let mut end = None;
    while end.is_none() {
        end = step(&app, &id, &h, &mut run).await.err();
        run.active_ms = prior + started.elapsed().as_millis() as u64;
        let max = app.snap.load().cfg.agent.max_run_seconds * 1000;
        if end.is_none() && run.active_ms >= max {
            end = Some(End::Limit("time limit reached".into()));
        }
        if end.is_none() {
            save(&app, &id, &run, "running", &Value::Null).await;
        }
    }
    let (status, extra) = match end {
        Some(End::Completed(t)) => ("completed", json!({ "output": t })),
        Some(End::Limit(m)) => ("limit_reached", json!({ "reason": m })),
        Some(End::Approval(d)) => ("approval_required", json!({ "approval": d })),
        Some(End::Failed(e)) => ("failed", json!({"error": {"code": e.kind, "message": e.message}})),
        None => ("failed", Value::Null),
    };
    let mut v = save(&app, &id, &run, status, &extra).await;
    v["status"] = json!(status);
    v
}

async fn save(app: &App, id: &Identity, run: &Run, status: &'static str, extra: &Value) -> Value {
    let mut d = json!({"id": run.id, "model": run.model, "iterations": run.iterations, "tool_calls": run.tool_calls, "cost": run.cost, "active_ms": run.active_ms, "steps": run.steps});
    for (k, v) in extra.as_object().into_iter().flatten() {
        d[k] = v.clone();
    }
    let sealed = serde_json::to_vec(run).ok().and_then(|b| crate::replay::seal(&app.payload_key, &run.id, &b)).unwrap_or_default();
    let mut stored = d.clone();
    // Generated text stays out of the plain-text column.
    if let Some(o) = stored.as_object_mut() {
        o.remove("output");
    }
    if let Err(e) = app
        .store
        .put_agent_run(run.id.clone(), id.tenant.clone(), id.user_or_key().into(), status, stored, sealed, app.clock.now_ms())
        .await
    {
        tracing::error!(run = run.id, error = %e, "agent checkpoint was not saved");
    }
    d
}

async fn step(app: &Arc<App>, id: &Identity, h: &HeaderMap, run: &mut Run) -> Result<(), End> {
    let snap = app.snap.load_full();
    let a = &snap.cfg.agent;
    let c = caller(id, Some(run.session.clone()));
    while let Some(call) = run.pending.first().cloned() {
        if run.tool_calls >= a.max_tool_calls {
            return Err(End::Limit(format!("tool call limit of {} reached", a.max_tool_calls)));
        }
        let args: Value =
            serde_json::from_str(if call.arguments.trim().is_empty() { "{}" } else { &call.arguments }).unwrap_or(Value::Null);
        // The key makes a resumed run unable to repeat a finished call.
        let r = if run.tools.iter().any(|g| glob_match(g, &call.name)) {
            call_tool(app, id, &c, &call.name, args.clone(), Some(format!("{}:{}", run.id, call.id))).await
        } else {
            Err(GatewayError::new(ErrorKind::ToolDenied, "tool is outside this run's tool set"))
        };
        let (text, failed) = match r {
            Ok(v) => {
                let t: Vec<&str> = v["content"].as_array().into_iter().flatten().filter_map(|p| p["text"].as_str()).collect();
                (t.join("\n"), v["isError"] == true)
            }
            Err(e) if e.kind == ErrorKind::ApprovalRequired => return Err(End::Approval(json!({"tool": call.name, "details": e.details}))),
            Err(e) if e.kind == ErrorKind::StorageUnavailable => return Err(End::Failed(e)),
            Err(e) => (format!("error: {}", e.message), true),
        };
        run.tool_calls += 1;
        run.steps.push(json!({"tool": call.name, "failed": failed}));
        // The same call with the same result is not progress.
        let sig = json::canonical_hash(&json!([call.name, args, text]));
        run.repeat = if run.repeat.0 == sig { (sig, run.repeat.1 + 1) } else { (sig, 1) };
        let mut m = Message::text(Role::Tool, text);
        m.tool_call_id = Some(call.id);
        run.messages.push(m);
        run.pending.remove(0);
        if run.repeat.1 >= a.repeated_tool_call_limit {
            return Err(End::Limit("no progress: the same tool call returned the same result repeatedly".into()));
        }
    }
    if run.iterations >= run.max_iterations {
        return Err(End::Limit(format!("iteration limit of {} reached", run.max_iterations)));
    }
    if run.cost >= a.max_run_cost {
        return Err(End::Limit(format!("run cost limit of {} reached", a.max_run_cost)));
    }
    run.iterations += 1;
    let tools: Vec<ToolDef> = app
        .tools
        .list(&snap.cfg.mcp, &c)
        .await
        .into_iter()
        .filter(|t| t.pinned && run.tools.iter().any(|g| glob_match(g, &t.name)))
        .map(|t| ToolDef {
            name: t.name,
            description: t.definition["description"].as_str().map(String::from),
            parameters: t.definition["inputSchema"].clone(),
            strict: None,
        })
        .collect();
    let mut ctx = context(app, id.clone(), h, new_id("req"), "agent");
    ctx.session = Some(run.session.clone());
    ctx.admission = Some(admit(app, id).await.map_err(End::Failed)?);
    let req = ChatRequest {
        model: run.model.clone(),
        messages: run.messages.clone(),
        tools,
        max_output_tokens: run.max_output_tokens,
        ..Default::default()
    };
    let request_id = ctx.request_id.clone();
    let (r, head) = match execute(ctx, req).await {
        Ok(Reply::Full(r, h)) => (r, h),
        Ok(Reply::Stream(..)) => return Err(End::Failed(GatewayError::internal("unexpected stream"))),
        Err(e) => return Err(End::Failed(e)),
    };
    run.cost = run.cost.saturating_add(head.cost);
    run.steps.push(json!({"request_id": request_id, "model": head.model, "cost": head.cost}));
    if r.tool_calls.is_empty() {
        return Err(End::Completed(r.text.clone()));
    }
    let mut m = Message::text(Role::Assistant, r.text.clone());
    m.content.splice(0..0, r.thinking.iter().cloned());
    m.tool_calls = r.tool_calls.clone();
    run.messages.push(m);
    run.pending = r.tool_calls.clone();
    Ok(())
}
