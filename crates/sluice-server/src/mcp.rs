//! MCP server endpoint: exposes policy-filtered tools from every configured
//! MCP server through one authenticated URL.

use crate::api::{Peer, identify, parse_json, read_body, session_of};
use crate::auth::{Identity, Perm};
use crate::state::App;
use crate::telemetry::l2;
use axum::Extension;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde_json::{Value, json};
use sluice_core::{ErrorKind, GatewayError};
use sluice_tools::Caller;
use sluice_tools::client::MODERN;
use std::sync::Arc;

const LEGACY: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

pub fn caller(id: &Identity, session: Option<String>) -> Caller {
    Caller {
        tenant: id.tenant.clone(),
        user: id.user_or_key().into(),
        role: serde_json::to_value(id.role).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default(),
        session: session.unwrap_or_else(|| id.key_id.clone()),
    }
}

/// Runs one tool call with metrics and an audit record. Arguments are recorded
/// by hash only.
pub async fn call_tool(app: &App, id: &Identity, c: &Caller, name: &str, args: Value, idem: Option<String>) -> Result<Value, GatewayError> {
    let snap = app.snap.load_full();
    let hash = sluice_core::json::canonical_hash(&args);
    let r = app.tools.call(&snap.cfg.mcp, c, name, args, idem).await;
    let outcome = r.as_ref().map_or_else(|e| e.kind.code(), |v| if v["isError"] == true { "tool_error".into() } else { "ok".into() });
    // Server labels come from configuration, never from the caller.
    let server = name.split_once("__").map(|x| x.0).filter(|s| snap.cfg.mcp.servers.contains_key(*s)).unwrap_or("unknown");
    match r.as_ref().map_err(|e| e.kind) {
        Err(ErrorKind::ToolDenied | ErrorKind::ApprovalRequired | ErrorKind::InvalidRequest | ErrorKind::Conflict) => {
            app.metrics.tool_rejections.get_or_create(&l2("server", server, "reason", &outcome)).inc()
        }
        _ => app.metrics.tool_calls.get_or_create(&l2("server", server, "outcome", &outcome)).inc(),
    };
    let target: String = name.chars().take(200).collect();
    app.audit(&id.actor(), &id.tenant, "tool.call", &target, json!({"outcome": outcome, "args_hash": hash, "session": c.session})).await?;
    r
}

fn rpc_error(status: u16, id: &Value, code: i64, message: &str, data: Value) -> Response {
    let mut e = json!({"code": code, "message": message});
    if !data.is_null() {
        e["data"] = data;
    }
    (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), axum::Json(json!({"jsonrpc": "2.0", "id": id, "error": e})))
        .into_response()
}

/// The header's single value; repeated headers are ambiguous and count as absent.
fn header(h: &HeaderMap, k: &str) -> Option<String> {
    let mut all = h.get_all(k).iter();
    let v = all.next().filter(|_| all.next().is_none())?.to_str().ok()?;
    match v.strip_prefix("=?base64?").and_then(|v| v.strip_suffix("?=")) {
        Some(b) => String::from_utf8(base64::engine::general_purpose::STANDARD.decode(b).ok()?).ok(),
        None => Some(v.to_string()),
    }
}

pub async fn handle(State(app): State<Arc<App>>, Extension(peer): Extension<Peer>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let h = parts.headers;
    let id = match identify(&app, &h, peer, Perm::Tools).await {
        Ok(i) => i,
        Err(e) => return crate::api::error_response(&e, &sluice_core::new_id("req"), crate::api::Wire::Chat),
    };
    let null = Value::Null;
    let m = match read_body(&app, body).await.and_then(|b| parse_json(&b)) {
        Ok(m) => m,
        Err(e) => return rpc_error(400, &null, -32700, &e.message, null.clone()),
    };
    let Some(method) = m["method"].as_str() else { return rpc_error(400, &null, -32600, "expected one JSON-RPC request", null.clone()) };
    let Some(rid) = m.get("id") else { return StatusCode::ACCEPTED.into_response() };
    let params = &m["params"];
    let meta = &params["_meta"];
    let modern = meta.get("io.modelcontextprotocol/protocolVersion").and_then(Value::as_str);
    if let Some(v) = modern {
        if v != MODERN {
            return rpc_error(400, rid, -32022, "unsupported protocol version", json!({"supported": [MODERN], "requested": v}));
        }
        let name = (method == "tools/call").then(|| params["name"].as_str().unwrap_or_default());
        let agrees = header(&h, "mcp-protocol-version").as_deref() == Some(v)
            && header(&h, "mcp-method").as_deref() == Some(method)
            && name.is_none_or(|n| header(&h, "mcp-name").as_deref() == Some(n));
        if !agrees {
            return rpc_error(400, rid, -32020, "MCP headers are missing or do not match the request", null.clone());
        }
        if !meta["io.modelcontextprotocol/clientCapabilities"].is_object() {
            return rpc_error(400, rid, -32602, "clientCapabilities are required", null.clone());
        }
    } else if method == "server/discover" {
        return rpc_error(400, rid, -32602, "request metadata is required", null.clone());
    }
    let info = json!({"name": "sluice", "version": env!("CARGO_PKG_VERSION")});
    let cfg = app.snap.load_full();
    let session = session_of(&app, &h).or_else(|| header(&h, "mcp-session-id"));
    let c = caller(&id, session);
    let mut result = match method {
        "server/discover" => {
            json!({"supportedVersions": [MODERN], "capabilities": {"tools": {}}, "_meta": {"io.modelcontextprotocol/serverInfo": info}, "ttlMs": 0, "cacheScope": "private"})
        }
        "initialize" => {
            let want = params["protocolVersion"].as_str().unwrap_or_default();
            let v = if LEGACY.contains(&want) { want } else { LEGACY[0] };
            json!({"protocolVersion": v, "capabilities": {"tools": {}}, "serverInfo": info})
        }
        "ping" => json!({}),
        "tools/list" => {
            let tools: Vec<Value> = app
                .tools
                .list(&cfg.cfg.mcp, &c)
                .await
                .into_iter()
                .filter(|t| t.pinned)
                .map(|t| {
                    let mut d = t.definition;
                    d["name"] = json!(t.name);
                    d
                })
                .collect();
            json!({"tools": tools, "ttlMs": 0, "cacheScope": "private"})
        }
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let idem = header(&h, "idempotency-key")
                .or_else(|| meta["sluice/idempotencyKey"].as_str().map(String::from))
                .filter(|k| k.len() <= 200);
            match call_tool(&app, &id, &c, name, args, idem).await {
                Ok(v) => v,
                // Refusals are tool results so that the model can react to them.
                Err(e) => json!({"isError": true, "content": [{"type": "text", "text": e.message}],
                    "_meta": {"sluice/error": {"code": e.kind, "details": e.details}}}),
            }
        }
        _ => return rpc_error(404, rid, -32601, "method not found", null.clone()),
    };
    if modern.is_some() {
        result["resultType"] = json!("complete");
    }
    axum::Json(json!({"jsonrpc": "2.0", "id": rid, "result": result})).into_response()
}
