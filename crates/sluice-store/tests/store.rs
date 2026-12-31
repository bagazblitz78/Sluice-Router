use proptest::prelude::*;
use sluice_config::{LimitRule, Metric, Scope, ToolRisk, Window};
use sluice_core::{Money, Pricing, Usage};
use sluice_store::*;
use std::path::PathBuf;
use std::sync::Arc;

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(sluice_core::new_id("sluice-store-test"));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn db(&self) -> PathBuf {
        self.0.join("t.db")
    }
    fn open(&self) -> Store {
        let mut o = StoreOptions::new(self.db());
        o.full_sync = false;
        Store::open(o).unwrap()
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const NOW: i64 = 1_780_000_000_000;

fn policy(limits: Vec<(Scope, Window, Metric, i64)>) -> Arc<BudgetPolicy> {
    Arc::new(BudgetPolicy {
        enabled: true,
        tz: "Asia/Jakarta".parse().unwrap(),
        limits: limits
            .into_iter()
            .enumerate()
            .map(|(i, (scope, window, metric, value))| Limit {
                id: format!("l{i}"),
                scope,
                entity: "*".into(),
                window,
                metric,
                value,
                hard: true,
            })
            .collect(),
        warn_percent: 80,
        ttl_ms: 60_000,
    })
}

/// A reservation costing exactly `nanos`.
fn res(id: &str, req: &str, tenant: &str, nanos: i64) -> Reserve {
    Reserve {
        id: id.into(),
        attempt: 1,
        purpose: "completion",
        dims: Dims {
            request: req.into(),
            tenant: tenant.into(),
            user: Some("u".into()),
            provider: "p".into(),
            model: "p/m".into(),
            ..Default::default()
        },
        pricing: Pricing { per_request: Money(nanos), ..Pricing::FREE },
        max_input: 10,
        max_output: 10,
        tool_result_tokens: 0,
        free_only: false,
    }
}
const USED: Usage = Usage { input: 5, output: 5, cached_input: 0, cache_write: 0, reasoning: 0 };

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_reservations_cannot_oversubscribe() {
    let t = Tmp::new();
    let s = t.open();
    let p = policy(vec![(Scope::Global, Window::Day, Metric::Cost, 1000)]);
    let barrier = Arc::new(tokio::sync::Barrier::new(100));
    let tasks: Vec<_> = (0..100)
        .map(|i| {
            let (s, p, b) = (s.clone(), p.clone(), barrier.clone());
            tokio::spawn(async move {
                b.wait().await;
                s.reserve(p, res(&format!("r{i}"), &format!("q{i}"), "a", 30), NOW).await.unwrap().is_ok()
            })
        })
        .collect();
    let mut ok = 0;
    for h in tasks {
        ok += h.await.unwrap() as i64;
    }
    assert_eq!(ok, 33);
    assert!(s.verify_counters().await.unwrap().is_empty());
}

#[tokio::test]
async fn multi_scope_reservation_is_atomic() {
    let t = Tmp::new();
    let s = t.open();
    // The tenant limit fails, so the global counter must not move.
    let p = policy(vec![(Scope::Global, Window::Day, Metric::Cost, 1000), (Scope::Tenant, Window::Day, Metric::Cost, 50)]);
    assert!(s.reserve(p.clone(), res("a", "q", "t1", 60), NOW).await.unwrap().is_err());
    let st = s.budget_status(p.clone(), NOW).await.unwrap();
    assert!(st.iter().all(|b| b.used + b.held == 0));
    // Tenants have separate allowances.
    assert!(s.reserve(p.clone(), res("b", "q", "t1", 50), NOW).await.unwrap().is_ok());
    assert!(s.reserve(p.clone(), res("c", "q", "t2", 50), NOW).await.unwrap().is_ok());
    assert!(s.reserve(p, res("d", "q", "t1", 1), NOW).await.unwrap().is_err());
}

#[tokio::test]
async fn settlement_is_idempotent_and_uncertain_stays_counted() {
    let t = Tmp::new();
    let s = t.open();
    let p = policy(vec![(Scope::Global, Window::Day, Metric::Cost, 100)]);
    for id in ["a", "b"] {
        s.reserve(p.clone(), res(id, "q", "t", 40), NOW).await.unwrap().unwrap();
    }
    assert_eq!(s.resolve("a".into(), Outcome::Actual(USED), NOW).await.unwrap(), Some(Money(40)));
    assert_eq!(s.resolve("a".into(), Outcome::Actual(USED), NOW).await.unwrap(), None);
    assert_eq!(s.resolve("a".into(), Outcome::Release, NOW).await.unwrap(), None);
    s.resolve("b".into(), Outcome::Uncertain("client left".into()), NOW).await.unwrap();
    assert!(s.reserve(p.clone(), res("c", "q", "t", 40), NOW).await.unwrap().is_err());
    // Releasing the uncertain charge frees the budget; it cannot be done twice.
    assert!(s.reconcile("b".into(), None, "op".into(), NOW).await.unwrap());
    assert!(!s.reconcile("b".into(), Some(Money(1)), "op".into(), NOW).await.unwrap());
    assert!(s.reserve(p, res("d", "q", "t", 40), NOW).await.unwrap().is_ok());
    assert!(s.verify_counters().await.unwrap().is_empty());
}

#[tokio::test]
async fn records_survive_restart_and_inflight_becomes_uncertain() {
    let t = Tmp::new();
    let p = policy(vec![(Scope::Global, Window::Day, Metric::Cost, 100)]);
    {
        let s = t.open();
        s.reserve(p.clone(), res("done", "q", "t", 30), NOW).await.unwrap().unwrap();
        s.resolve("done".into(), Outcome::Actual(USED), NOW).await.unwrap();
        s.reserve(p.clone(), res("inflight", "q", "t", 50), NOW).await.unwrap().unwrap();
    }
    let s = t.open();
    assert_eq!(s.recover_reservations(NOW + 1).await.unwrap(), 1);
    assert_eq!(s.unresolved(10).await.unwrap()[0].state, "uncertain");
    assert!(s.reserve(p.clone(), res("x", "q", "t", 30), NOW + 2).await.unwrap().is_err());
    assert!(s.reserve(p.clone(), res("y", "q", "t", 20), NOW + 2).await.unwrap().is_ok());
    // A late settlement from an uncertain state is still accepted once.
    assert_eq!(s.resolve("inflight".into(), Outcome::Actual(USED), NOW + 3).await.unwrap(), Some(Money(50)));
    // charge_max converts expired unknowns into charges.
    s.resolve("y".into(), Outcome::Uncertain("?".into()), NOW + 3).await.unwrap();
    assert_eq!(s.sweep_reservations(true, NOW + 120_000).await.unwrap(), (0, 1));
    assert!(s.unresolved(10).await.unwrap().is_empty());
    assert!(s.verify_counters().await.unwrap().is_empty());
}

#[tokio::test]
async fn limits_added_later_count_existing_spend_and_windows_reset() {
    let t = Tmp::new();
    let s = t.open();
    let none = policy(vec![]);
    s.reserve(none.clone(), res("a", "q", "t", 90), NOW).await.unwrap().unwrap();
    s.put_budget(
        LimitRule {
            scope: Scope::Tenant,
            id: "t".into(),
            window: Window::Day,
            metric: Metric::Cost,
            limit: "0.0000001".into(),
            hard: true,
        },
        NOW,
    )
    .await
    .unwrap();
    let Err(Denied::Limit(h)) = s.reserve(none.clone(), res("b", "q", "t", 20), NOW).await.unwrap() else { panic!() };
    assert_eq!((h.used, h.limit), (90, 100));
    assert!(s.reserve(none.clone(), res("c", "q", "other", 20), NOW).await.unwrap().is_ok());
    let next_day = h.resets_at_ms.unwrap();
    assert!(s.reserve(none, res("d", "q", "t", 20), next_day).await.unwrap().is_ok());
}

#[tokio::test]
async fn freeze_and_free_only_block_paid_attempts() {
    let t = Tmp::new();
    let s = t.open();
    let p = policy(vec![]);
    s.set_freeze(Some("incident".into())).await.unwrap();
    assert!(matches!(s.reserve(p.clone(), res("a", "q", "t", 1), NOW).await.unwrap(), Err(Denied::Frozen(_))));
    assert!(s.reserve(p.clone(), res("b", "q", "t", 0), NOW).await.unwrap().is_ok());
    s.set_freeze(None).await.unwrap();
    let mut r = res("c", "q", "t", 1);
    r.free_only = true;
    assert_eq!(s.reserve(p, r, NOW).await.unwrap().unwrap_err(), Denied::PaidForbidden);
}

#[tokio::test]
async fn request_scope_covers_all_attempts() {
    let t = Tmp::new();
    let s = t.open();
    let p = policy(vec![(Scope::Request, Window::Total, Metric::Cost, 100)]);
    s.reserve(p.clone(), res("a", "q1", "t", 60), NOW).await.unwrap().unwrap();
    s.resolve("a".into(), Outcome::Uncertain("timeout".into()), NOW).await.unwrap();
    assert!(s.reserve(p.clone(), res("b", "q1", "t", 60), NOW).await.unwrap().is_err(), "a retry must not exceed the request limit");
    assert!(s.reserve(p, res("c", "q2", "t", 60), NOW).await.unwrap().is_ok());
}

#[tokio::test]
async fn keys_verify_revoke_and_rotate() {
    let t = Tmp::new();
    let s = t.open();
    s.put_tenant(TenantRow { id: "default".into(), display_name: "".into(), enabled: true }, NOW).await.unwrap();
    let n = NewKey {
        name: "k".into(),
        tenant: "default".into(),
        user: None,
        role: Role::Developer,
        expires_at: None,
        options: Default::default(),
    };
    let (k, full) = s.create_key(n.clone(), NOW).await.unwrap();
    assert_eq!(key_id(&full), Some(k.id.as_str()));
    assert!(k.verify(&full) && !k.verify(&format!("{full}x")));
    let raw = std::fs::read(t.db()).unwrap();
    let wal = std::fs::read(format!("{}-wal", t.db().display())).unwrap_or_default();
    assert!(![raw, wal].concat().windows(full.len()).any(|w| w == full.as_bytes()), "plaintext key must never be stored");

    let (new, _) = s.rotate_key(k.id.clone(), None, 1000, NOW).await.unwrap();
    let keys = s.identities().await.unwrap().keys;
    let old = keys.iter().find(|x| x.id == k.id).unwrap();
    assert!(old.active(NOW + 999) && !old.active(NOW + 1000));
    assert!(!s.revoke_key(new.id.clone(), Some("elsewhere".into()), NOW).await.unwrap());
    assert!(s.revoke_key(new.id.clone(), None, NOW).await.unwrap());
    let missing = NewKey { tenant: "ghost".into(), ..n };
    assert!(matches!(s.create_key(missing, NOW).await, Err(StoreError::NotFound(_))));
}

#[tokio::test]
async fn audit_chain_detects_tampering_and_survives_rotation() {
    let t = Tmp::new();
    let s = t.open();
    let k = AuditKeys::open(&t.0.join("audit.key")).unwrap();
    for i in 0..3 {
        s.audit(&k, NOW + i, "root", "t", "key.create", "k", serde_json::json!({ "i": i })).await.unwrap();
    }
    k.rotate().unwrap();
    s.audit(&k, NOW, "root", "t", "x", "y", serde_json::json!({})).await.unwrap();
    let reopened = AuditKeys::open(&t.0.join("audit.key")).unwrap();
    assert!(s.audit_verify(&reopened).await.unwrap().valid);
    s.write(|c| Ok(c.execute("UPDATE audit SET actor='mallory' WHERE seq=2", [])?)).await.unwrap();
    assert_eq!(s.audit_verify(&k).await.unwrap().first_bad_seq, Some(2));
    s.write(|c| Ok(c.execute("DELETE FROM audit WHERE seq=2", [])?)).await.unwrap();
    assert_eq!(s.audit_verify(&k).await.unwrap().first_bad_seq, Some(3));
}

#[tokio::test]
async fn approvals_bind_arguments_and_use_count() {
    let t = Tmp::new();
    let s = t.open();
    let i = |args: &str, fp: &str| ToolInvocation {
        tenant: "t".into(),
        user: "u".into(),
        session: "s".into(),
        tool: "fs__delete".into(),
        args_hash: args.into(),
        fingerprint: fp.into(),
    };
    let id = s.request_approval(i("h1", "f1"), serde_json::json!({}), ToolRisk::Destructive, 1000, NOW).await.unwrap();
    assert_eq!(s.consume_approval(i("h1", "f1"), NOW).await.unwrap(), None, "pending is not approved");
    s.decide_approval(id.clone(), None, true, 1, 1000, "admin".into(), NOW).await.unwrap();
    assert_eq!(s.consume_approval(i("h2", "f1"), NOW).await.unwrap(), None, "modified arguments");
    assert_eq!(s.consume_approval(i("h1", "f2"), NOW).await.unwrap(), None, "modified schema");
    assert_eq!(s.consume_approval(ToolInvocation { user: "v".into(), ..i("h1", "f1") }, NOW).await.unwrap(), None, "other user");
    assert_eq!(s.consume_approval(i("h1", "f1"), NOW + 1000).await.unwrap(), None, "expired");
    assert_eq!(s.consume_approval(i("h1", "f1"), NOW).await.unwrap(), Some(id));
    assert_eq!(s.consume_approval(i("h1", "f1"), NOW).await.unwrap(), None, "single use");
}

#[tokio::test]
async fn tool_idempotency_never_reexecutes() {
    let t = Tmp::new();
    let s = t.open();
    let i = ToolInvocation {
        tenant: "t".into(),
        user: "u".into(),
        session: "s".into(),
        tool: "x".into(),
        args_hash: "h".into(),
        fingerprint: "f".into(),
    };
    let BeginExecution::Started(_) = s.begin_execution(i.clone(), None, Some("k".into()), NOW).await.unwrap() else { panic!() };
    assert_eq!(s.recover_executions().await.unwrap(), 1);
    assert_eq!(
        s.begin_execution(i.clone(), None, Some("k".into()), NOW).await.unwrap(),
        BeginExecution::Replay { state: "uncertain".into(), result: None }
    );
    let other = ToolInvocation { args_hash: "h2".into(), ..i };
    assert!(matches!(s.begin_execution(other, None, Some("k".into()), NOW).await, Err(StoreError::Conflict(_))));
}

#[tokio::test]
async fn backup_restore_and_instance_lock() {
    let t = Tmp::new();
    let bak = t.0.join("b.db");
    {
        let s = t.open();
        s.set_freeze(Some("before".into())).await.unwrap();
        backup_file(&t.db(), &bak).unwrap();
        assert!(backup_file(&t.db(), &bak).is_err(), "must not overwrite");
        s.set_freeze(None).await.unwrap();
        assert!(s.integrity_check().await.unwrap().is_empty());
    }
    let lock = InstanceLock::acquire(&t.db()).unwrap();
    assert!(restore_file(&bak, &t.db()).is_err(), "refuses while a gateway runs");
    drop(lock);
    assert!(restore_file(&bak, &t.db()).unwrap().unwrap().exists());
    assert_eq!(t.open().freeze_reason().await.unwrap().as_deref(), Some("before"));
}

#[tokio::test]
async fn failed_job_rolls_back_alone() {
    let t = Tmp::new();
    let s = t.open();
    let bad = s.write(|c| {
        c.execute("INSERT INTO meta VALUES('a','1')", [])?;
        Err::<(), _>(StoreError::Conflict("no".into()))
    });
    let good = s.write(|c| Ok(c.execute("INSERT INTO meta VALUES('b','1')", [])?));
    let (b, g) = tokio::join!(bad, good);
    assert!(b.is_err() && g.is_ok());
    let n: i64 = s.read(|c| Ok(c.query_row("SELECT count(*) FROM meta", [], |r| r.get(0))?)).await.unwrap();
    assert_eq!(n, 1);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]
    /// Random interleavings never exceed a hard limit, and counters always
    /// match the ledger.
    #[test]
    fn budget_model(ops in proptest::collection::vec((0u8..5, 0usize..12, 0i64..400, 0i64..3), 1..60)) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let t = Tmp::new();
            let s = t.open();
            let p = policy(vec![
                (Scope::Global, Window::Day, Metric::Cost, 1000),
                (Scope::Tenant, Window::Hour, Metric::Cost, 700),
                (Scope::Request, Window::Total, Metric::TotalTokens, 60),
            ]);
            let mut n = 0;
            for (op, target, amount, dt) in ops {
                let now = NOW + dt * 1_800_000;
                let id = format!("r{target}");
                match op {
                    0 | 1 => {
                        let _ = s.reserve(p.clone(), res(&format!("r{n}"), &format!("q{}", target % 3), if target % 2 == 0 { "a" } else { "b" }, amount), now).await.unwrap();
                        n += 1;
                    }
                    2 => { let _ = s.resolve(id, Outcome::Actual(USED), now).await; }
                    3 => { let _ = s.resolve(id, Outcome::Release, now).await; }
                    _ => { let _ = s.resolve(id, Outcome::Uncertain("x".into()), now).await; }
                }
                for b in s.budget_status(p.clone(), now).await.unwrap() {
                    assert!(b.used + b.held <= b.limit.value, "{b:?}");
                }
            }
            assert_eq!(s.verify_counters().await.unwrap(), Vec::<String>::new());
        });
    }
}
