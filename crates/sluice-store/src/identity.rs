//! Tenants, users, and API keys.

use crate::budget::name;
use crate::db::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sluice_core::json::{hex, sha256_hex};
use subtle::ConstantTimeEq;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    SuperAdmin,
    TenantAdmin,
    Operator,
    Developer,
    Auditor,
    Viewer,
}

impl std::str::FromStr for Role {
    type Err = StoreError;
    fn from_str(s: &str) -> Result<Self, StoreError> {
        crate::budget::parse_name(s).map_err(|_| StoreError::Conflict(format!("unknown role {s:?}")))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct KeyOptions {
    pub team: Option<String>,
    pub project: Option<String>,
    /// Empty grants everything the role allows. Values: inference, tools, admin.
    pub scopes: Vec<String>,
    /// Globs over `provider/model`; empty allows all.
    pub allow_models: Vec<String>,
    pub free_only: bool,
    pub requests_per_minute: Option<u32>,
    pub max_concurrency: Option<u32>,
    pub ip_allowlist: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApiKey {
    pub id: String,
    pub tenant: String,
    pub user: Option<String>,
    pub name: String,
    pub role: Role,
    #[serde(skip)]
    pub hash: String,
    pub options: KeyOptions,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

impl ApiKey {
    /// Constant-time check of a presented key against the stored digest.
    pub fn verify(&self, presented: &str) -> bool {
        sha256_hex(presented.as_bytes()).as_bytes().ct_eq(self.hash.as_bytes()).into()
    }
    pub fn active(&self, now: i64) -> bool {
        self.revoked_at.is_none_or(|t| t > now) && self.expires_at.is_none_or(|t| t > now)
    }
}

const PREFIX: &str = "sk-sluice-";

/// Extracts the public identifier from `sk-sluice-<id>-<secret>`.
pub fn key_id(key: &str) -> Option<&str> {
    let (id, secret) = key.strip_prefix(PREFIX)?.split_once('-')?;
    (id.len() == 16 && secret.len() == 64).then_some(id)
}

/// Generates `(id, full key)` with 256 bits of secret entropy. High entropy is
/// why a fast digest, rather than a password hash, is appropriate at rest.
pub fn generate_key() -> Result<(String, String), StoreError> {
    let mut b = [0u8; 40];
    getrandom::fill(&mut b).map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))?;
    let id = hex(&b[..8]);
    let full = format!("{PREFIX}{id}-{}", hex(&b[8..]));
    Ok((id, full))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewKey {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_tenant")]
    pub tenant: String,
    #[serde(default)]
    pub user: Option<String>,
    pub role: Role,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub options: KeyOptions,
}
fn default_tenant() -> String {
    "default".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantRow {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRow {
    pub id: String,
    pub tenant: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub team: Option<String>,
    pub role: Role,
    #[serde(default = "yes")]
    pub enabled: bool,
}
fn yes() -> bool {
    true
}

fn insert_key(c: &Connection, n: &NewKey, now: i64) -> Result<(ApiKey, String), StoreError> {
    let tenant: Option<bool> = c.query_row("SELECT enabled FROM tenants WHERE id=?1", [&n.tenant], |r| r.get(0)).optional()?;
    if tenant.is_none() {
        return Err(StoreError::NotFound(format!("tenant {:?}", n.tenant)));
    }
    if let Some(u) = &n.user {
        let t: Option<String> = c.query_row("SELECT tenant FROM users WHERE id=?1", [u], |r| r.get(0)).optional()?;
        if t.as_deref() != Some(&n.tenant) {
            return Err(StoreError::NotFound(format!("user {u:?} in tenant {:?}", n.tenant)));
        }
    }
    let (id, full) = generate_key()?;
    let k = ApiKey {
        id,
        tenant: n.tenant.clone(),
        user: n.user.clone(),
        name: n.name.clone(),
        role: n.role,
        hash: sha256_hex(full.as_bytes()),
        options: n.options.clone(),
        created_at: now,
        expires_at: n.expires_at,
        revoked_at: None,
    };
    c.execute(
        "INSERT INTO api_keys(id,tenant,user_id,name,role,hash,options,created_at,expires_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![k.id, k.tenant, k.user, k.name, name(&k.role), k.hash, serde_json::to_string(&k.options)?, now, k.expires_at],
    )?;
    Ok((k, full))
}

fn load_keys(c: &Connection) -> Result<Vec<ApiKey>, StoreError> {
    let mut st =
        c.prepare("SELECT id,tenant,user_id,name,role,hash,options,created_at,expires_at,revoked_at FROM api_keys ORDER BY created_at")?;
    let mut rows = st.query([])?;
    let mut out = vec![];
    while let Some(r) = rows.next()? {
        out.push(ApiKey {
            id: r.get(0)?,
            tenant: r.get(1)?,
            user: r.get(2)?,
            name: r.get(3)?,
            role: r.get::<_, String>(4)?.parse()?,
            hash: r.get(5)?,
            options: serde_json::from_str(&r.get::<_, String>(6)?)?,
            created_at: r.get(7)?,
            expires_at: r.get(8)?,
            revoked_at: r.get(9)?,
        });
    }
    Ok(out)
}

/// Everything authentication needs, loaded in one consistent read.
#[derive(Debug, Clone, Default)]
pub struct IdentitySnapshot {
    pub tenants: Vec<TenantRow>,
    pub users: Vec<UserRow>,
    pub keys: Vec<ApiKey>,
}

impl Store {
    pub async fn identities(&self) -> Result<IdentitySnapshot, StoreError> {
        self.read(|c| {
            let tx = c.unchecked_transaction()?;
            let tenants = tx
                .prepare("SELECT id,display_name,enabled FROM tenants ORDER BY id")?
                .query_map([], |r| Ok(TenantRow { id: r.get(0)?, display_name: r.get(1)?, enabled: r.get(2)? }))?
                .collect::<Result<_, _>>()?;
            let mut users = vec![];
            {
                let mut st = tx.prepare("SELECT id,tenant,display_name,team,role,enabled FROM users ORDER BY id")?;
                let mut rows = st.query([])?;
                while let Some(r) = rows.next()? {
                    users.push(UserRow {
                        id: r.get(0)?,
                        tenant: r.get(1)?,
                        display_name: r.get(2)?,
                        team: r.get(3)?,
                        role: r.get::<_, String>(4)?.parse()?,
                        enabled: r.get(5)?,
                    });
                }
            }
            Ok(IdentitySnapshot { tenants, users, keys: load_keys(&tx)? })
        })
        .await
    }

    pub async fn put_tenant(&self, t: TenantRow, now: i64) -> Result<(), StoreError> {
        if t.id.is_empty() || !t.id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) {
            return Err(StoreError::Conflict("tenant id must be alphanumeric with - _ .".into()));
        }
        self.write(move |c| {
            c.execute(
                "INSERT INTO tenants(id,display_name,enabled,created_at) VALUES (?1,?2,?3,?4)
                 ON CONFLICT(id) DO UPDATE SET display_name=excluded.display_name, enabled=excluded.enabled",
                params![t.id, t.display_name, t.enabled, now],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn put_user(&self, u: UserRow, now: i64) -> Result<(), StoreError> {
        self.write(move |c| {
            let existing: Option<String> = c.query_row("SELECT tenant FROM users WHERE id=?1", [&u.id], |r| r.get(0)).optional()?;
            if existing.is_some_and(|t| t != u.tenant) {
                return Err(StoreError::Conflict(format!("user {:?} belongs to another tenant", u.id)));
            }
            let ok: Option<i64> = c.query_row("SELECT 1 FROM tenants WHERE id=?1", [&u.tenant], |r| r.get(0)).optional()?;
            if ok.is_none() {
                return Err(StoreError::NotFound(format!("tenant {:?}", u.tenant)));
            }
            c.execute(
                "INSERT INTO users(id,tenant,display_name,team,role,enabled,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(id) DO UPDATE SET display_name=excluded.display_name, team=excluded.team, role=excluded.role, enabled=excluded.enabled",
                params![u.id, u.tenant, u.display_name, u.team, name(&u.role), u.enabled, now],
            )?;
            Ok(())
        })
        .await
    }

    /// Returns the key and its only plaintext copy.
    pub async fn create_key(&self, n: NewKey, now: i64) -> Result<(ApiKey, String), StoreError> {
        self.write(move |c| insert_key(c, &n, now)).await
    }

    /// `tenant` limits the operation to that tenant's keys.
    pub async fn revoke_key(&self, id: String, tenant: Option<String>, now: i64) -> Result<bool, StoreError> {
        self.write(move |c| {
            Ok(c.execute(
                "UPDATE api_keys SET revoked_at=?2 WHERE id=?1 AND (revoked_at IS NULL OR revoked_at>?2) AND (?3 IS NULL OR tenant=?3)",
                params![id, now, tenant],
            )? > 0)
        })
        .await
    }

    /// Issues a replacement and revokes the old key after `grace_ms`.
    pub async fn rotate_key(&self, id: String, tenant: Option<String>, grace_ms: i64, now: i64) -> Result<(ApiKey, String), StoreError> {
        self.write(move |c| {
            let old = load_keys(c)?
                .into_iter()
                .find(|k| k.id == id && k.active(now) && tenant.as_ref().is_none_or(|t| *t == k.tenant))
                .ok_or_else(|| StoreError::NotFound(format!("active key {id}")))?;
            let n = NewKey {
                name: old.name,
                tenant: old.tenant,
                user: old.user,
                role: old.role,
                expires_at: old.expires_at,
                options: old.options,
            };
            let (k, full) = insert_key(c, &n, now)?;
            c.execute("UPDATE api_keys SET revoked_at=?2, replaced_by=?3 WHERE id=?1", params![id, now + grace_ms.max(0), k.id])?;
            Ok((k, full))
        })
        .await
    }
}
