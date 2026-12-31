//! MCP client. Speaks the stateless 2026-07-28 protocol and falls back to the
//! `initialize` handshake for servers from earlier revisions.

use crate::broker::Spec;
use futures_util::StreamExt;
use serde_json::{Value, json};
use sluice_config::McpServer;
use sluice_core::Secret;
use sluice_core::sse::{FrameDecoder, Framing};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

pub const MODERN: &str = "2026-07-28";
pub const LEGACY: &str = "2025-11-25";

#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum McpError {
    /// The request was never delivered.
    #[error("cannot reach MCP server: {0}")]
    Unreachable(String),
    /// Delivered, but the outcome is unknown.
    #[error("MCP request outcome unknown: {0}")]
    Uncertain(String),
    #[error("MCP error {code}: {message}")]
    Rpc { code: i64, message: String },
}

#[derive(Clone, Debug, PartialEq)]
enum Era {
    Modern,
    Legacy { version: String, session: Option<String> },
}

fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientInfo": {"name": "sluice", "version": env!("CARGO_PKG_VERSION")},
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}
fn init_params() -> Value {
    json!({"protocolVersion": LEGACY, "capabilities": {}, "clientInfo": {"name": "sluice", "version": env!("CARGO_PKG_VERSION")}})
}
/// Error codes only a modern server would produce.
fn modern_error(code: i64) -> bool {
    matches!(code, -32022..=-32020)
}
fn rpc_result(v: Value) -> Result<Value, McpError> {
    if let Some(e) = v.get("error") {
        return Err(McpError::Rpc {
            code: e["code"].as_i64().unwrap_or(0),
            message: e["message"].as_str().unwrap_or("unknown").chars().take(300).collect(),
        });
    }
    v.get("result").cloned().ok_or_else(|| McpError::Uncertain("response has neither result nor error".into()))
}

pub struct Client {
    next: AtomicU64,
    era: Era,
    kind: Kind,
}
enum Kind {
    Stdio(Stdio_),
    Http { http: reqwest::Client, url: String, bearer: Option<Secret>, max: usize },
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;
struct Stdio_ {
    tx: mpsc::Sender<String>,
    pending: Pending,
    alive: Arc<AtomicBool>,
    _child: tokio::process::Child,
}

/// Forgets a request whose caller went away and tells the server to stop.
struct PendingGuard<'a> {
    s: &'a Stdio_,
    id: u64,
}
impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.s.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.id).is_some() {
            let n =
                json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":self.id,"reason":"cancelled by gateway"}});
            let _ = self.s.tx.try_send(n.to_string());
        }
    }
}

impl Client {
    /// `broker` is the executable providing the `tool-broker` entry point.
    pub async fn connect(cfg: &McpServer, broker: PathBuf, env: impl Fn(&str) -> Option<String>) -> Result<Self, McpError> {
        let wait = Duration::from_millis(cfg.timeout_ms);
        let kind = match cfg.transport {
            sluice_config::McpTransport::Stdio => Kind::Stdio(spawn(cfg, broker, &env).await?),
            sluice_config::McpTransport::StreamableHttp => Kind::Http {
                http: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(Duration::from_secs(5))
                    .no_proxy()
                    .build()
                    .map_err(|e| McpError::Unreachable(e.to_string()))?,
                url: cfg.url.clone().unwrap_or_default(),
                bearer: cfg.bearer_env.as_deref().and_then(&env).map(Secret::new),
                max: cfg.max_result_bytes + 65_536,
            },
        };
        let mut c = Self { next: AtomicU64::new(1), era: Era::Modern, kind };
        // Any unrecognized failure of the modern probe means an older server.
        match c.request("server/discover", json!({}), wait.min(Duration::from_secs(10))).await {
            Ok(v) if v["supportedVersions"].as_array().is_some_and(|a| a.iter().any(|x| x == MODERN)) => return Ok(c),
            Err(McpError::Rpc { code, message }) if modern_error(code) => return Err(McpError::Rpc { code, message }),
            Err(e @ McpError::Unreachable(_)) => return Err(e),
            _ => {}
        }
        c.era = Era::Legacy { version: LEGACY.into(), session: None };
        let (r, session) = c.exchange("initialize", init_params(), wait).await?;
        let version = r["protocolVersion"].as_str().unwrap_or(LEGACY).to_string();
        c.era = Era::Legacy { version, session };
        c.notify("notifications/initialized").await?;
        Ok(c)
    }

    pub fn alive(&self) -> bool {
        match &self.kind {
            Kind::Stdio(s) => s.alive.load(Ordering::Acquire),
            Kind::Http { .. } => true,
        }
    }
    pub fn protocol(&self) -> &str {
        match &self.era {
            Era::Modern => MODERN,
            Era::Legacy { version, .. } => version,
        }
    }

    pub async fn request(&self, method: &str, params: Value, wait: Duration) -> Result<Value, McpError> {
        Ok(self.exchange(method, params, wait).await?.0)
    }

    pub async fn list_tools(&self, wait: Duration) -> Result<Vec<Value>, McpError> {
        let (mut out, mut cursor) = (vec![], None::<Value>);
        for _ in 0..50 {
            let p = cursor.take().map_or(json!({}), |c| json!({ "cursor": c }));
            let r = self.request("tools/list", p, wait).await?;
            out.extend(r["tools"].as_array().cloned().unwrap_or_default());
            match r.get("nextCursor").filter(|c| c.is_string()) {
                Some(c) if out.len() < 1000 => cursor = Some(c.clone()),
                _ => break,
            }
        }
        Ok(out)
    }

    async fn exchange(&self, method: &str, mut params: Value, wait: Duration) -> Result<(Value, Option<String>), McpError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        if self.era == Era::Modern {
            params["_meta"] = meta();
        }
        let name = params["name"].as_str().map(String::from);
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        match &self.kind {
            Kind::Stdio(s) => {
                let (tx, rx) = oneshot::channel();
                s.pending.lock().unwrap_or_else(|p| p.into_inner()).insert(id, tx);
                let _guard = PendingGuard { s, id };
                if !s.alive.load(Ordering::Acquire) || s.tx.send(msg.to_string()).await.is_err() {
                    return Err(McpError::Unreachable("tool process is not running".into()));
                }
                match tokio::time::timeout(wait, rx).await {
                    Ok(Ok(v)) => Ok((rpc_result(v)?, None)),
                    Ok(Err(_)) => Err(McpError::Uncertain("tool process exited".into())),
                    Err(_) => Err(McpError::Uncertain("timed out".into())),
                }
            }
            Kind::Http { max, .. } => {
                let go = async {
                    let resp = self.post(method, name.as_deref(), &msg).await?;
                    let session = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(String::from);
                    let status = resp.status();
                    let sse = resp
                        .headers()
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|c| c.starts_with("text/event-stream"));
                    let v = read_reply(resp, id, sse, *max).await?;
                    if !status.is_success() && v.get("error").is_none() {
                        return Err(McpError::Rpc { code: status.as_u16() as i64, message: format!("HTTP {status}") });
                    }
                    Ok((rpc_result(v)?, session))
                };
                tokio::time::timeout(wait, go).await.map_err(|_| McpError::Uncertain("timed out".into()))?
            }
        }
    }

    async fn post(&self, method: &str, name: Option<&str>, msg: &Value) -> Result<reqwest::Response, McpError> {
        let Kind::Http { http, url, bearer, .. } = &self.kind else { return Err(McpError::Unreachable("not an HTTP server".into())) };
        let mut r = http.post(url).header("accept", "application/json, text/event-stream").header("mcp-protocol-version", self.protocol());
        match &self.era {
            Era::Modern => {
                r = r.header("mcp-method", method);
                if let Some(n) = name.filter(|_| method == "tools/call") {
                    r = r.header("mcp-name", n);
                }
            }
            Era::Legacy { session: Some(s), .. } => r = r.header("mcp-session-id", s),
            Era::Legacy { .. } => {}
        }
        if let Some(b) = bearer {
            r = r.bearer_auth(b.expose());
        }
        r.json(msg).send().await.map_err(|e| {
            if e.is_connect() { McpError::Unreachable("connection failed".into()) } else { McpError::Uncertain("connection lost".into()) }
        })
    }

    async fn notify(&self, method: &str) -> Result<(), McpError> {
        let msg = json!({"jsonrpc":"2.0","method":method});
        match &self.kind {
            Kind::Stdio(s) => s.tx.send(msg.to_string()).await.map_err(|_| McpError::Unreachable("tool process is not running".into())),
            Kind::Http { .. } => self.post(method, None, &msg).await.map(|_| ()),
        }
    }
}

async fn read_reply(resp: reqwest::Response, id: u64, sse: bool, max: usize) -> Result<Value, McpError> {
    let lost = |_| McpError::Uncertain("connection lost".into());
    let mut body = resp.bytes_stream();
    if !sse {
        let mut buf = vec![];
        while let Some(b) = body.next().await {
            buf.extend_from_slice(&b.map_err(lost)?);
            if buf.len() > max {
                return Err(McpError::Uncertain("response is too large".into()));
            }
        }
        return Ok(serde_json::from_slice(&buf).unwrap_or(Value::Null));
    }
    let mut d = FrameDecoder::new(Framing::Sse, max);
    let mut total = 0;
    while let Some(b) = body.next().await {
        let b = b.map_err(lost)?;
        total += b.len();
        let mut frames = vec![];
        if total > max || d.feed(&b, &mut frames).is_err() {
            return Err(McpError::Uncertain("response is too large or malformed".into()));
        }
        for f in frames {
            if let Ok(v) = serde_json::from_str::<Value>(&f.data)
                && v["id"] == id
                && v.get("method").is_none()
            {
                return Ok(v);
            }
        }
    }
    Err(McpError::Uncertain("stream ended without a response".into()))
}

async fn spawn(cfg: &McpServer, broker: PathBuf, env: &impl Fn(&str) -> Option<String>) -> Result<Stdio_, McpError> {
    let fail = |e: std::io::Error| McpError::Unreachable(format!("cannot start tool broker: {e}"));
    let max_line = cfg.max_result_bytes + 65_536;
    let spec = Spec {
        command: cfg.command.clone(),
        // Only variables the operator listed for this server are passed on.
        env: cfg.env_from.iter().filter_map(|k| Some((k.clone(), env(k)?))).collect(),
        sandbox: cfg.sandbox.clone(),
        max_line,
    };
    let mut child = tokio::process::Command::new(broker)
        .arg("tool-broker")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(fail)?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(McpError::Unreachable("tool broker has no pipes".into()));
    };
    let spec = serde_json::to_string(&spec).map_err(|e| McpError::Unreachable(e.to_string()))?;
    stdin.write_all(format!("{spec}\n").as_bytes()).await.map_err(fail)?;

    let (tx, mut rx) = mpsc::channel::<String>(64);
    let pending: Pending = Default::default();
    let alive = Arc::new(AtomicBool::new(true));
    tokio::spawn(async move {
        while let Some(mut l) = rx.recv().await {
            l.push('\n');
            if stdin.write_all(l.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let (p, a, replies) = (pending.clone(), alive.clone(), tx.downgrade());
    tokio::spawn(async move {
        let mut r = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            match (&mut r).take(max_line as u64 + 1).read_until(b'\n', &mut line).await {
                Ok(n) if n > 0 && n <= max_line => {}
                _ => break,
            }
            let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
            if v.get("method").is_some() {
                // Servers may ping; no other server-to-client request is offered.
                if let (Some(id), Some(tx)) = (v.get("id"), replies.upgrade()) {
                    let m = if v["method"] == "ping" {
                        json!({"jsonrpc":"2.0","id":id,"result":{}})
                    } else {
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"method not supported"}})
                    };
                    let _ = tx.try_send(m.to_string());
                }
                continue;
            }
            if let Some(tx) = v["id"].as_u64().and_then(|id| p.lock().unwrap_or_else(|p| p.into_inner()).remove(&id)) {
                let _ = tx.send(v);
            }
        }
        a.store(false, Ordering::Release);
        p.lock().unwrap_or_else(|p| p.into_inner()).clear();
    });
    Ok(Stdio_ { tx, pending, alive, _child: child })
}
