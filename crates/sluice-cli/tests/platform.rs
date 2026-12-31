//! Tool endpoint, managed agents, TLS, OIDC, and multi-replica coordination.

#[path = "../../sluice-server/tests/common/mod.rs"]
mod common;
use common::*;
use serde_json::{Value, json};
use sluice_testkit::{Fault, Mock};
use std::path::Path;
use std::process::Command;

const DEMO: &str = env!("CARGO_BIN_EXE_sluice");

fn mcp_config() -> String {
    format!(
        "[agent]\nmanaged_enabled = true\nmax_iterations = 4\nrepeated_tool_call_limit = 3\n[mcp]\nenabled = true\nbroker_path = \"{DEMO}\"\n[mcp.servers.demo]\ncommand = [\"{DEMO}\", \"demo-mcp\"]\nallow_tools = [\"echo\", \"delete_file\"]\n\
         [mcp.servers.demo.risk]\necho = \"read_only\"\ndelete_file = \"destructive\"\n[mcp.servers.demo.sandbox]\nread_only_paths = [\"{DEMO}\"]\n"
    )
}

fn modern(g: &Gw, method: &str, mut params: Value) -> reqwest::RequestBuilder {
    params["_meta"] = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}, "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "1"}});
    let mut r = g
        .post("/mcp", &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", method);
    if let Some(n) = params["name"].as_str() {
        r = r.header("mcp-name", n);
    }
    r
}
async fn send(r: reqwest::RequestBuilder) -> (u16, Value) {
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_endpoint() {
    let mut g = Gw::new(&mcp_config()).await;
    let (_, v) = send(modern(&g, "server/discover", json!({}))).await;
    assert_eq!((v["result"]["resultType"].as_str(), v["result"]["supportedVersions"][0].as_str()), (Some("complete"), Some("2026-07-28")));
    let (_, v) = send(modern(&g, "tools/list", json!({}))).await;
    let names: Vec<&str> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["demo__echo", "demo__delete_file"], "only allowed tools are visible");
    let (_, v) = send(modern(&g, "tools/call", json!({"name": "demo__echo", "arguments": {"text": "hey"}}))).await;
    assert_eq!(v["result"]["content"][0]["text"], "hey", "{v}");
    let (_, v) = send(modern(&g, "tools/call", json!({"name": "demo__read_file", "arguments": {"path": "/etc/passwd"}}))).await;
    assert_eq!(
        (v["result"]["isError"].as_bool(), v["result"]["_meta"]["sluice/error"]["code"].as_str()),
        (Some(true), Some("tool_denied"))
    );
    // Protocol errors.
    let (s, v) = send(modern(&g, "tools/list", json!({})).header("mcp-method", "x")).await;
    assert_eq!((s, v["error"]["code"].as_i64()), (400, Some(-32020)));
    let (s, v) = send(modern(&g, "nope", json!({}))).await;
    assert_eq!((s, v["error"]["code"].as_i64()), (404, Some(-32601)));
    // Earlier clients.
    let (_, v) =
        send(g.post("/mcp", &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}})))
            .await;
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    // Approval through the management API.
    let del = json!({"name": "demo__delete_file", "arguments": {"path": "/x"}});
    let (_, v) = send(modern(&g, "tools/call", del.clone())).await;
    let id = v["result"]["_meta"]["sluice/error"]["details"]["approval_id"].as_str().unwrap().to_string();
    assert_eq!(g.admin_post(&format!("/mcp/approvals/{id}/approve"), json!({})).await.0, 200);
    let (_, v) = send(modern(&g, "tools/call", del)).await;
    assert_eq!(v["result"]["content"][0]["text"], "would delete /x");
    let audit = g.admin_get("/audit").await["data"].to_string();
    assert!(audit.contains("tool.call") && audit.contains("approval.approve"));
    g.key = g.key_for(json!({"role": "developer", "options": {"scopes": ["inference"]}})).await;
    assert_eq!(modern(&g, "tools/list", json!({})).send().await.unwrap().status(), 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn managed_agent_runs_are_bounded_and_resumable() {
    let g = Gw::new(&mcp_config()).await;
    let call = |n: &str, a: &str| Fault::ToolCall { name: n.into(), arguments: a.into() };
    let run = async |b: Value| send(g.post("/v1/agent/runs", &b)).await;
    g.mock.script("good", [call("demo__echo", "{\"text\":\"from tool\"}"), Fault::Text { text: "all done".into() }]);
    let (s, v) = run(json!({"model": "mock/good", "input": "go"})).await;
    assert_eq!(
        (s, v["status"].as_str(), v["output"].as_str(), v["tool_calls"].as_u64()),
        (200, Some("completed"), Some("all done"), Some(1)),
        "{v}"
    );
    assert!(g.mock.requests().last().unwrap()["messages"].to_string().contains("from tool"));

    g.mock.set("good", call("demo__echo", "{\"text\":\"same\"}"));
    let (_, v) = run(json!({"model": "mock/good", "input": "loop"})).await;
    assert_eq!((v["status"].as_str(), v["iterations"].as_u64()), (Some("limit_reached"), Some(3)), "{v}");
    assert!(v["reason"].as_str().unwrap().contains("no progress"));

    g.mock.script("good", [call("demo__delete_file", "{\"path\":\"/y\"}"), Fault::Text { text: "deleted".into() }]);
    let (_, v) = run(json!({"model": "mock/good", "input": "delete"})).await;
    assert_eq!(v["status"], "approval_required", "{v}");
    let (id, ap) = (v["id"].as_str().unwrap().to_string(), v["approval"]["details"]["approval_id"].as_str().unwrap().to_string());
    g.admin_post(&format!("/mcp/approvals/{ap}/approve"), json!({})).await;
    let (_, v) = send(g.post(&format!("/v1/agent/runs/{id}/resume"), &json!({}))).await;
    assert_eq!((v["status"].as_str(), v["output"].as_str()), (Some("completed"), Some("deleted")), "{v}");
    assert_eq!(send(g.post(&format!("/v1/agent/runs/{id}/resume"), &json!({}))).await.0, 409);
}

fn openssl(dir: &Path, args: &str) {
    let o = Command::new("openssl").args(args.split(' ')).current_dir(dir).output().expect("these tests need openssl");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

#[tokio::test(flavor = "multi_thread")]
async fn tls_and_client_certificates() {
    let dir = TempDir::new();
    let d = &dir.0;
    let ec = "-newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes";
    openssl(d, &format!("req -x509 {ec} -keyout ca.key -out ca.pem -days 2 -subj /CN=test-ca"));
    std::fs::write(d.join("ext"), "subjectAltName=IP:127.0.0.1").unwrap();
    openssl(d, &format!("req {ec} -keyout srv.key -out srv.csr -subj /CN=srv"));
    openssl(d, "x509 -req -in srv.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 -extfile ext -out srv.pem");
    openssl(d, &format!("req {ec} -keyout cli.key -out cli.csr -subj /CN=cli"));
    openssl(d, "x509 -req -in cli.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 -extfile ext -out cli.pem");
    let p = |f: &str| d.join(f).display().to_string();
    let tls =
        format!("[server.tls]\ncert_path = \"{}\"\nkey_path = \"{}\"\nclient_ca_path = \"{}\"\n", p("srv.pem"), p("srv.key"), p("ca.pem"));
    let g = Gw::new(&tls).await;
    let ca = || reqwest::Certificate::from_pem(&std::fs::read(d.join("ca.pem")).unwrap()).unwrap();
    let url = format!("https://{}/v1/models", g.run.api);
    let plain = reqwest::Client::builder().no_proxy().tls_certs_only([ca()]).build().unwrap();
    assert!(plain.get(&url).bearer_auth(&g.key).send().await.is_err(), "a client certificate is required");
    let pem = [std::fs::read(d.join("cli.pem")).unwrap(), std::fs::read(d.join("cli.key")).unwrap()].concat();
    let c =
        reqwest::Client::builder().no_proxy().tls_certs_only([ca()]).identity(reqwest::Identity::from_pem(&pem).unwrap()).build().unwrap();
    let r = c.get(&url).bearer_auth(&g.key).send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.version()), (200, reqwest::Version::HTTP_2));
}

#[tokio::test(flavor = "multi_thread")]
async fn oidc_tokens() {
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode, jwk::Jwk};
    let dir = TempDir::new();
    for k in ["a", "b"] {
        openssl(&dir.0, &format!("genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out {k}.pem"));
    }
    let key = |k: &str| EncodingKey::from_ec_pem(&std::fs::read(dir.0.join(format!("{k}.pem"))).unwrap()).unwrap();
    let mut jwk = Jwk::from_encoding_key(&key("a"), Algorithm::ES256).unwrap();
    jwk.common.key_id = Some("k1".into());
    let jwks = json!({ "keys": [jwk] });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let iss = format!("http://{}", l.local_addr().unwrap());
    let app = axum::Router::new().route("/jwks", axum::routing::get(move || async move { axum::Json(jwks) }));
    tokio::spawn(async move { axum::serve(l, app).await });
    let mut g =
        Gw::new(&format!("[tenants.t1]\n[security.oidc]\nissuer = \"{iss}\"\naudience = \"sluice\"\njwks_url = \"{iss}/jwks\"\n")).await;
    let exp = sluice_core::Clock::now_ms(&sluice_core::SystemClock) / 1000 + 600;
    let good = json!({"iss": iss, "aud": "sluice", "sub": "dana", "exp": exp, "tenant": "t1", "sluice_role": "developer"});
    let token = |signer: &str, claims: &Value| {
        let mut h = Header::new(Algorithm::ES256);
        h.kid = Some("k1".into());
        encode(&h, claims, &key(signer)).unwrap()
    };
    let with = |k: &str, v: Value| {
        let mut c = good.clone();
        c[k] = v;
        c
    };
    for (t, want) in [
        (token("a", &good), 200),
        (token("b", &good), 401),
        (token("a", &with("aud", json!("other"))), 401),
        (token("a", &with("iss", json!("https://evil"))), 401),
        (token("a", &with("exp", json!(exp - 4000))), 401),
        (token("a", &with("sluice_role", json!("viewer"))), 403),
        (token("a", &with("sluice_role", json!("made-up"))), 403),
    ] {
        g.key = t;
        assert_eq!(g.chat("mock/good", json!({})).await.0, want);
    }
    let u = g.run.app.store.usage("tenant", 0, i64::MAX, None).await.unwrap();
    assert_eq!(u[0].group, "t1");
}

#[tokio::test(flavor = "multi_thread")]
async fn replicas_share_budgets_and_fail_closed() {
    let Ok(url) = std::env::var("SLUICE_TEST_REDIS_URL") else {
        eprintln!("SKIPPED: set SLUICE_TEST_REDIS_URL to a disposable Redis to run this test");
        return;
    };
    sluice_server::init_crypto();
    let mock = Mock::start().await.unwrap();
    let prefix = sluice_core::new_id("test");
    let start = async || {
        let dir = TempDir::new();
        let text = format!(
            "[coordination]\nmode = \"redis\"\nredis_url_env = \"SLUICE_TEST_REDIS_URL\"\nkey_prefix = \"{prefix}\"\ntimeout_ms = 2000\n[budget]\ndaily_limit = \"0.0100\"\n{}{MODELS}",
            base(&dir.0, &mock.url)
        );
        Gw::start(dir, mock.clone(), text).await
    };
    let (a, b) = (start().await, start().await);
    let q = json!({"max_tokens": 1000, "temperature": 1});
    // Unknown usage keeps full reservations, so the shared ceiling must bind.
    mock.set("good", Fault::MissingUsage);
    for g in [&a, &b] {
        assert_eq!(g.chat("mock/good", q.clone()).await.0, 200);
    }
    let rs = futures_util::future::join_all(
        (0..60).map(|i| if i % 2 == 0 { a.chat("mock/good", q.clone()) } else { b.chat("mock/good", q.clone()) }),
    )
    .await;
    assert!(rs.iter().any(|r| r.0 == 402) && rs.iter().all(|r| r.0 == 200 || r.0 == 402), "{rs:?}");
    let (la, lb) = (a.ledger().await, b.ledger().await);
    assert!(la.2 > 0 && lb.2 > 0, "both replicas served");
    assert!(la.0 + la.1 + lb.0 + lb.1 <= 10_000_000, "{la:?} {lb:?}");
    // A freeze on one replica stops the other.
    a.admin_post("/budgets/freeze", json!({"reason": "x"})).await;
    let (s, v) = b.chat("mock/good", json!({"max_tokens": 1, "temperature": 1})).await;
    assert_eq!((s, v["error"]["code"].as_str()), (402, Some("spending_frozen")));
    for g in [&a, &b] {
        assert_eq!(g.admin_get("/budgets").await["frozen"], "x", "every replica reports the freeze");
    }
    a.admin_post("/budgets/unfreeze", json!({})).await;
    // Losing Redis state stops spending until an operator accepts it.
    let mut c = redis_conn(&url).await;
    let keys: Vec<String> = redis::cmd("KEYS").arg(format!("{{{prefix}}}*")).query_async(&mut c).await.unwrap();
    assert!(!keys.is_empty());
    let _: () = redis::cmd("DEL").arg(&keys).query_async(&mut c).await.unwrap();
    let hits = mock.hits();
    let small = json!({"max_tokens": 10, "temperature": 1});
    for g in [&a, &b] {
        assert_eq!(g.chat("mock/good", small.clone()).await.0, 503);
        let r = g.http.get(format!("{}/health/ready", g.api)).send().await.unwrap();
        assert_eq!(r.status(), 503);
    }
    assert_eq!(mock.hits(), hits, "nothing was dispatched");
    for g in [&a, &b] {
        assert_eq!(g.admin_post("/budgets/adopt-redis", json!({})).await.0, 200);
        assert_eq!(g.chat("mock/good", small.clone()).await.0, 200);
    }
}

async fn redis_conn(url: &str) -> redis::aio::MultiplexedConnection {
    redis::Client::open(url).unwrap().get_multiplexed_async_connection().await.unwrap()
}
