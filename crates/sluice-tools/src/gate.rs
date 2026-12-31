//! Policy decisions for every tool call. Order: visibility, schema pin,
//! argument validation, approval, durable intent, execution, result checks.

use crate::client::{Client, McpError};
use crate::schema::{fingerprint, validate};
use serde::Serialize;
use serde_json::{Value, json};
use sluice_config::{Mcp, McpDefault, McpServer, ToolRisk, glob_match};
use sluice_core::json::canonical_hash;
use sluice_core::{Clock, ErrorKind, GatewayError};
use sluice_store::{BeginExecution, Store, ToolInvocation};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Caller {
    pub tenant: String,
    pub user: String,
    pub role: String,
    pub session: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolView {
    /// `server__tool`, as exposed to clients.
    pub name: String,
    pub server: String,
    pub tool: String,
    pub risk: ToolRisk,
    pub fingerprint: String,
    /// False while a changed schema awaits operator acceptance.
    pub pinned: bool,
    pub definition: Value,
}

struct Conn {
    client: Client,
    tools: Vec<(Value, String, bool)>,
}
type Slot = Arc<tokio::sync::Mutex<Option<Arc<Conn>>>>;

pub struct ToolGate {
    store: Store,
    clock: Arc<dyn Clock>,
    slots: Mutex<HashMap<String, (String, Slot)>>,
}

fn denied(m: impl Into<String>) -> GatewayError {
    GatewayError::new(ErrorKind::ToolDenied, m)
}

impl ToolGate {
    pub fn new(store: Store, clock: Arc<dyn Clock>) -> Self {
        Self { store, clock, slots: Default::default() }
    }

    pub fn risk(s: &McpServer, tool: &str) -> ToolRisk {
        s.risk.get(tool).copied().unwrap_or(ToolRisk::Sensitive)
    }

    fn server_visible(s: &McpServer, c: &Caller) -> bool {
        let ok = |l: &[String], v: &str| l.is_empty() || l.iter().any(|x| x == v);
        s.enabled && ok(&s.tenants, &c.tenant) && ok(&s.users, &c.user) && ok(&s.roles, &c.role)
    }
    fn tool_allowed(cfg: &Mcp, s: &McpServer, tool: &str) -> bool {
        let m = |l: &[String]| l.iter().any(|g| glob_match(g, tool));
        !m(&s.deny_tools) && (m(&s.allow_tools) || (s.allow_tools.is_empty() && cfg.default_policy == McpDefault::Allow))
    }

    async fn conn(&self, cfg: &Mcp, name: &str, s: &McpServer) -> Result<Arc<Conn>, GatewayError> {
        // A changed server definition gets a fresh process.
        let def = canonical_hash(&serde_json::to_value(s).unwrap_or_default());
        let slot = {
            let mut g = self.slots.lock().unwrap_or_else(|p| p.into_inner());
            let e = g.entry(name.to_string()).or_insert_with(|| (def.clone(), Default::default()));
            if e.0 != def {
                *e = (def, Default::default());
            }
            e.1.clone()
        };
        let mut g = slot.lock().await;
        if let Some(c) = g.as_ref().filter(|c| c.client.alive()) {
            return Ok(c.clone());
        }
        let up = |e: McpError| GatewayError::new(ErrorKind::UpstreamError, format!("MCP server {name:?}: {e}"));
        let broker = match &cfg.broker_path {
            Some(p) => PathBuf::from(p),
            None => std::env::current_exe().map_err(|e| GatewayError::internal(e.to_string()))?,
        };
        let client = Client::connect(s, broker, |k| std::env::var(k).ok()).await.map_err(up)?;
        let listed = client.list_tools(Duration::from_millis(s.timeout_ms)).await.map_err(up)?;
        let mut tools = vec![];
        for t in listed {
            let Some(tool) = t["name"].as_str().filter(|n| !n.is_empty() && n.len() <= 128).map(String::from) else { continue };
            let fp = fingerprint(&t);
            let pinned = self.store.observe_tool(name.into(), tool.clone(), fp.clone(), t.clone(), self.clock.now_ms()).await?;
            if !pinned {
                tracing::warn!(server = name, tool, "MCP tool schema changed; blocked until accepted");
            }
            tools.push((t, fp, pinned));
        }
        let c = Arc::new(Conn { client, tools });
        *g = Some(c.clone());
        Ok(c)
    }

    /// Drops a live connection so the next use reconnects and re-reads schemas.
    pub fn disconnect(&self, name: &str) {
        self.slots.lock().unwrap_or_else(|p| p.into_inner()).remove(name);
    }

    /// Tools this caller may see. Unreachable servers are skipped.
    pub async fn list(&self, cfg: &Mcp, c: &Caller) -> Vec<ToolView> {
        let mut out = vec![];
        for (name, s) in cfg.servers.iter().filter(|(_, s)| cfg.enabled && Self::server_visible(s, c)) {
            match self.conn(cfg, name, s).await {
                Ok(conn) => out.extend(Self::views(name, s, &conn).filter(|v| Self::tool_allowed(cfg, s, &v.tool))),
                Err(e) => tracing::warn!(server = name.as_str(), error = %e, "MCP server skipped"),
            }
        }
        out
    }

    fn views<'a>(name: &'a str, s: &'a McpServer, c: &'a Conn) -> impl Iterator<Item = ToolView> + 'a {
        c.tools.iter().map(move |(d, fp, pinned)| {
            let tool = d["name"].as_str().unwrap_or_default().to_string();
            ToolView {
                name: format!("{name}__{tool}"),
                server: name.into(),
                risk: Self::risk(s, &tool),
                tool,
                fingerprint: fp.clone(),
                pinned: *pinned,
                definition: d.clone(),
            }
        })
    }

    /// Operator view of one server, including tools policy hides.
    pub async fn inspect(&self, cfg: &Mcp, name: &str) -> Result<Value, GatewayError> {
        let s = cfg.servers.get(name).ok_or_else(|| GatewayError::not_found(format!("MCP server {name:?}")))?;
        let conn = self.conn(cfg, name, s).await?;
        let tools: Vec<Value> = Self::views(name, s, &conn)
            .map(|v| {
                let allowed = Self::tool_allowed(cfg, s, &v.tool);
                let mut j = serde_json::to_value(v).unwrap_or_default();
                j["allowed"] = json!(allowed);
                j
            })
            .collect();
        Ok(json!({"name": name, "protocol": conn.client.protocol(), "transport": s.transport, "tools": tools}))
    }

    /// Executes one tool call if policy permits, returning the MCP result.
    pub async fn call(&self, cfg: &Mcp, c: &Caller, name: &str, args: Value, idempotency: Option<String>) -> Result<Value, GatewayError> {
        let unknown = || denied(format!("tool {name:?} is not available"));
        let (server, tool) = name.split_once("__").ok_or_else(unknown)?;
        let s = cfg.servers.get(server).filter(|s| cfg.enabled && Self::server_visible(s, c)).ok_or_else(unknown)?;
        if !Self::tool_allowed(cfg, s, tool) {
            return Err(unknown());
        }
        if !args.is_object() {
            return Err(GatewayError::invalid("tool arguments must be a JSON object"));
        }
        let conn = self.conn(cfg, server, s).await?;
        let (def, fp, pinned) = conn.tools.iter().find(|(d, ..)| d["name"] == tool).ok_or_else(unknown)?;
        if !pinned {
            return Err(denied(format!("the schema of {name:?} changed since it was accepted; an operator must review it")));
        }
        validate(&def["inputSchema"], &args).map_err(|e| GatewayError::invalid(format!("arguments for {name:?} are invalid: {e}")))?;
        let risk = Self::risk(s, tool);
        let inv = ToolInvocation {
            tenant: c.tenant.clone(),
            user: c.user.clone(),
            session: c.session.clone(),
            tool: name.into(),
            args_hash: canonical_hash(&args),
            fingerprint: fp.clone(),
        };
        let now = self.clock.now_ms();
        let mut approval = None;
        if risk >= ToolRisk::Sensitive && cfg.require_destructive_approval {
            approval = self.store.consume_approval(inv.clone(), now).await?;
            if approval.is_none() {
                let ttl = cfg.approval_ttl_seconds as i64 * 1000;
                let id = self.store.request_approval(inv, args, risk, ttl, now).await?;
                return Err(GatewayError::new(
                    ErrorKind::ApprovalRequired,
                    format!("{name:?} needs approval; ask an operator to approve {id}, then retry the identical call"),
                )
                .details(json!({"approval_id": id, "risk": risk, "expires_at": now + ttl})));
            }
        }
        let exec = match self.store.begin_execution(inv, approval, idempotency, now).await? {
            BeginExecution::Started(id) => id,
            BeginExecution::Replay { state, result: Some(r) } if state == "succeeded" => {
                return Ok(serde_json::from_str(&r).unwrap_or(Value::Null));
            }
            BeginExecution::Replay { state, .. } => {
                return Err(GatewayError::new(
                    ErrorKind::Conflict,
                    format!("this idempotency key already ran with outcome {state:?}; it will not run again"),
                ));
            }
        };
        let mut guard = ExecGuard { store: self.store.clone(), clock: self.clock.clone(), id: Some(exec) };
        let r = conn.client.request("tools/call", json!({"name": tool, "arguments": args}), Duration::from_millis(s.timeout_ms)).await;
        let (state, out) = match r {
            Ok(v) => check_result(def, v, s.max_result_bytes).map_or_else(|e| ("failed", Err(e)), |v| ("succeeded", Ok(v))),
            Err(McpError::Uncertain(m)) => (
                "uncertain",
                Err(GatewayError::new(ErrorKind::UpstreamTimeout, format!("{name:?} may or may not have run ({m}); it was not retried"))
                    .details(json!({"outcome":"uncertain"}))),
            ),
            Err(e) => ("failed", Err(GatewayError::new(ErrorKind::UpstreamError, e.to_string()))),
        };
        guard.finish(state, out.as_ref().ok().map(|v: &Value| v.to_string())).await;
        out
    }
}

/// Marks an execution uncertain if its caller disappears mid-call.
struct ExecGuard {
    store: Store,
    clock: Arc<dyn Clock>,
    id: Option<String>,
}
impl ExecGuard {
    async fn finish(&mut self, state: &'static str, result: Option<String>) {
        if let Some(id) = self.id.take()
            && let Err(e) = self.store.finish_execution(id, state, result, self.clock.now_ms()).await
        {
            tracing::error!(error = %e, "tool execution outcome was not recorded");
        }
    }
}
impl Drop for ExecGuard {
    fn drop(&mut self) {
        if let (Some(id), Ok(rt)) = (self.id.take(), tokio::runtime::Handle::try_current()) {
            let (s, now) = (self.store.clone(), self.clock.now_ms());
            rt.spawn(async move { s.finish_execution(id, "uncertain", None, now).await });
        }
    }
}

fn check_result(def: &Value, v: Value, max: usize) -> Result<Value, GatewayError> {
    let bad = |m: String| GatewayError::new(ErrorKind::UpstreamError, m);
    if v["resultType"] == "input_required" {
        return Err(bad("the tool asked for interactive input, which the gateway does not support".into()));
    }
    let size = v.to_string().len();
    if size > max {
        return Err(bad(format!("tool result of {size} bytes exceeds the {max} byte limit")));
    }
    if !v["content"].is_array() {
        return Err(bad("tool result has no content".into()));
    }
    if let Some(schema) = def.get("outputSchema").filter(|s| s.is_object())
        && v["isError"] != true
    {
        validate(schema, &v["structuredContent"]).map_err(|e| bad(format!("tool result does not match its output schema: {e}")))?;
    }
    Ok(v)
}
