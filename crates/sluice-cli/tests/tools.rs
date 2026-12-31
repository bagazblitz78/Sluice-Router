//! Tool gateway against real sandboxed processes and a real HTTP endpoint.

use serde_json::{Value, json};
use sluice_config::Mcp;
use sluice_core::{ErrorKind, SystemClock};
use sluice_store::{Store, StoreOptions};
use sluice_tools::{Caller, ToolGate};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEMO: &str = env!("CARGO_BIN_EXE_sluice");

struct Fx {
    gate: ToolGate,
    store: Store,
    dir: PathBuf,
}
impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn fx() -> Fx {
    let dir = std::env::temp_dir().join(sluice_core::new_id("sluice-tools"));
    let store = Store::open(StoreOptions { full_sync: false, ..StoreOptions::new(dir.join("t.db")) }).unwrap();
    Fx { gate: ToolGate::new(store.clone(), Arc::new(SystemClock)), store, dir }
}
fn cfg(flags: &str, extra: &str) -> Mcp {
    let t = format!(
        "enabled = true\nbroker_path = \"{DEMO}\"\n[servers.demo]\ncommand = [\"{DEMO}\", \"demo-mcp\"{flags}]\nallow_tools = [\"*\"]\ndeny_tools = [\"flood_*\"]\ntimeout_ms = 1500\nmax_result_bytes = 20000\n{extra}\n\
         [servers.demo.risk]\necho = \"read_only\"\nenv = \"read_only\"\nread_file = \"read_only\"\nconnect = \"read_only\"\nsleep = \"read_only\"\nflood = \"read_only\"\ndelete_file = \"destructive\"\n\
         [servers.demo.sandbox]\nread_only_paths = [\"{DEMO}\"]\n"
    );
    toml_from(&t)
}
fn toml_from(t: &str) -> Mcp {
    sluice_config::load_str(&t.lines().fold("[mcp]\n".to_string(), |a, l| a + &l.replace("[servers.", "[mcp.servers.") + "\n"), &[], &[])
        .unwrap()
        .config
        .mcp
}
fn who(session: &str) -> Caller {
    Caller { tenant: "t".into(), user: "u".into(), role: "developer".into(), session: session.into() }
}
fn text(v: &Value) -> &str {
    v["content"][0]["text"].as_str().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn both_protocol_generations() {
    for (flags, version) in [("", "2026-07-28"), (", \"--legacy\"", "2025-06-18")] {
        let f = fx();
        let c = cfg(flags, "");
        assert_eq!(f.gate.inspect(&c, "demo").await.unwrap()["protocol"], version);
        let r = f.gate.call(&c, &who("s"), "demo__echo", json!({"text": "hi"}), None).await.unwrap();
        assert_eq!(text(&r), "hi");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn policy_blocks_before_execution() {
    let f = fx();
    let c = cfg("", "tenants = [\"t\"]");
    let kind = |r: Result<Value, sluice_core::GatewayError>| r.unwrap_err().kind;
    let g = &f.gate;
    assert_eq!(kind(g.call(&c, &who("s"), "demo__nope", json!({}), None).await), ErrorKind::ToolDenied);
    assert_eq!(kind(g.call(&c, &who("s"), "other__echo", json!({}), None).await), ErrorKind::ToolDenied);
    assert_eq!(kind(g.call(&c, &who("s"), "demo__echo", json!({"text": 1}), None).await), ErrorKind::InvalidRequest);
    let outsider = Caller { tenant: "x".into(), ..who("s") };
    assert_eq!(kind(g.call(&c, &outsider, "demo__echo", json!({"text": "a"}), None).await), ErrorKind::ToolDenied);
    assert!(g.list(&c, &outsider).await.is_empty());
    // Without an allow list the default policy is deny.
    let mut deny = c.clone();
    deny.servers.get_mut("demo").unwrap().allow_tools.clear();
    assert!(g.list(&deny, &who("s")).await.is_empty());
    assert_eq!(kind(g.call(&deny, &who("s"), "demo__echo", json!({"text": "a"}), None).await), ErrorKind::ToolDenied);
}

#[tokio::test(flavor = "multi_thread")]
async fn approvals_bind_to_the_exact_call() {
    let f = fx();
    let c = cfg("", "");
    let call = async |s: &str, path: &str| f.gate.call(&c, &who(s), "demo__delete_file", json!({ "path": path }), None).await;
    let e = call("s", "/a").await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ApprovalRequired);
    let id = e.details.unwrap()["approval_id"].as_str().unwrap().to_string();
    f.store.decide_approval(id, None, true, 1, 60_000, "op".into(), sluice_core::Clock::now_ms(&SystemClock)).await.unwrap();
    // Other arguments and other sessions are not covered.
    assert_eq!(call("s", "/b").await.unwrap_err().kind, ErrorKind::ApprovalRequired);
    assert_eq!(call("s2", "/a").await.unwrap_err().kind, ErrorKind::ApprovalRequired);
    assert_eq!(text(&call("s", "/a").await.unwrap()), "would delete /a");
    // One use only.
    assert_eq!(call("s", "/a").await.unwrap_err().kind, ErrorKind::ApprovalRequired);
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_schemas_are_quarantined() {
    let f = fx();
    let a = cfg("", "");
    f.gate.call(&a, &who("s"), "demo__echo", json!({"text": "x"}), None).await.unwrap();
    let b = cfg(", \"--drift\"", "");
    let e = f.gate.call(&b, &who("s"), "demo__echo", json!({"text": "x"}), None).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ToolDenied);
    assert!(f.store.accept_tool_schema("demo".into(), "echo".into(), 1).await.unwrap());
    f.gate.disconnect("demo");
    assert!(f.gate.call(&b, &who("s"), "demo__echo", json!({"text": "x"}), None).await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn sandbox_contains_the_tool() {
    let f = fx();
    let secret = f.dir.join("secret.txt");
    std::fs::write(&secret, "top secret").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let c = cfg("", "env_from = [\"PATH\"]");
    let call = async |c: &Mcp, t: &str, a: Value| f.gate.call(c, &who("s"), t, a, None).await.unwrap();
    // Only listed variables cross over; gateway credentials do not.
    let env = call(&c, "demo__env", json!({})).await;
    let names: Vec<&str> = text(&env).split(',').filter(|n| *n != "PWD").collect();
    assert_eq!(names, ["PATH"]);
    for p in [secret.to_str().unwrap(), "/etc/passwd", "/home"] {
        assert_eq!(call(&c, "demo__read_file", json!({ "path": p })).await["isError"], true, "{p}");
    }
    assert_eq!(call(&c, "demo__connect", json!({ "addr": addr })).await["isError"], true, "network is off");
    let mut open = c.clone();
    let s = open.servers.get_mut("demo").unwrap();
    s.sandbox.network = true;
    s.sandbox.read_only_paths.push(secret.to_str().unwrap().into());
    assert_eq!(text(&call(&open, "demo__connect", json!({ "addr": addr })).await), "connected");
    assert_eq!(text(&call(&open, "demo__read_file", json!({ "path": secret })).await), "top secret");
}

#[tokio::test(flavor = "multi_thread")]
async fn timeouts_results_and_idempotency() {
    let f = fx();
    let c = cfg("", "");
    let t = Instant::now();
    let e = f.gate.call(&c, &who("s"), "demo__sleep", json!({}), Some("k1".into())).await.unwrap_err();
    assert!(e.kind == ErrorKind::UpstreamTimeout && t.elapsed() < Duration::from_secs(10));
    // An uncertain call is never silently repeated.
    let e = f.gate.call(&c, &who("s"), "demo__sleep", json!({}), Some("k1".into())).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Conflict);
    let e = f.gate.call(&c, &who("s"), "demo__flood", json!({}), None).await.unwrap_err();
    // The broker cut the tool off, so whether it finished is unknown.
    assert_eq!((e.kind, e.details.unwrap()["outcome"].as_str()), (ErrorKind::UpstreamTimeout, Some("uncertain")));
    let a = f.gate.call(&c, &who("s"), "demo__echo", json!({"text": "once"}), Some("k2".into())).await.unwrap();
    let b = f.gate.call(&c, &who("s"), "demo__echo", json!({"text": "once"}), Some("k2".into())).await.unwrap();
    assert_eq!(a, b);
    let n: i64 =
        f.store.read(|c| Ok(c.query_row("SELECT count(*) FROM tool_executions WHERE tool='demo__echo'", [], |r| r.get(0))?)).await.unwrap();
    assert_eq!(n, 1);
}
