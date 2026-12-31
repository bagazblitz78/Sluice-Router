#![allow(dead_code)]
//! A real gateway on ephemeral ports in front of mock upstreams.

use serde_json::{Value, json};
use sluice_core::SystemClock;
use sluice_server::{Running, ServeOptions, serve};
use sluice_testkit::Mock;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub struct Gw {
    pub run: Running,
    pub mock: Mock,
    pub api: String,
    pub admin: String,
    pub key: String,
    pub root: String,
    pub http: reqwest::Client,
    pub dir: TempDir,
}

pub struct TempDir(pub PathBuf);
impl TempDir {
    pub fn new() -> Self {
        let p = std::env::temp_dir().join(sluice_core::new_id("sluice-test"));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Two paid models and a free one on the mock provider.
pub const MODELS: &str = r#"
[[models]]
id = "mock/good"
context_window = 100000
max_output_tokens = 4096
pricing = { input = "1.00", output = "2.00" }
capabilities = ["tools", "parallel_tools", "streaming", "json_mode", "json_schema", "vision"]
quality = 0.9
priority = 10
[[models]]
id = "mock/backup"
context_window = 100000
max_output_tokens = 4096
pricing = { input = "1.00", output = "2.00" }
capabilities = ["tools", "streaming", "json_mode", "json_schema"]
quality = 0.8
priority = 5
[[models]]
id = "mock/free"
context_window = 100000
max_output_tokens = 4096
free = true
capabilities = ["streaming"]
quality = 0.5
[aliases.pair]
strategy = "priority"
models = ["mock/good", "mock/backup"]
"#;

pub fn base(dir: &std::path::Path, mock: &str) -> String {
    format!(
        r#"
[server]
listen = "127.0.0.1:0"
admin_listen = "127.0.0.1:0"
metrics_listen = "127.0.0.1:0"
graceful_shutdown_seconds = 2
[storage]
path = "{}/s.db"
synchronous = "normal"
[retry]
initial_backoff_ms = 1
max_backoff_ms = 2
[providers.mock]
type = "openai-compatible"
base_url = "{mock}"
api_key_optional = true
max_concurrency = 512
"#,
        dir.display()
    )
}

impl Gw {
    pub async fn new(extra: &str) -> Self {
        Self::with(extra, |t| t).await
    }
    /// `edit` may rewrite the assembled TOML.
    pub async fn with(extra: &str, edit: impl FnOnce(String) -> String) -> Self {
        let mock = Mock::start().await.unwrap();
        let dir = TempDir::new();
        let text = edit(format!("{}{MODELS}{extra}", base(&dir.0, &mock.url)));
        Self::start(dir, mock, text).await
    }
    pub async fn start(dir: TempDir, mock: Mock, text: String) -> Self {
        let path = dir.0.join("sluice.toml");
        std::fs::write(&path, &text).unwrap();
        let mut o = ServeOptions::load(Some(path), vec![]).unwrap();
        o.clock = Arc::new(SystemClock);
        let run = serve(o).await.unwrap();
        let mk = async |role: &str, tenant: &str| {
            let n = serde_json::from_value(json!({"name": role, "role": role, "tenant": tenant})).unwrap();
            run.app.store.create_key(n, run.app.clock.now_ms()).await.unwrap().1
        };
        let (key, root) = (mk("developer", "default").await, mk("super_admin", "default").await);
        run.app.refresh_auth().await.unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self { api: format!("http://{}", run.api), admin: format!("http://{}/admin/v1", run.admin), key, root, http, run, mock, dir }
    }
    pub async fn key_for(&self, v: Value) -> String {
        let r = self.admin_post("/keys", v).await;
        assert_eq!(r.0, 200, "{}", r.1);
        r.1["secret"].as_str().unwrap().into()
    }
    pub fn post(&self, path: &str, body: &Value) -> reqwest::RequestBuilder {
        self.http.post(format!("{}{path}", self.api)).bearer_auth(&self.key).json(body)
    }
    pub async fn chat(&self, model: &str, extra: Value) -> (u16, Value) {
        let r = self.post("/v1/chat/completions", &body(model, extra)).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap())
    }
    /// Full SSE body of a streaming chat request.
    pub async fn stream(&self, model: &str, extra: Value) -> (u16, String) {
        let mut b = body(model, extra);
        b["stream"] = json!(true);
        let r = self.post("/v1/chat/completions", &b).send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }
    pub async fn admin_get(&self, path: &str) -> Value {
        let r = self.http.get(format!("{}{path}", self.admin)).bearer_auth(&self.root).send().await.unwrap();
        let s = r.status();
        let v: Value = r.json().await.unwrap();
        assert!(s.is_success(), "{path}: {v}");
        v
    }
    pub async fn admin_post(&self, path: &str, b: Value) -> (u16, Value) {
        let r = self.http.post(format!("{}{path}", self.admin)).bearer_auth(&self.root).json(&b).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap())
    }
    /// (settled nano-units, unresolved nano-units, attempts)
    pub async fn ledger(&self) -> (i64, i64, i64) {
        // Settlements are queued; a write goes behind them.
        self.run.app.store.write(|_| Ok(())).await.unwrap();
        let u = self.run.app.store.usage("total", 0, i64::MAX, None).await.unwrap();
        u.first().map_or((0, 0, 0), |u| (u.settled.0, u.unresolved.0, u.attempts))
    }
    /// Waits for background settlement, bounded.
    pub async fn eventually(&self, what: &str, f: impl AsyncFn(&Self) -> bool) {
        for _ in 0..500 {
            if f(self).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never happened: {what}");
    }
    pub async fn idle(&self) {
        self.eventually("requests finish", async |g| g.run.app.live.lock().unwrap().is_empty()).await;
    }
}

pub fn body(model: &str, extra: Value) -> Value {
    let mut b = json!({"model": model, "messages": [{"role": "user", "content": "hello"}]});
    for (k, v) in extra.as_object().into_iter().flatten() {
        b[k] = v.clone();
    }
    b
}
