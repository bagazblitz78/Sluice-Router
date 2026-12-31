//! HTTP transport for one configured provider.

use crate::adapter::{Adapter, Embeddings, Listed, Target, adapter_with};
use crate::classify::{from_status, from_transport, sanitize};
use crate::wire::Decoder;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use sluice_config::Provider as Cfg;
use sluice_core::sse::{Frame, FrameDecoder};
use sluice_core::{ChatRequest, ChatResponse, FailureClass, ProviderFailure, Secret, StreamEvent};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};

const MAX_RESPONSE: usize = 32 << 20;
const MAX_FRAME: usize = 8 << 20;

pub struct Provider {
    pub name: String,
    pub cfg: Cfg,
    pub adapter: Arc<dyn Adapter>,
    pub permits: Arc<Semaphore>,
    http: reqwest::Client,
    keys: Vec<Secret>,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Provider({})", self.name)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

impl Provider {
    /// `env` resolves credential variable names; it is injected for tests.
    pub fn new(name: &str, cfg: &Cfg, insecure_tls: bool, env: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let adapter = adapter_with(cfg.r#type, &cfg.forward_params);
        let mut h = HeaderMap::new();
        for (k, v) in adapter.static_headers() {
            h.insert(*k, HeaderValue::from_static(v));
        }
        for (k, v) in &cfg.headers {
            let k = HeaderName::from_bytes(k.as_bytes()).map_err(|_| format!("invalid header name {k:?}"))?;
            h.insert(k, HeaderValue::from_str(v).map_err(|_| "invalid header value".to_string())?);
        }
        let mut b = reqwest::Client::builder()
            .default_headers(h)
            .user_agent(concat!("sluice/", env!("CARGO_PKG_VERSION")))
            // A redirect could carry credentials to another host.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_millis(cfg.connect_timeout_ms))
            .pool_max_idle_per_host(cfg.max_idle_connections)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .tcp_nodelay(true)
            .no_proxy();
        if cfg.http2_prior_knowledge {
            b = b.http2_prior_knowledge();
        }
        if insecure_tls {
            b = b.danger_accept_invalid_certs(true);
        }
        if let Some(p) = &cfg.ca_cert_path {
            let pem = std::fs::read(p).map_err(|e| format!("cannot read ca_cert_path: {e}"))?;
            b = b.tls_certs_merge(reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| e.to_string())?);
        }
        if let Some(p) = &cfg.proxy_url {
            b = b.proxy(reqwest::Proxy::all(p).map_err(|e| e.to_string())?);
        }
        let keys =
            cfg.api_key_env.iter().chain(&cfg.api_key_envs).filter_map(|k| env(k)).filter(|v| !v.is_empty()).map(Secret::new).collect();
        Ok(Self {
            name: name.into(),
            cfg: cfg.clone(),
            adapter,
            permits: Arc::new(Semaphore::new(cfg.max_concurrency)),
            http: b.build().map_err(|e| e.to_string())?,
            keys,
        })
    }

    /// Number of usable credentials; a keyless provider has one empty slot.
    pub fn credentials(&self) -> usize {
        self.keys.len().max(1)
    }
    pub fn missing_credential(&self) -> bool {
        self.keys.is_empty() && !self.cfg.api_key_optional && (self.cfg.api_key_env.is_some() || !self.cfg.api_key_envs.is_empty())
    }

    fn request(&self, m: reqwest::Method, path: &str, cred: usize) -> reqwest::RequestBuilder {
        let r = self.http.request(m, format!("{}{path}", self.cfg.base_url.trim_end_matches('/')));
        match self.keys.get(cred) {
            Some(k) => {
                let (name, value) = self.adapter.auth_header(k.expose());
                match HeaderValue::from_str(&value) {
                    Ok(mut v) => {
                        v.set_sensitive(true);
                        r.header(name, v)
                    }
                    Err(_) => r,
                }
            }
            None => r,
        }
    }

    async fn send(&self, r: reqwest::RequestBuilder, deadline: Instant) -> Result<reqwest::Response, ProviderFailure> {
        let resp = timeout_at(deadline, r.send())
            .await
            .map_err(|_| ProviderFailure::new(FailureClass::Timeout, "no response before the deadline", true))?
            .map_err(|e| from_transport(&e))?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
        let body = read_body(resp, deadline, 64 << 10).await.unwrap_or_default();
        Err(from_status(status, &headers, &body, now_ms()))
    }

    async fn json(&self, r: reqwest::RequestBuilder, deadline: Instant) -> Result<Value, ProviderFailure> {
        let resp = self.send(r, deadline).await?;
        let body = read_body(resp, deadline, MAX_RESPONSE).await?;
        serde_json::from_slice(&body)
            .map_err(|e| ProviderFailure::new(FailureClass::Malformed, format!("invalid JSON response: {e}"), true))
    }

    pub async fn complete(&self, cred: usize, r: &ChatRequest, t: &Target<'_>, deadline: Instant) -> Result<ChatResponse, ProviderFailure> {
        let c = self.adapter.chat(r, t, false);
        let v = self.json(self.request(reqwest::Method::POST, &c.path, cred).json(&c.body), deadline).await?;
        self.adapter.parse(&v).map_err(|m| ProviderFailure::new(FailureClass::Malformed, sanitize(&m), true))
    }

    pub async fn stream(&self, cred: usize, r: &ChatRequest, t: &Target<'_>, deadline: Instant) -> Result<UpstreamStream, ProviderFailure> {
        let c = self.adapter.chat(r, t, true);
        let first = deadline.min(Instant::now() + Duration::from_millis(self.cfg.ttft_timeout_ms));
        let resp = self.send(self.request(reqwest::Method::POST, &c.path, cred).json(&c.body), first).await?;
        Ok(UpstreamStream {
            body: Box::pin(resp.bytes_stream()),
            frames: FrameDecoder::new(self.adapter.framing(), MAX_FRAME),
            decoder: self.adapter.decoder(),
            queue: VecDeque::new(),
            ended: false,
            content_seen: false,
            first_by: first,
            idle: Duration::from_millis(self.cfg.idle_timeout_ms),
            deadline,
        })
    }

    pub async fn embed(
        &self,
        cred: usize,
        model: &str,
        inputs: &[String],
        dims: Option<u64>,
        deadline: Instant,
    ) -> Result<Embeddings, ProviderFailure> {
        let c = self
            .adapter
            .embed(model, inputs, dims)
            .ok_or_else(|| ProviderFailure::new(FailureClass::UnsupportedCapability, "provider has no embeddings endpoint", false))?;
        let v = self.json(self.request(reqwest::Method::POST, &c.path, cred).json(&c.body), deadline).await?;
        self.adapter.parse_embed(&v).map_err(|m| ProviderFailure::new(FailureClass::Malformed, sanitize(&m), true))
    }

    /// Lists models. Doubles as a free health and credential check.
    pub async fn list_models(&self, deadline: Instant) -> Result<Vec<Listed>, ProviderFailure> {
        if self.missing_credential() {
            return Err(ProviderFailure::new(FailureClass::MissingCredential, "credential environment variable is not set", false));
        }
        let v = self.json(self.request(reqwest::Method::GET, self.adapter.models_path(), 0), deadline).await?;
        let mut l = self.adapter.parse_models(&v);
        l.retain(|m| !m.id.is_empty() && m.id.len() <= 256 && !m.id.contains('*') && !m.id.chars().any(char::is_control));
        l.truncate(5000);
        Ok(l)
    }
}

async fn read_body(resp: reqwest::Response, deadline: Instant, max: usize) -> Result<Vec<u8>, ProviderFailure> {
    let mut s = resp.bytes_stream();
    let mut out = Vec::new();
    loop {
        match timeout_at(deadline, s.next()).await {
            Err(_) => return Err(ProviderFailure::new(FailureClass::Timeout, "response body timed out", true)),
            Ok(None) => return Ok(out),
            Ok(Some(Err(e))) => return Err(from_transport(&e)),
            Ok(Some(Ok(b))) => {
                if out.len() + b.len() > max {
                    return Err(ProviderFailure::new(FailureClass::Malformed, "response is too large", true));
                }
                out.extend_from_slice(&b);
            }
        }
    }
}

type ByteStream = futures_util::stream::BoxStream<'static, Result<bytes::Bytes, reqwest::Error>>;

/// Pull-based event stream. Bytes are read only when events are requested, so
/// a slow consumer applies backpressure to the provider. Dropping it closes
/// the upstream connection.
pub struct UpstreamStream {
    body: ByteStream,
    frames: FrameDecoder,
    decoder: Box<dyn Decoder>,
    queue: VecDeque<StreamEvent>,
    ended: bool,
    content_seen: bool,
    first_by: Instant,
    idle: Duration,
    deadline: Instant,
}

impl UpstreamStream {
    /// Next event, or `None` after a clean end of stream.
    pub async fn next(&mut self) -> Option<Result<StreamEvent, ProviderFailure>> {
        loop {
            if let Some(e) = self.queue.pop_front() {
                self.content_seen |= e.is_content();
                return Some(Ok(e));
            }
            if self.ended {
                return None;
            }
            let limit = if self.content_seen { Instant::now() + self.idle } else { self.first_by }.min(self.deadline);
            let chunk = match timeout_at(limit, self.body.next()).await {
                Ok(c) => c,
                Err(_) => {
                    self.ended = true;
                    let what = if self.content_seen { "stream stalled" } else { "no output before the first-token deadline" };
                    return Some(Err(ProviderFailure::new(FailureClass::Timeout, what, true)));
                }
            };
            let mut frames: Vec<Frame> = vec![];
            let fed = match chunk {
                Some(Ok(b)) => self.frames.feed(&b, &mut frames),
                Some(Err(e)) => {
                    self.ended = true;
                    let mut f = from_transport(&e);
                    f.class = FailureClass::Interrupted;
                    return Some(Err(f));
                }
                None => {
                    self.ended = true;
                    self.frames.finish(&mut frames)
                }
            };
            let mut events = vec![];
            let mut err = fed.map_err(|e| e.to_string()).err();
            for f in &frames {
                if let Err(e) = self.decoder.frame(f, &mut events) {
                    err = Some(e);
                    break;
                }
            }
            self.queue.extend(events);
            if let Some(m) = err {
                self.ended = true;
                self.queue.clear();
                return Some(Err(ProviderFailure::new(FailureClass::Malformed, sanitize(&m), true)));
            }
            if self.ended && !self.decoder.finished() {
                self.queue.clear();
                return Some(Err(ProviderFailure::new(FailureClass::Interrupted, "stream ended before completion", true)));
            }
        }
    }
}
