//! In-process OpenAI-compatible upstream with scripted faults.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What the mock does with a request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "fault", rename_all = "snake_case")]
pub enum Fault {
    None,
    Status {
        code: u16,
        message: String,
        retry_after: Option<String>,
    },
    /// Delay before the first byte.
    SlowFirstToken {
        ms: u64,
    },
    /// Delay between tokens.
    SlowTokens {
        ms: u64,
    },
    /// Accept the request, then close without answering.
    Disconnect,
    /// End the stream after this many tokens without a finish reason.
    Interrupt {
        after: usize,
    },
    /// Emit half a JSON chunk mid-stream (or as the whole unary body).
    TruncatedJson,
    /// Emit a tool call whose arguments are not valid JSON.
    InvalidToolCall,
    MissingUsage,
    DuplicateFinish,
    /// Reply with exactly this text.
    Text {
        text: String,
    },
    ToolCall {
        name: String,
        arguments: String,
    },
    /// Never produce a token, but keep the connection open.
    Hang,
}

#[derive(Default)]
struct Inner {
    /// One-shot faults consumed in order, per model.
    script: HashMap<String, VecDeque<Fault>>,
    /// Behaviour once a script is empty.
    default: HashMap<String, Fault>,
    requests: Vec<Value>,
}

#[derive(Clone)]
pub struct Mock {
    pub url: String,
    inner: Arc<Mutex<Inner>>,
    pub hits: Arc<AtomicUsize>,
    /// Streams currently open; proves cancellation reached the upstream.
    pub open: Arc<AtomicUsize>,
    tokens: usize,
    record: bool,
}

struct OpenGuard(Arc<AtomicUsize>);
impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Mock {
    pub async fn start() -> std::io::Result<Self> {
        Self::with("127.0.0.1:0", 5, true).await
    }

    /// `tokens` per reply. Disable `record` for load tests.
    pub async fn with(addr: &str, tokens: usize, record: bool) -> std::io::Result<Self> {
        let l = tokio::net::TcpListener::bind(addr).await?;
        let m = Self {
            url: format!("http://{}/v1", l.local_addr()?),
            inner: Default::default(),
            hits: Default::default(),
            open: Default::default(),
            tokens,
            record,
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(chat))
            .route("/v1/embeddings", post(embed))
            .route("/v1/models", get(models))
            .layer(axum::extract::DefaultBodyLimit::max(64 << 20))
            .with_state(m.clone());
        // Without this, small stream writes wait 40 ms for delayed ACKs.
        let l = axum::serve::ListenerExt::tap_io(l, |s| {
            let _ = s.set_nodelay(true);
        });
        tokio::spawn(async move { axum::serve(l, app).await });
        Ok(m)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
    /// Queues faults for the next requests to `model`.
    pub fn script(&self, model: &str, faults: impl IntoIterator<Item = Fault>) {
        self.lock().script.entry(model.into()).or_default().extend(faults);
    }
    /// Sets the behaviour of `model` until changed.
    pub fn set(&self, model: &str, f: Fault) {
        self.lock().default.insert(model.into(), f);
    }
    pub fn requests(&self) -> Vec<Value> {
        self.lock().requests.clone()
    }
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
    fn next(&self, model: &str) -> Fault {
        let mut g = self.lock();
        g.script.get_mut(model).and_then(|q| q.pop_front()).or_else(|| g.default.get(model).cloned()).unwrap_or(Fault::None)
    }
}

async fn models(State(_): State<Mock>) -> Json<Value> {
    Json(json!({"object":"list","data":[
        {"id":"good","object":"model"},{"id":"backup","object":"model"},{"id":"vendor/x-free","object":"model","context_length":64000}
    ]}))
}

async fn embed(State(m): State<Mock>, Json(b): Json<Value>) -> Json<Value> {
    m.hits.fetch_add(1, Ordering::SeqCst);
    let n = b["input"].as_array().map_or(1, |a| a.len());
    let data: Vec<Value> = (0..n).map(|i| json!({"index":i,"embedding":[i, 0.5]})).collect();
    Json(json!({"data":data,"usage":{"prompt_tokens":n * 2,"completion_tokens":0,"total_tokens":n * 2}}))
}

fn error(code: u16, message: &str, retry_after: Option<&str>) -> Response {
    let mut r = (StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY), Json(json!({"error":{"message":message}}))).into_response();
    if let Some(v) = retry_after.and_then(|v| v.parse().ok()) {
        r.headers_mut().insert(header::RETRY_AFTER, v);
    }
    r
}

/// Aborts the connection without a response.
fn disconnect() -> Response {
    let s = futures_util::stream::once(async { Err::<bytes::Bytes, _>(std::io::Error::other("mock disconnect")) });
    (StatusCode::OK, Body::from_stream(s)).into_response()
}

async fn chat(State(m): State<Mock>, _h: HeaderMap, Json(b): Json<Value>) -> Response {
    m.hits.fetch_add(1, Ordering::SeqCst);
    let model = b["model"].as_str().unwrap_or_default().to_string();
    if m.record {
        m.lock().requests.push(b.clone());
    }
    let fault = m.next(&model);
    let stream = b["stream"] == true;
    match &fault {
        Fault::Status { code, message, retry_after } => return error(*code, message, retry_after.as_deref()),
        Fault::Disconnect => return disconnect(),
        Fault::SlowFirstToken { ms } => tokio::time::sleep(Duration::from_millis(*ms)).await,
        Fault::Hang if !stream => std::future::pending::<()>().await,
        _ => {}
    }
    let max = b["max_tokens"].as_u64().unwrap_or(u64::MAX) as usize;
    let words: Vec<String> = match &fault {
        Fault::Text { text } => vec![text.clone()],
        _ => (0..m.tokens.min(max)).map(|i| if i == 0 { format!("{model}:") } else { format!(" t{i}") }).collect(),
    };
    let usage = json!({"prompt_tokens":10,"completion_tokens":words.len(),"total_tokens":10 + words.len()});
    let call = match &fault {
        Fault::InvalidToolCall => Some(("f".to_string(), "{\"a\": ".to_string())),
        Fault::ToolCall { name, arguments } => Some((name.clone(), arguments.clone())),
        _ => None,
    };
    if !stream {
        if fault == Fault::TruncatedJson {
            return ([(header::CONTENT_TYPE, "application/json")], "{\"choices\":[{\"mess").into_response();
        }
        let msg = match &call {
            Some((n, a)) => {
                json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":n,"arguments":a}}]})
            }
            None => json!({"role":"assistant","content":words.concat()}),
        };
        let mut r = json!({"id":"x","object":"chat.completion","created":1,"model":model,"choices":[{"index":0,"message":msg,"finish_reason":if call.is_some() {"tool_calls"} else {"stop"}}],"usage":usage});
        if fault == Fault::MissingUsage {
            r["usage"] = Value::Null;
        }
        return Json(r).into_response();
    }
    let ev = |d: Value, f: Value| {
        format!(
            "data: {}\n\n",
            json!({"id":"x","object":"chat.completion.chunk","created":1,"model":model,"choices":[{"index":0,"delta":d,"finish_reason":f}]})
        )
    };
    let mut chunks: VecDeque<String> = VecDeque::new();
    match &call {
        Some((n, a)) => {
            chunks.push_back(ev(
                json!({"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":n,"arguments":""}}]}),
                Value::Null,
            ));
            chunks.push_back(ev(json!({"tool_calls":[{"index":0,"function":{"arguments":a}}]}), Value::Null));
        }
        None => chunks.extend(words.iter().map(|w| ev(json!({ "content": w }), Value::Null))),
    }
    match &fault {
        Fault::Interrupt { after } => chunks.truncate(*after),
        Fault::TruncatedJson => {
            chunks.truncate(1);
            chunks.push_back("data: {\"choices\":[{\"del\n\n".into());
        }
        Fault::Hang => chunks.clear(),
        _ => {
            let fin = ev(json!({}), json!(if call.is_some() { "tool_calls" } else { "stop" }));
            chunks.push_back(fin.clone());
            if fault == Fault::DuplicateFinish {
                chunks.push_back(fin);
            }
            if fault != Fault::MissingUsage {
                chunks.push_back(format!("data: {}\n\n", json!({"id":"x","choices":[],"usage":usage})));
            }
            chunks.push_back("data: [DONE]\n\n".into());
        }
    }
    let delay = if let Fault::SlowTokens { ms } = fault { ms } else { 0 };
    let hang = fault == Fault::Hang;
    m.open.fetch_add(1, Ordering::SeqCst);
    let guard = OpenGuard(m.open.clone());
    let body = futures_util::stream::unfold((chunks, guard, true), move |(mut c, g, first)| async move {
        if hang {
            std::future::pending::<()>().await;
        }
        let x = c.pop_front()?;
        if delay > 0 && !first {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        Some((Ok::<_, std::convert::Infallible>(x), (c, g, false)))
    });
    ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(body)).into_response()
}
