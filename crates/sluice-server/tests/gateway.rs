mod common;
use common::*;
use serde_json::{Value, json};
use sluice_testkit::Fault;
use std::time::Duration;

// 5 tokens out at 2 micro-units plus 10 in at 1 micro-unit, in nano-units.
const COST: i64 = 20_000;

fn status(code: u16, m: &str) -> Fault {
    Fault::Status { code, message: m.into(), retry_after: None }
}

#[tokio::test(flavor = "multi_thread")]
async fn all_wire_formats_and_headers() {
    let g = Gw::new("").await;
    let r = g.post("/v1/chat/completions", &body("mock/good", json!({}))).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let h = r.headers().clone();
    for k in
        ["x-sluice-request-id", "x-sluice-model", "x-sluice-provider", "x-sluice-cache", "x-sluice-routing-time", "x-sluice-config-version"]
    {
        assert!(h.contains_key(k), "{k}");
    }
    assert_eq!(h["x-sluice-model"], "mock/good");
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "good: t1 t2 t3 t4");
    assert_eq!(v["usage"]["total_tokens"], 15);

    let (s, t) = g.stream("mock/good", json!({"stream_options": {"include_usage": true}})).await;
    assert_eq!(s, 200);
    assert!(
        t.contains("\"content\":\"good:\"")
            && t.contains("\"finish_reason\":\"stop\"")
            && t.contains("\"total_tokens\":15")
            && t.trim_end().ends_with("data: [DONE]"),
        "{t}"
    );

    let b = json!({"model": "mock/good", "max_tokens": 100, "messages": [{"role": "user", "content": "hello"}]});
    let v: Value =
        g.http.post(format!("{}/v1/messages", g.api)).header("x-api-key", &g.key).json(&b).send().await.unwrap().json().await.unwrap();
    assert_eq!((v["type"].as_str(), v["content"][0]["text"].as_str()), (Some("message"), Some("good: t1 t2 t3 t4")), "{v}");
    let mut b2 = b.clone();
    b2["stream"] = json!(true);
    let t = g.post("/v1/messages", &b2).send().await.unwrap().text().await.unwrap();
    assert!(t.starts_with("event: message_start") && t.contains("event: content_block_delta") && t.contains("event: message_stop"), "{t}");

    let mut b = json!({"model": "mock/good", "input": "hello"});
    let v: Value = g.post("/v1/responses", &b).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["status"], "completed", "{v}");
    b["stream"] = json!(true);
    let t = g.post("/v1/responses", &b).send().await.unwrap().text().await.unwrap();
    assert!(t.contains("response.output_text.delta") && t.contains("event: response.completed"), "{t}");

    let v: Value = g.http.get(format!("{}/v1/models", g.api)).bearer_auth(&g.key).send().await.unwrap().json().await.unwrap();
    let ids: Vec<&str> = v["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"sluice-auto") && ids.contains(&"mock/good"));
    let r = g.http.get(format!("{}/v1/models/mock/good", g.api)).bearer_auth(&g.key).send().await.unwrap();
    assert_eq!(r.status(), 200);
    g.idle().await;
    assert_eq!(g.ledger().await, (COST * 6, 0, 6));
}

#[tokio::test(flavor = "multi_thread")]
async fn authentication_and_errors() {
    let g = Gw::new("").await;
    let send = async |k: Option<&str>, b: String| {
        let mut r = g.http.post(format!("{}/v1/chat/completions", g.api)).header("content-type", "application/json").body(b);
        if let Some(k) = k {
            r = r.bearer_auth(k);
        }
        let r = r.send().await.unwrap();
        (r.status().as_u16(), r.json::<Value>().await.unwrap())
    };
    let ok = body("mock/good", json!({})).to_string();
    assert_eq!(send(None, ok.clone()).await.0, 401);
    assert_eq!(send(Some("sk-sluice-0000000000000000-00"), ok.clone()).await.0, 401);
    let mut forged = g.key.clone();
    forged.replace_range(forged.len() - 1.., if forged.ends_with('0') { "1" } else { "0" });
    let (s, v) = send(Some(&forged), ok.clone()).await;
    assert_eq!((s, v["error"]["code"].as_str()), (401, Some("unauthenticated")));
    assert!(v["error"]["request_id"].as_str().unwrap().starts_with("req"));
    let (s, v) = send(Some(&g.key), "{nope".into()).await;
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("invalid_request")));
    let (s, v) = send(Some(&g.key), body("nobody/none", json!({})).to_string()).await;
    assert!((400..500).contains(&s), "{s} {v}");
    // Developers cannot use the management API; it is absent from the API port.
    let r = g.http.get(format!("{}/overview", g.admin)).bearer_auth(&g.key).send().await.unwrap();
    assert_eq!(r.status(), 403);
    let r = g.http.get(format!("{}/admin/v1/overview", g.api)).bearer_auth(&g.root).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(g.mock.hits(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn key_lifecycle_takes_effect_immediately() {
    let mut g = Gw::new("").await;
    let r = g.admin_post("/keys", json!({"name": "t", "role": "developer"})).await.1;
    let (id, secret) = (r["key"]["id"].as_str().unwrap().to_string(), r["secret"].as_str().unwrap().to_string());
    assert!(!g.admin_get("/keys").await.to_string().contains(&secret));
    let root = std::mem::replace(&mut g.key, secret);
    assert_eq!(g.chat("mock/good", json!({})).await.0, 200);
    let r = g.admin_post(&format!("/keys/{id}/rotate"), json!({"grace_seconds": 0})).await.1;
    assert_eq!(g.chat("mock/good", json!({})).await.0, 401);
    let new = r["key"]["id"].as_str().unwrap().to_string();
    g.key = r["secret"].as_str().unwrap().into();
    assert_eq!(g.chat("mock/good", json!({})).await.0, 200);
    assert_eq!(g.admin_post(&format!("/keys/{new}/revoke"), json!({})).await.0, 200);
    assert_eq!(g.chat("mock/good", json!({})).await.0, 401);
    let expired = g.key_for(json!({"role": "developer", "expires_at": 1})).await;
    g.key = expired;
    assert_eq!(g.chat("mock/good", json!({})).await.0, 401);
    g.key = root;
    assert_eq!(g.chat("mock/good", json!({})).await.0, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn failover_before_output_only() {
    let g = Gw::new("").await;
    g.mock.set("good", status(500, "boom"));
    let (s, v) = g.chat("pair", json!({})).await;
    assert_eq!((s, v["choices"][0]["message"]["content"].as_str()), (200, Some("backup: t1 t2 t3 t4")));
    let (s, t) = g.stream("pair", json!({})).await;
    assert!(s == 200 && t.contains("backup:"));

    // Once content was visible, the stream ends in an error, never another model.
    g.run.app.router.health.reset("model:mock/good");
    g.run.app.router.health.reset("provider:mock");
    g.mock.set("good", Fault::Interrupt { after: 2 });
    let before = g.mock.hits();
    // A new conversation, so affinity to the backup model does not apply.
    let (s, t) = g.stream("pair", json!({"messages": [{"role": "user", "content": "another topic"}]})).await;
    assert_eq!(s, 200);
    assert!(
        t.contains("good:")
            && !t.contains("backup")
            && t.contains("stream_interrupted")
            && !t.contains("[DONE]")
            && !t.contains("\"finish_reason\":\"stop\""),
        "{t}"
    );
    assert_eq!(g.mock.hits(), before + 1);
    g.idle().await;
    // The 500 and the interrupted stream may have been billed. The second
    // request went straight to the backup because of session affinity.
    let (settled, unresolved, attempts) = g.ledger().await;
    assert_eq!((settled, attempts), (COST * 2, 4));
    assert!(unresolved > 0);
    assert!(g.run.app.store.verify_counters().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn retries_are_bounded_and_accounted() {
    let g = Gw::new("").await;
    g.mock.set("good", Fault::Disconnect);
    let (s, v) = g.chat("mock/good", json!({})).await;
    assert_eq!(s, 502, "{v}");
    assert_eq!(v["error"]["retryable"], true);
    // Provider max_attempts is 2 even though the gateway allows 3.
    assert_eq!(g.mock.hits(), 2);
    let (settled, unresolved, n) = g.ledger().await;
    assert!(settled == 0 && unresolved > 0 && n == 2);
    // Client errors are not retried and not billed.
    g.run.app.router.health.reset("provider:mock");
    g.run.app.router.health.reset("model:mock/good");
    g.mock.set("good", status(400, "bad field"));
    let (s, _) = g.chat("pair", json!({})).await;
    assert_eq!((s, g.mock.hits()), (400, 3));
    assert_eq!(g.ledger().await.1, unresolved);
}

#[tokio::test(flavor = "multi_thread")]
async fn rate_limited_model_cools_down() {
    let g = Gw::new("").await;
    g.mock.set("good", Fault::Status { code: 429, message: "slow".into(), retry_after: Some("120".into()) });
    let (s, v) = g.chat("pair", json!({})).await;
    assert!(s == 200 && v["choices"][0]["message"]["content"].as_str().unwrap().starts_with("backup"));
    assert_eq!(g.mock.hits(), 2);
    // The paused model is skipped without another probe.
    g.chat("pair", json!({"user": "2"})).await;
    assert_eq!(g.mock.hits(), 3);
    let r = g.post("/v1/chat/completions", &body("mock/good", json!({}))).send().await.unwrap();
    assert_eq!(r.status(), 429);
    let wait: u64 = r.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((100..=120).contains(&wait), "{wait}");
}

#[tokio::test(flavor = "multi_thread")]
async fn breaker_opens_and_disabled_targets_get_nothing() {
    let g = Gw::with("", |t| t.replace("[retry]", "[circuit_breaker]\nfailure_threshold = 2\n[retry]\nmax_attempts = 1")).await;
    g.mock.set("good", status(500, "x"));
    for _ in 0..2 {
        g.chat("mock/good", json!({})).await;
    }
    let hits = g.mock.hits();
    let (s, v) = g.chat("mock/good", json!({})).await;
    assert_eq!((s, g.mock.hits()), (503, hits), "{v}");
    let c = g.admin_get("/circuits").await;
    assert!(c["data"].as_array().unwrap().iter().any(|b| b["key"] == "model:mock/good" && b["state"] == "open"), "{c}");
    for k in ["model:mock/good", "provider:mock"] {
        assert_eq!(g.admin_post("/circuits/reset", json!({ "key": k })).await.0, 200);
    }
    g.mock.set("good", Fault::None);
    assert_eq!(g.chat("mock/good", json!({})).await.0, 200);
    g.admin_post("/providers/mock/disable", json!({})).await;
    let hits = g.mock.hits();
    assert_eq!(g.chat("mock/good", json!({})).await.0, 503);
    assert_eq!(g.chat("sluice-auto", json!({})).await.0, 503);
    assert_eq!(g.mock.hits(), hits);
    g.admin_post("/providers/mock/enable", json!({})).await;
    assert_eq!(g.chat("mock/good", json!({})).await.0, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_requests_cannot_exceed_a_budget() {
    // Each attempt reserves at most ~9 ms-units; the limit admits only a few.
    let g = Gw::with("", |t| format!("[budget]\ndaily_limit = \"0.0100\"\n{t}")).await;
    let b = json!({"max_tokens": 1000, "temperature": 1});
    let rs = futures_util::future::join_all((0..100).map(|_| g.chat("mock/good", b.clone()))).await;
    let ok = rs.iter().filter(|r| r.0 == 200).count() as i64;
    assert!(ok >= 4 && rs.iter().all(|r| r.0 == 200 || r.0 == 402), "{ok}");
    let (settled, unresolved, _) = g.ledger().await;
    assert_eq!((settled, unresolved), (ok * COST, 0));
    // The hard ceiling holds even though every success cost far less.
    g.mock.set("good", Fault::MissingUsage);
    let rs = futures_util::future::join_all((0..60).map(|_| g.chat("mock/good", b.clone()))).await;
    assert!(rs.iter().any(|r| r.0 == 402));
    let (settled, unresolved, _) = g.ledger().await;
    assert!(settled + unresolved <= 10_000_000, "{settled} {unresolved}");
    let refused = rs.iter().find(|r| r.0 == 402).unwrap();
    assert_eq!(refused.1["error"]["code"], "budget_exceeded");
    assert!(g.run.app.store.verify_counters().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn freeze_and_free_only() {
    let mut g = Gw::new("[tenants.frugal]\nfree_only = true\n").await;
    g.admin_post("/budgets/freeze", json!({"reason": "test"})).await;
    let (s, v) = g.chat("mock/good", json!({})).await;
    assert_eq!((s, v["error"]["code"].as_str()), (402, Some("spending_frozen")));
    assert_eq!(g.mock.hits(), 0);
    assert_eq!(g.chat("mock/free", json!({})).await.0, 200);
    g.admin_post("/budgets/unfreeze", json!({})).await;
    assert_eq!(g.chat("mock/good", json!({})).await.0, 200);

    g.key = g.key_for(json!({"role": "developer", "tenant": "frugal"})).await;
    // Free quota gone: refuse rather than fall over to a paid model.
    g.mock.set("free", status(429, "quota exceeded"));
    for m in ["sluice-auto", "sluice-free", "mock/good", "pair", "mock/free"] {
        let (s, _) = g.chat(m, json!({})).await;
        assert!(s >= 400, "{m} {s}");
    }
    let paid = g.run.app.store.usage("model", 0, i64::MAX, Some("frugal".into())).await.unwrap();
    assert!(paid.iter().all(|r| r.group == "mock/free" && r.settled.0 + r.unresolved.0 == 0), "{paid:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_releases_everything() {
    let g = Gw::new("").await;
    g.mock.set("good", Fault::SlowTokens { ms: 200 });
    let mut b = body("mock/good", json!({}));
    b["stream"] = json!(true);
    let mut r = g.post("/v1/chat/completions", &b).send().await.unwrap();
    r.chunk().await.unwrap();
    assert_eq!(g.mock.open.load(std::sync::atomic::Ordering::SeqCst), 1);
    drop(r);
    g.idle().await;
    g.eventually("upstream closes", async |g| g.mock.open.load(std::sync::atomic::Ordering::SeqCst) == 0).await;
    assert_eq!(g.run.app.admission.available_permits(), 256);
    // Tokens were produced, so the attempt stays counted.
    let (settled, unresolved, n) = g.ledger().await;
    assert!(settled == 0 && unresolved > 0 && n == 1);
    // Unary requests cancel too.
    g.mock.set("good", Fault::Hang);
    let (http, url, key) = (g.http.clone(), format!("{}/v1/chat/completions", g.api), g.key.clone());
    let t = tokio::spawn(async move { http.post(url).bearer_auth(key).json(&body("mock/good", json!({}))).send().await });
    g.eventually("dispatched", async |g| g.mock.hits() == 2).await;
    t.abort();
    g.idle().await;
    assert_eq!(g.run.app.snap.load().providers["mock"].permits.available_permits(), 512);
}

#[tokio::test(flavor = "multi_thread")]
async fn cache_is_isolated_by_tenant_and_user() {
    let mut g = Gw::new("[tenants.a]\n[tenants.b]\n").await;
    let q = json!({"temperature": 0});
    let first = g.chat("mock/good", q.clone()).await.1;
    let r = g.post("/v1/chat/completions", &body("mock/good", q.clone())).send().await.unwrap();
    assert_eq!(r.headers()["x-sluice-cache"], "hit");
    assert_eq!(r.json::<Value>().await.unwrap()["choices"], first["choices"]);
    assert_eq!((g.mock.hits(), g.ledger().await.2), (1, 1));
    let (_, t) = g.stream("mock/good", q.clone()).await;
    assert!(t.contains("t4") && t.contains("[DONE]"));
    assert!(g.mock.hits() <= 2);
    let base = g.mock.hits();
    for (i, k) in [json!({"role": "developer"}), json!({"role": "developer", "tenant": "a"}), json!({"role": "developer", "tenant": "b"})]
        .into_iter()
        .enumerate()
    {
        g.key = g.key_for(k).await;
        g.chat("mock/good", q.clone()).await;
        assert_eq!(g.mock.hits(), base + i + 1, "another identity must not see the entry");
    }
    // Sampling requests are not cached unless the client opts in.
    let base = g.mock.hits();
    g.chat("mock/good", json!({"temperature": 1})).await;
    g.chat("mock/good", json!({"temperature": 1})).await;
    assert_eq!(g.mock.hits(), base + 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn identical_requests_coalesce() {
    let g = Gw::new("").await;
    g.mock.set("good", Fault::SlowFirstToken { ms: 150 });
    let rs = futures_util::future::join_all((0..20).map(|_| g.chat("mock/good", json!({"temperature": 0})))).await;
    assert!(rs.iter().all(|r| r.0 == 200));
    assert_eq!(g.mock.hits(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn structured_output_is_validated_or_refused() {
    let g = Gw::new("").await;
    let f = json!({"response_format": {"type": "json_schema", "json_schema": {"name": "x", "strict": true, "schema": {"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"], "additionalProperties": false}}}});
    let text = |t: &str| Fault::Text { text: t.into() };
    g.mock.script("good", [text("```json\n{\"n\": 1,}\n```")]);
    let (s, v) = g.chat("mock/good", f.clone()).await;
    assert_eq!((s, v["choices"][0]["message"]["content"].as_str(), g.mock.hits()), (200, Some("{\"n\": 1}"), 1), "{v}");
    // One model repair, separately accounted.
    g.mock.script("good", [text("{\"n\": \"one\"}"), text("{\"n\": 1}")]);
    let (s, v) = g.chat("mock/good", f.clone()).await;
    assert_eq!((s, v["choices"][0]["message"]["content"].as_str(), g.mock.hits()), (200, Some("{\"n\": 1}"), 3));
    let purposes = g.run.app.store.usage("purpose", 0, i64::MAX, None).await.unwrap();
    assert!(purposes.iter().any(|p| p.group == "repair" && p.attempts == 1));
    // Still invalid: a structured failure, never a success.
    g.mock.set("good", text("{\"n\": \"one\"}"));
    let (s, v) = g.chat("mock/good", f.clone()).await;
    assert_eq!((s, v["error"]["code"].as_str(), g.mock.hits()), (422, Some("schema_validation_failed"), 5));
    let (_, t) = g.stream("mock/good", f).await;
    assert!(t.contains("schema_validation_failed") && !t.contains("\"finish_reason\":\"stop\"") && !t.contains("[DONE]"), "{t}");
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_faults() {
    let g = Gw::new("").await;
    let tools = json!({"tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}]});
    g.mock.script("good", [Fault::ToolCall { name: "f".into(), arguments: "{\"a\":1}".into() }]);
    let (_, t) = g.stream("mock/good", tools.clone()).await;
    assert!(t.contains("\"name\":\"f\"") && t.contains("{\\\"a\\\":1}") && t.contains("\"finish_reason\":\"tool_calls\""), "{t}");
    // Malformed tool arguments are retried when nothing was sent yet.
    g.mock.script("good", [Fault::InvalidToolCall, Fault::ToolCall { name: "f".into(), arguments: "{}".into() }]);
    let (s, v) = g.chat("mock/good", tools).await;
    assert_eq!((s, v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"].as_str()), (200, Some("{}")), "{v}");
    g.mock.script("good", [Fault::DuplicateFinish]);
    let (_, t) = g.stream("mock/good", json!({})).await;
    assert_eq!(t.matches("\"finish_reason\":\"stop\"").count(), 1);
    g.mock.script("good", [Fault::TruncatedJson]);
    let (_, t) = g.stream("mock/good", json!({})).await;
    assert!(t.contains("stream_interrupted"), "{t}");
}

#[tokio::test(flavor = "multi_thread")]
async fn hedging_uses_at_most_one_extra_attempt() {
    let g = Gw::with("", |t| t.replace("[retry]", "[retry]\nhedging_enabled = true\nhedge_delay_ms = 30\nhedge_max_cost = \"1.00\"")).await;
    g.mock.set("good", Fault::SlowFirstToken { ms: 3000 });
    let t = std::time::Instant::now();
    let (s, v) = g.chat("pair", json!({"max_tokens": 50})).await;
    assert!(s == 200 && v["choices"][0]["message"]["content"].as_str().unwrap().starts_with("backup"));
    assert!(t.elapsed() < Duration::from_millis(2500));
    assert_eq!(g.mock.hits(), 2);
    g.idle().await;
    let (settled, unresolved, n) = g.ledger().await;
    assert!(settled == COST && unresolved > 0 && n == 2, "the abandoned attempt may still be billed");
}

#[tokio::test(flavor = "multi_thread")]
async fn reload_keeps_streams_and_rejects_bad_config() {
    let g = Gw::new("").await;
    g.mock.set("good", Fault::SlowTokens { ms: 60 });
    let path = g.dir.0.join("sluice.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    let (stream, _) = tokio::join!(g.stream("mock/good", json!({})), async {
        g.eventually("streaming", async |g| g.mock.open.load(std::sync::atomic::Ordering::SeqCst) == 1).await;
        let (s, v) = g.admin_post("/config/reload", json!({})).await;
        assert_eq!(s, 200, "{v}");
        let without = text.replace("id = \"mock/backup\"", "id = \"mock/renamed\"").replace("\"mock/backup\"]", "\"mock/renamed\"]");
        let r = g.http.put(format!("{}/config", g.admin)).bearer_auth(&g.root).json(&json!({ "toml": without })).send().await.unwrap();
        assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    });
    assert!(stream.1.contains("t4") && stream.1.contains("[DONE]"));
    assert_eq!(g.chat("mock/renamed", json!({})).await.0, 200);
    let v = g.run.app.snap.load().version;
    std::fs::write(&path, "[server]\nlisten = 5\n").unwrap();
    assert_eq!(g.admin_post("/config/reload", json!({})).await.0, 400);
    assert_eq!(g.run.app.snap.load().version, v);
    assert_eq!(g.chat("mock/renamed", json!({})).await.0, 200);
    let (s, r) = g.admin_post("/config/rollback/1", json!({})).await;
    assert_eq!(s, 200, "{r}");
    assert_eq!(g.chat("mock/backup", json!({})).await.0, 200);
    assert!(g.run.app.store.audit_verify(&g.run.app.audit_keys).await.unwrap().valid);
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_spending() {
    let g = Gw::new("").await;
    g.chat("mock/good", json!({})).await;
    g.mock.set("good", Fault::Disconnect);
    g.chat("mock/good", json!({})).await;
    let before = g.ledger().await;
    let Gw { run, dir, mock, .. } = g;
    run.shutdown().await;
    let text = std::fs::read_to_string(dir.0.join("sluice.toml")).unwrap();
    let mut started = None;
    // The writer thread releases the instance lock as the last handle drops.
    for _ in 0..50 {
        let o = sluice_server::ServeOptions::load(Some(dir.0.join("sluice.toml")), vec![]).unwrap();
        match sluice_server::serve(o).await {
            Ok(r) => {
                started = Some(r);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    drop((text, mock));
    let run = started.expect("restart");
    let u = run.app.store.usage("total", 0, i64::MAX, None).await.unwrap();
    assert_eq!((u[0].settled.0, u[0].unresolved.0, u[0].attempts), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_has_no_side_effects() {
    let g = Gw::new("[telemetry]\ncapture_prompts = true\ncapture_responses = true\n").await;
    let r = g
        .post(
            "/v1/chat/completions",
            &body("sluice-auto", json!({"messages": [{"role": "user", "content": "SECRET-PROMPT fix this bug"}]})),
        )
        .send()
        .await
        .unwrap();
    let id = r.headers()["x-sluice-request-id"].to_str().unwrap().to_string();
    g.idle().await;
    let (hits, ledger) = (g.mock.hits(), g.ledger().await);
    let (s, v) = g.admin_post(&format!("/replay/{id}"), json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert!(v["same_model"] == true && v["same_classification"] == true && v["side_effects"] == false, "{v}");
    assert_eq!((g.mock.hits(), g.ledger().await), (hits, ledger));
    let v = g.admin_get(&format!("/traces/{id}")).await;
    assert_eq!(v["reservations"][0]["state"], "settled");
    assert!(!v.to_string().contains("SECRET-PROMPT"));
    // Captured prompts are encrypted at rest.
    for f in std::fs::read_dir(&g.dir.0).unwrap() {
        let b = std::fs::read(f.unwrap().path()).unwrap();
        assert!(!b.windows(13).any(|w| w == b"SECRET-PROMPT"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn context_is_compacted_when_needed() {
    let g = Gw::with("", |t| t.replace("context_window = 100000", "context_window = 14000")).await;
    let big = "line of repeated tool output\n".repeat(300);
    let mut m = vec![json!({"role": "system", "content": "RULES stay"}), json!({"role": "user", "content": "start"})];
    for i in 0..10 {
        m.push(json!({"role": "assistant", "content": null, "tool_calls": [{"id": format!("c{i}"), "type": "function", "function": {"name": "f", "arguments": "{}"}}]}));
        m.push(json!({"role": "tool", "tool_call_id": format!("c{i}"), "content": big}));
    }
    m.push(json!({"role": "user", "content": "FINAL question"}));
    let r = g.post("/v1/chat/completions", &json!({"model": "mock/good", "max_tokens": 200, "messages": m})).send().await.unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let sent = g.mock.requests().pop().unwrap().to_string();
    assert!(sent.contains("RULES stay") && sent.contains("FINAL question") && sent.len() < big.len() * 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn embeddings_and_limits() {
    let mut g = Gw::new("[[models]]\nid = \"mock/emb\"\npricing = { input = \"1.00\", output = \"0\" }\ncapabilities = [\"embeddings\"]\ncontext_window = 8000\n").await;
    let v: Value = g.post("/v1/embeddings", &json!({"model": "mock/emb", "input": ["a", "b"]})).send().await.unwrap().json().await.unwrap();
    assert_eq!((v["data"].as_array().map(|a| a.len()), v["usage"]["prompt_tokens"].as_u64()), (Some(2), Some(4)), "{v}");
    assert_eq!(g.ledger().await, (4000, 0, 1));
    let r = g.post("/v1/embeddings", &json!({"model": "mock/good", "input": "a"})).send().await.unwrap();
    assert!(r.status().is_client_error() || r.status() == 503);
    g.key = g.key_for(json!({"role": "developer", "options": {"requests_per_minute": 2}})).await;
    let mut codes = vec![];
    for _ in 0..3 {
        codes.push(g.chat("mock/good", json!({})).await.0);
    }
    assert_eq!(codes, [200, 200, 429]);
    g.key = g.key_for(json!({"role": "developer", "options": {"allow_models": ["mock/free"]}})).await;
    assert_eq!(g.chat("mock/free", json!({})).await.0, 200);
    assert!(g.chat("mock/good", json!({})).await.0 >= 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn overload_is_refused_not_queued_forever() {
    let g = Gw::with("", |t| {
        t.replace(
            "graceful_shutdown_seconds = 2",
            "graceful_shutdown_seconds = 2\nmax_concurrent_requests = 1\nmax_queue_size = 1\nqueue_timeout_ms = 100",
        )
    })
    .await;
    g.mock.set("good", Fault::SlowFirstToken { ms: 500 });
    let rs = futures_util::future::join_all((0..5).map(|_| g.chat("mock/good", json!({})))).await;
    assert_eq!(rs.iter().filter(|r| r.0 == 200).count(), 1);
    assert_eq!(rs.iter().filter(|r| r.0 == 503).count(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn tenant_admins_stay_in_their_tenant() {
    let mut g = Gw::new("[tenants.a]\n[tenants.b]\n").await;
    g.key = g.key_for(json!({"role": "developer", "tenant": "b"})).await;
    let r = g.post("/v1/chat/completions", &body("mock/good", json!({}))).send().await.unwrap();
    let id = r.headers()["x-sluice-request-id"].to_str().unwrap().to_string();
    g.idle().await;
    g.root = g.key_for(json!({"role": "tenant_admin", "tenant": "a"})).await;
    assert_eq!(g.admin_post("/keys", json!({"role": "developer", "tenant": "b"})).await.0, 403);
    assert_eq!(g.admin_post("/keys", json!({"role": "super_admin", "tenant": "a"})).await.0, 403);
    assert_eq!(g.admin_post("/keys", json!({"role": "developer", "tenant": "a"})).await.0, 200);
    assert_eq!(g.admin_post("/budgets/freeze", json!({})).await.0, 403);
    assert_eq!(g.admin_get("/requests").await["data"].as_array().unwrap().len(), 0);
    let r = g.http.get(format!("{}/traces/{id}", g.admin)).bearer_auth(&g.root).send().await.unwrap();
    assert_eq!(r.status(), 404);
    for k in g.admin_get("/keys").await["data"].as_array().unwrap() {
        assert_eq!(k["tenant"], "a");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_admin_read_works() {
    let g = Gw::new("").await;
    g.chat("mock/good", json!({})).await;
    let spec = sluice_server::admin::openapi();
    let mut n = 0;
    for (p, ops) in spec["paths"].as_object().unwrap() {
        let Some(path) = p.strip_prefix("/admin/v1") else { continue };
        if ops.get("get").is_some() && !path.contains('{') && path != "/models/inspect" {
            g.admin_get(path).await;
            n += 1;
        }
    }
    assert!(n > 20);
    assert_eq!(g.admin_get("/models/inspect?id=mock/good").await["id"], "mock/good");
    let (_, v) = g.admin_post("/routing/simulate", json!({"prompt": "refactor the auth module across the repository"})).await;
    assert!(v["provider_called"] == false && v["decision"]["selected"]["model"].is_string(), "{v}");
    let m = g.http.get(format!("http://{}/metrics", g.run.metrics.unwrap())).send().await.unwrap().text().await.unwrap();
    for name in ["sluice_requests_total", "sluice_cost_microunits_total", "sluice_ttft_seconds", "sluice_budget_reserved_microunits"] {
        assert!(m.contains(name), "{name}");
    }
    let page = g.http.get(g.admin.replace("/admin/v1", "/")).send().await.unwrap();
    assert!(page.headers()["content-security-policy"].to_str().unwrap().contains("default-src 'none'"));
}

#[tokio::test(flavor = "multi_thread")]
async fn permanent_and_temporary_refusals_differ() {
    let g = Gw::new("").await;
    // No model is tagged for coding; the alias must still work.
    assert_eq!(g.chat("sluice-coder", json!({})).await.0, 200);
    // Nothing local is configured: clients must not retry this.
    let (s, v) = g.chat("sluice-local", json!({})).await;
    assert_eq!((s, v["error"]["code"].as_str(), v["error"]["retryable"].as_bool()), (422, Some("no_eligible_model"), Some(false)), "{v}");
    g.admin_post("/providers/mock/disable", json!({})).await;
    let (s, v) = g.chat("sluice-auto", json!({})).await;
    assert_eq!((s, v["error"]["code"].as_str(), v["error"]["retryable"].as_bool()), (503, Some("models_unavailable"), Some(true)), "{v}");
}
