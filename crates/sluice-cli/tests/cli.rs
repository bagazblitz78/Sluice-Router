//! The shipped binaries, driven as a user would.

use serde_json::{Value, json};
use sluice_testkit::{Fault, Mock};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};

struct Lab {
    dir: PathBuf,
    child: Option<Child>,
    admin: String,
    api: String,
    key: String,
}
impl Drop for Lab {
    fn drop(&mut self) {
        if let Some(c) = &mut self.child {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
impl Lab {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(sluice_core::new_id("sluice-cli"));
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir, child: None, admin: String::new(), api: String::new(), key: String::new() }
    }
    fn cmd(&self, bin: &str, args: &[&str]) -> Command {
        let mut c = Command::new(bin);
        c.args(args).current_dir(&self.dir).env_remove("SLUICE_CONFIG").env_remove("SLUICE_ADMIN_KEY").env_remove("SLUICE_ADMIN_URL");
        c
    }
    fn offline(&self, args: &[&str]) -> Output {
        self.cmd(env!("CARGO_BIN_EXE_sluice"), args).output().unwrap()
    }
    fn online(&self, args: &[&str]) -> Output {
        self.cmd(env!("CARGO_BIN_EXE_sluice"), args)
            .env("SLUICE_ADMIN_KEY", &self.key)
            .env("SLUICE_ADMIN_URL", &self.admin)
            .output()
            .unwrap()
    }
    fn json(o: Output) -> Value {
        assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&o.stdout)))
    }
    fn start(&mut self) {
        let mut c = self
            .cmd(
                env!("CARGO_BIN_EXE_sluiced"),
                &[
                    "--set",
                    "server.listen=127.0.0.1:0",
                    "--set",
                    "server.admin_listen=127.0.0.1:0",
                    "--set",
                    "server.metrics_listen=127.0.0.1:0",
                ],
            )
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut r = BufReader::new(c.stderr.take().unwrap());
        let mut l = String::new();
        loop {
            l.clear();
            assert!(r.read_line(&mut l).unwrap() > 0, "daemon exited");
            let v: Value = serde_json::from_str(&l).unwrap_or_default();
            if let Some(a) = v["admin"].as_str() {
                self.admin = format!("http://{a}");
                self.api = format!("http://{}", v["api"].as_str().unwrap());
                break;
            }
        }
        std::thread::spawn(move || r.lines().map_while(Result::ok).for_each(drop));
        self.child = Some(c);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn install_run_and_operate() {
    sluice_server::init_crypto();
    let mock = Mock::start().await.unwrap();
    let mut l = Lab::new();
    let v = Lab::json(l.offline(&["init", "--template", "empty", "-o", "json"]));
    l.key = v["admin_key"].as_str().unwrap().into();
    assert!(!l.offline(&["init"]).status.success(), "init never overwrites");
    assert_eq!(l.offline(&["status"]).status.code(), Some(4));

    assert!(
        l.offline(&[
            "provider",
            "add",
            "mock",
            "--type",
            "openai-compatible",
            "--base-url",
            &mock.url,
            "--api-key-env",
            "MOCK_KEY_FOR_TEST"
        ])
        .status
        .success()
    );
    let p = l.dir.join("sluice.toml");
    let t = std::fs::read_to_string(&p).unwrap().replace("api_key_env = \"MOCK_KEY_FOR_TEST\"", "api_key_optional = true")
        + "\n[[models]]\nid = \"mock/good\"\ncontext_window = 32000\npricing = { input = \"1.00\", output = \"2.00\" }\ncapabilities = [\"tools\", \"streaming\"]\nquality = 0.9\n";
    std::fs::write(&p, &t).unwrap();
    let r = Lab::json(l.offline(&["route", "test", "--prompt", "What is 2+2?", "-o", "json"]));
    assert_eq!((r["provider_called"].as_bool(), r["decision"]["selected"]["model"].as_str()), (Some(false), Some("mock/good")), "{r}");
    assert_eq!(mock.hits(), 0);

    l.start();
    let secret = String::from_utf8(l.offline(&["key", "create", "--name", "dev", "-q"]).stdout).unwrap().trim().to_string();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let chat = async |k: &str| {
        let b = json!({"model": "sluice-auto", "messages": [{"role": "user", "content": "hi"}]});
        http.post(format!("{}/v1/chat/completions", l.api)).bearer_auth(k).json(&b).send().await.unwrap().status().as_u16()
    };
    // A key created offline is noticed by the running daemon.
    let mut s = 0;
    for _ in 0..100 {
        s = chat(&secret).await;
        if s == 200 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(s, 200);
    for args in [
        &["status"][..],
        &["provider", "list"],
        &["provider", "test", "mock"],
        &["model", "list"],
        &["model", "inspect", "mock/good"],
        &["budget", "show"],
        &["usage", "today"],
        &["usage", "export", "--csv"],
        &["cost", "report"],
        &["cache", "stats"],
        &["circuit", "list"],
        &["mcp", "list"],
        &["trace", "list"],
        &["config", "history"],
        &["config", "reload"],
        &["audit", "list"],
        &["audit", "verify"],
        &["key", "list"],
        &["doctor"],
        &["completions", "bash"],
    ] {
        let o = l.online(args);
        assert!(
            o.status.success() && !o.stdout.is_empty(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    }
    assert_eq!(l.online(&["model", "inspect", "nope"]).status.code(), Some(6));
    assert_eq!(l.online(&["model", "benchmark", "mock/good"]).status.code(), Some(1), "spending needs --yes");
    assert!(l.online(&["budget", "freeze"]).status.success());
    assert_eq!(chat(&secret).await, 402);
    assert!(l.online(&["budget", "unfreeze"]).status.success());
    assert!(l.offline(&["database", "backup", "b.db"]).status.success());
    assert!(!l.offline(&["database", "restore", "b.db", "--yes"]).status.success(), "refused while the daemon runs");

    // SIGHUP keeps the process running and the last valid configuration active.
    let good = std::fs::read_to_string(&p).unwrap();
    let version = |l: &Lab| Lab::json(l.online(&["config", "history", "-o", "json"]))["active"].as_i64().unwrap();
    let hup = |l: &Lab| Command::new("kill").args(["-HUP", &l.child.as_ref().unwrap().id().to_string()]).status().unwrap();
    let before = version(&l);
    std::fs::write(&p, format!("{good}\nno_such_setting = 1\n[server]\nnope = 1\n")).unwrap();
    assert!(hup(&l).success());
    // The daemon handles signals in order; wait for the rejection by asking for a reload too.
    assert!(!l.online(&["config", "reload"]).status.success());
    assert_eq!(chat(&secret).await, 200);
    assert_eq!(version(&l), before);
    std::fs::write(&p, format!("{good}\n[cache]\nttl_seconds = 77\n")).unwrap();
    assert!(hup(&l).success());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while version(&l) == before {
        assert!(std::time::Instant::now() < deadline, "configuration was not reloaded");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // Graceful stop finishes the open stream.
    mock.set("good", Fault::SlowTokens { ms: 80 });
    let b = json!({"model": "mock/good", "stream": true, "messages": [{"role": "user", "content": "hi"}]});
    let mut r = http.post(format!("{}/v1/chat/completions", l.api)).bearer_auth(&secret).json(&b).send().await.unwrap();
    r.chunk().await.unwrap();
    let mut c = l.child.take().unwrap();
    assert!(Command::new("kill").args(["-TERM", &c.id().to_string()]).status().unwrap().success());
    assert!(r.text().await.unwrap().contains("[DONE]"));
    assert_eq!(c.wait().unwrap().code(), Some(0));
    assert!(l.offline(&["database", "restore", "b.db", "--yes"]).status.success());
    assert!(l.offline(&["doctor"]).status.success());
    std::fs::write(&p, "[server]\nlisten = 1").unwrap();
    assert_eq!(l.offline(&["config", "validate"]).status.code(), Some(3));
}
