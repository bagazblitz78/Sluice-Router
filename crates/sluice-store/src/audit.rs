//! Tamper-evident audit log: each entry's MAC covers the previous MAC, so
//! edits, deletions, and reordering are detectable by anyone with the keys.

use crate::db::{Store, StoreError};
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;
use sluice_core::Secret;
use sluice_core::json::hex;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Signing keys, newest last. Stored outside the database so that write access
/// to the database alone is not enough to forge history.
#[derive(Clone)]
pub struct AuditKeys {
    path: PathBuf,
    keys: Arc<RwLock<Vec<(String, Secret)>>>,
}

impl AuditKeys {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let me = Self { path: path.to_path_buf(), keys: Default::default() };
        if path.exists() {
            let mut keys = vec![];
            for line in std::fs::read_to_string(path)?.lines().filter(|l| !l.is_empty()) {
                let (id, k) = line.split_once(':').ok_or_else(|| StoreError::Corrupt("audit key file".into()))?;
                keys.push((id.to_string(), Secret::new(k)));
            }
            *me.keys.write().unwrap_or_else(|p| p.into_inner()) = keys;
        }
        if me.keys.read().unwrap_or_else(|p| p.into_inner()).is_empty() {
            me.rotate()?;
        }
        Ok(me)
    }

    /// Appends a new signing key; old keys remain for verification.
    pub fn rotate(&self) -> Result<String, StoreError> {
        use std::io::Write;
        let mut b = [0u8; 40];
        getrandom::fill(&mut b).map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))?;
        let (id, key) = (hex(&b[..8]), hex(&b[8..]));
        let mut o = std::fs::OpenOptions::new();
        o.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(&self.path)?;
        writeln!(f, "{id}:{key}")?;
        f.sync_all()?;
        self.keys.write().unwrap_or_else(|p| p.into_inner()).push((id.clone(), Secret::new(key)));
        Ok(id)
    }

    fn mac(&self, id: Option<&str>, data: &str) -> Option<(String, String)> {
        let keys = self.keys.read().unwrap_or_else(|p| p.into_inner());
        let (id, k) = match id {
            Some(id) => keys.iter().find(|(i, _)| i == id)?,
            None => keys.last()?,
        };
        let mut m = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(k.expose().as_bytes()).ok()?;
        m.update(data.as_bytes());
        Some((id.clone(), hex(&m.finalize().into_bytes())))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    pub seq: i64,
    pub at: i64,
    pub actor: String,
    pub tenant: String,
    pub action: String,
    pub target: String,
    pub detail: Value,
    pub key_id: String,
    pub mac: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditVerdict {
    pub entries: i64,
    pub valid: bool,
    pub first_bad_seq: Option<i64>,
    pub reason: Option<String>,
    /// Compare with an externally stored copy to detect truncation.
    pub head_mac: String,
}

const GENESIS: &str = "genesis";

fn signed(prev: &str, seq: i64, at: i64, f: [&str; 5]) -> String {
    // JSON array encoding is unambiguous whatever the fields contain.
    serde_json::json!([prev, seq, at, f[0], f[1], f[2], f[3], f[4]]).to_string()
}

pub(crate) fn append(
    c: &Connection,
    k: &AuditKeys,
    at: i64,
    actor: &str,
    tenant: &str,
    action: &str,
    target: &str,
    detail: &Value,
) -> Result<AuditEntry, StoreError> {
    let last: Option<(i64, String)> = c
        .prepare_cached("SELECT seq,mac FROM audit ORDER BY seq DESC LIMIT 1")?
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let (seq, prev) = last.map_or((1, GENESIS.to_string()), |(s, m)| (s + 1, m));
    let d = detail.to_string();
    let (key_id, mac) = k
        .mac(None, &signed(&prev, seq, at, [actor, tenant, action, target, &d]))
        .ok_or_else(|| StoreError::Corrupt("no audit key".into()))?;
    c.prepare_cached("INSERT INTO audit(seq,at,actor,tenant,action,target,detail,key_id,mac) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)")?
        .execute(params![seq, at, actor, tenant, action, target, d, key_id, mac])?;
    Ok(AuditEntry {
        seq,
        at,
        actor: actor.into(),
        tenant: tenant.into(),
        action: action.into(),
        target: target.into(),
        detail: detail.clone(),
        key_id,
        mac,
    })
}

impl Store {
    pub async fn audit(
        &self,
        k: &AuditKeys,
        at: i64,
        actor: &str,
        tenant: &str,
        action: &str,
        target: &str,
        detail: Value,
    ) -> Result<AuditEntry, StoreError> {
        let (k, a, t, ac, ta) = (k.clone(), actor.to_string(), tenant.to_string(), action.to_string(), target.to_string());
        self.write(move |c| append(c, &k, at, &a, &t, &ac, &ta, &detail)).await
    }

    pub async fn audit_list(&self, tenant: Option<String>, before: i64, limit: u32) -> Result<Vec<AuditEntry>, StoreError> {
        self.read(move |c| {
            let mut st = c.prepare(
                "SELECT seq,at,actor,tenant,action,target,detail,key_id,mac FROM audit WHERE seq<?1 AND (?2 IS NULL OR tenant=?2) ORDER BY seq DESC LIMIT ?3",
            )?;
            let rows = st.query_map(params![before, tenant, limit], |r| {
                Ok(AuditEntry {
                    seq: r.get(0)?,
                    at: r.get(1)?,
                    actor: r.get(2)?,
                    tenant: r.get(3)?,
                    action: r.get(4)?,
                    target: r.get(5)?,
                    detail: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
                    key_id: r.get(7)?,
                    mac: r.get(8)?,
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
    }

    pub async fn audit_verify(&self, k: &AuditKeys) -> Result<AuditVerdict, StoreError> {
        let k = k.clone();
        self.read(move |c| {
            let mut st = c.prepare("SELECT seq,at,actor,tenant,action,target,detail,key_id,mac FROM audit ORDER BY seq")?;
            let mut rows = st.query([])?;
            let (mut prev, mut n) = (GENESIS.to_string(), 0i64);
            let bad = |seq, n, why: &str, head: String| AuditVerdict {
                entries: n,
                valid: false,
                first_bad_seq: Some(seq),
                reason: Some(why.into()),
                head_mac: head,
            };
            while let Some(r) = rows.next()? {
                let seq: i64 = r.get(0)?;
                let s: Vec<String> = (2..9).map(|i| r.get(i)).collect::<Result<_, _>>()?;
                if seq != n + 1 {
                    return Ok(bad(seq, n, "sequence gap", prev));
                }
                let Some((_, mac)) = k.mac(Some(&s[5]), &signed(&prev, seq, r.get(1)?, [&s[0], &s[1], &s[2], &s[3], &s[4]])) else {
                    return Ok(bad(seq, n, "unknown signing key", prev));
                };
                if mac != s[6] {
                    return Ok(bad(seq, n, "entry does not match its signature", prev));
                }
                prev = mac;
                n = seq;
            }
            Ok(AuditVerdict { entries: n, valid: true, first_bad_seq: None, reason: None, head_mac: prev })
        })
        .await
    }
}
