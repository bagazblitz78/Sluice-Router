//! Request history, configuration versions, tool state, and small key/value data.

use crate::budget::{name, parse_name};
use crate::db::{Store, StoreError};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;
use sluice_config::ToolRisk;
use sluice_core::{Money, new_id};

#[derive(Debug, Clone, Serialize)]
pub struct RequestRow {
    pub id: String,
    pub trace_id: String,
    pub at: i64,
    pub tenant: String,
    pub user: Option<String>,
    pub api_key: Option<String>,
    pub session: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub status: String,
    pub error_code: Option<String>,
    pub cost: Money,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub duration_ms: i64,
    pub ttft_ms: Option<i64>,
    pub detail: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionRow {
    pub id: String,
    pub tenant: String,
    pub first_at: i64,
    pub last_at: i64,
    pub requests: i64,
    pub cost: Money,
    pub tokens: i64,
    pub model: Option<String>,
    pub state: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigVersion {
    pub version: i64,
    pub checksum: String,
    pub origin: String,
    pub actor: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Approval {
    pub id: String,
    pub tenant: String,
    pub user: String,
    pub session: String,
    pub tool: String,
    pub arguments: Value,
    pub args_hash: String,
    pub fingerprint: String,
    pub risk: ToolRisk,
    pub status: String,
    pub max_uses: i64,
    pub uses: i64,
    pub created_at: i64,
    pub expires_at: i64,
    pub decided_by: Option<String>,
}

/// Identity of one exact tool invocation. Approvals match on every field.
#[derive(Debug, Clone)]
pub struct ToolInvocation {
    pub tenant: String,
    pub user: String,
    pub session: String,
    pub tool: String,
    pub args_hash: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolSchemaRow {
    pub server: String,
    pub tool: String,
    pub fingerprint: String,
    pub definition: Value,
    pub pending_fingerprint: Option<String>,
    pub pending_definition: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BeginExecution {
    Started(String),
    /// The idempotency key was used before; the tool must not run again.
    Replay {
        state: String,
        result: Option<String>,
    },
}

const REQ_COLS: &str = "id,trace_id,at,tenant,user_id,api_key,session,model,provider,status,error_code,cost,input_tokens,output_tokens,duration_ms,ttft_ms,detail";

fn request_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RequestRow> {
    Ok(RequestRow {
        id: r.get(0)?,
        trace_id: r.get(1)?,
        at: r.get(2)?,
        tenant: r.get(3)?,
        user: r.get(4)?,
        api_key: r.get(5)?,
        session: r.get(6)?,
        model: r.get(7)?,
        provider: r.get(8)?,
        status: r.get(9)?,
        error_code: r.get(10)?,
        cost: Money(r.get(11)?),
        input_tokens: r.get(12)?,
        output_tokens: r.get(13)?,
        duration_ms: r.get(14)?,
        ttft_ms: r.get(15)?,
        detail: serde_json::from_str(&r.get::<_, String>(16)?).unwrap_or(Value::Null),
    })
}

fn approval_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Approval> {
    let risk: String = r.get(8)?;
    Ok(Approval {
        id: r.get(0)?,
        tenant: r.get(1)?,
        user: r.get(2)?,
        session: r.get(3)?,
        tool: r.get(4)?,
        arguments: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or(Value::Null),
        args_hash: r.get(6)?,
        fingerprint: r.get(7)?,
        risk: parse_name(&risk).unwrap_or(ToolRisk::Privileged),
        status: r.get(9)?,
        max_uses: r.get(10)?,
        uses: r.get(11)?,
        created_at: r.get(12)?,
        expires_at: r.get(13)?,
        decided_by: r.get(14)?,
    })
}
const APPROVAL_COLS: &str =
    "id,tenant,user_id,session,tool,arguments,args_hash,fingerprint,risk,status,max_uses,uses,created_at,expires_at,decided_by";

impl Store {
    /// Best-effort request summary plus session roll-up.
    pub fn record_request(&self, q: RequestRow, session_state: Option<Value>) -> Result<(), StoreError> {
        self.try_write(move |c| {
            c.prepare_cached(&format!(
                "INSERT OR REPLACE INTO requests({REQ_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)"
            ))?
            .execute(params![
                q.id,
                q.trace_id,
                q.at,
                q.tenant,
                q.user,
                q.api_key,
                q.session,
                q.model,
                q.provider,
                q.status,
                q.error_code,
                q.cost.0,
                q.input_tokens,
                q.output_tokens,
                q.duration_ms,
                q.ttft_ms,
                q.detail.to_string()
            ])?;
            if let Some(s) = &q.session {
                c.prepare_cached(
                    "INSERT INTO sessions(id,tenant,first_at,last_at,requests,cost,tokens,model,state) VALUES (?1,?2,?3,?3,1,?4,?5,?6,?7)
                     ON CONFLICT(tenant,id) DO UPDATE SET last_at=excluded.last_at, requests=requests+1, cost=cost+excluded.cost,
                       tokens=tokens+excluded.tokens, model=coalesce(excluded.model,model), state=excluded.state",
                )?
                .execute(params![
                    s,
                    q.tenant,
                    q.at,
                    q.cost.0,
                    q.input_tokens + q.output_tokens,
                    q.model,
                    session_state.unwrap_or(Value::Object(Default::default())).to_string()
                ])?;
            }
            Ok(())
        })
    }

    pub async fn requests(
        &self,
        tenant: Option<String>,
        status: Option<String>,
        before: i64,
        limit: u32,
    ) -> Result<Vec<RequestRow>, StoreError> {
        self.read(move |c| {
            let mut st = c.prepare(&format!(
                "SELECT {REQ_COLS} FROM requests WHERE at<?1 AND (?2 IS NULL OR tenant=?2) AND (?3 IS NULL OR status=?3) ORDER BY at DESC LIMIT ?4"
            ))?;
            Ok(st.query_map(params![before, tenant, status, limit], request_row)?.collect::<Result<_, _>>()?)
        })
        .await
    }

    /// Finds a request by request ID or trace ID.
    pub async fn request(&self, id: String, tenant: Option<String>) -> Result<Option<RequestRow>, StoreError> {
        self.read(move |c| {
            Ok(c.query_row(
                &format!("SELECT {REQ_COLS} FROM requests WHERE (id=?1 OR trace_id=?1) AND (?2 IS NULL OR tenant=?2) LIMIT 1"),
                params![id, tenant],
                request_row,
            )
            .optional()?)
        })
        .await
    }

    pub async fn sessions(&self, tenant: Option<String>, limit: u32) -> Result<Vec<SessionRow>, StoreError> {
        self.read(move |c| {
            let mut st = c.prepare("SELECT id,tenant,first_at,last_at,requests,cost,tokens,model,state FROM sessions WHERE (?1 IS NULL OR tenant=?1) ORDER BY last_at DESC LIMIT ?2")?;
            let rows = st.query_map(params![tenant, limit], |r| {
                Ok(SessionRow {
                    id: r.get(0)?,
                    tenant: r.get(1)?,
                    first_at: r.get(2)?,
                    last_at: r.get(3)?,
                    requests: r.get(4)?,
                    cost: Money(r.get(5)?),
                    tokens: r.get(6)?,
                    model: r.get(7)?,
                    state: serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or(Value::Null),
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
    }

    pub async fn put_fixture(&self, request_id: String, tenant: String, sealed: Vec<u8>, now: i64) -> Result<(), StoreError> {
        self.write(move |c| {
            c.execute(
                "INSERT OR REPLACE INTO replay_fixtures(request_id,tenant,at,sealed) VALUES (?1,?2,?3,?4)",
                params![request_id, tenant, now, sealed],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn fixture(&self, request_id: String) -> Result<Option<(String, Vec<u8>)>, StoreError> {
        self.read(move |c| {
            Ok(c.query_row("SELECT tenant,sealed FROM replay_fixtures WHERE request_id=?1", [request_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?)
        })
        .await
    }

    pub async fn record_config(
        &self,
        checksum: String,
        source: String,
        origin: String,
        actor: String,
        now: i64,
    ) -> Result<i64, StoreError> {
        self.write(move |c| {
            let last: Option<(i64, String)> = c
                .query_row("SELECT version,checksum FROM config_versions ORDER BY version DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            if let Some((v, s)) = last
                && s == checksum
            {
                return Ok(v);
            }
            c.execute(
                "INSERT INTO config_versions(checksum,source,origin,actor,created_at) VALUES (?1,?2,?3,?4,?5)",
                params![checksum, source, origin, actor, now],
            )?;
            Ok(c.last_insert_rowid())
        })
        .await
    }

    pub async fn config_history(&self, limit: u32) -> Result<Vec<ConfigVersion>, StoreError> {
        self.read(move |c| {
            let mut st =
                c.prepare("SELECT version,checksum,origin,actor,created_at FROM config_versions ORDER BY version DESC LIMIT ?1")?;
            let rows = st.query_map([limit], |r| {
                Ok(ConfigVersion { version: r.get(0)?, checksum: r.get(1)?, origin: r.get(2)?, actor: r.get(3)?, created_at: r.get(4)? })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
    }

    pub async fn config_source(&self, version: i64) -> Result<Option<String>, StoreError> {
        self.read(move |c| Ok(c.query_row("SELECT source FROM config_versions WHERE version=?1", [version], |r| r.get(0)).optional()?))
            .await
    }

    pub async fn set_override(&self, kind: &'static str, id: String, value: Option<String>, now: i64) -> Result<(), StoreError> {
        self.write(move |c| {
            match value {
                Some(v) => c.execute(
                    "INSERT INTO overrides(kind,id,value,updated_at) VALUES (?1,?2,?3,?4) ON CONFLICT(kind,id) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                    params![kind, id, v, now],
                )?,
                None => c.execute("DELETE FROM overrides WHERE kind=?1 AND id=?2", params![kind, id])?,
            };
            Ok(())
        })
        .await
    }

    pub async fn overrides(&self) -> Result<Vec<(String, String, String)>, StoreError> {
        self.read(|c| {
            Ok(c.prepare("SELECT kind,id,value FROM overrides")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?)
        })
        .await
    }

    /// Replaces the last known discovery result for a provider.
    pub async fn save_discovered(&self, provider: String, models: Vec<(String, Value)>, now: i64) -> Result<(), StoreError> {
        self.write(move |c| {
            c.execute("DELETE FROM discovered_models WHERE provider=?1", [&provider])?;
            for (id, info) in &models {
                c.execute(
                    "INSERT OR REPLACE INTO discovered_models(provider,id,info,seen_at) VALUES (?1,?2,?3,?4)",
                    params![provider, id, info.to_string(), now],
                )?;
            }
            Ok(())
        })
        .await
    }

    pub async fn load_discovered(&self) -> Result<Vec<(String, String, Value)>, StoreError> {
        self.read(|c| {
            Ok(c.prepare("SELECT provider,id,info FROM discovered_models")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or(Value::Null))))?
                .collect::<Result<_, _>>()?)
        })
        .await
    }

    pub async fn record_pricing(&self, checksum: String, prices: Value, now: i64) -> Result<(), StoreError> {
        self.write(move |c| {
            c.execute(
                "INSERT OR IGNORE INTO pricing_versions(checksum,prices,created_at) VALUES (?1,?2,?3)",
                params![checksum, prices.to_string(), now],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn pricing_versions(&self) -> Result<Vec<Value>, StoreError> {
        self.read(|c| {
            Ok(c.prepare("SELECT checksum,prices,created_at FROM pricing_versions ORDER BY created_at DESC LIMIT 50")?
                .query_map([], |r| {
                    let p: String = r.get(1)?;
                    Ok(serde_json::json!({"checksum": r.get::<_, String>(0)?, "created_at": r.get::<_, i64>(2)?, "prices": serde_json::from_str::<Value>(&p).unwrap_or(Value::Null)}))
                })?
                .collect::<Result<_, _>>()?)
        })
        .await
    }

    pub async fn cache_get(&self, key: String, now: i64) -> Result<Option<Vec<u8>>, StoreError> {
        self.read(move |c| {
            Ok(c.query_row("SELECT value FROM cache_entries WHERE key=?1 AND expires_at>?2", params![key, now], |r| r.get(0)).optional()?)
        })
        .await
    }

    pub fn cache_put(&self, key: String, value: Vec<u8>, expires_at: i64) -> Result<(), StoreError> {
        self.try_write(move |c| {
            c.execute("INSERT OR REPLACE INTO cache_entries(key,value,expires_at) VALUES (?1,?2,?3)", params![key, value, expires_at])?;
            Ok(())
        })
    }

    pub async fn cache_clear(&self) -> Result<usize, StoreError> {
        self.write(|c| Ok(c.execute("DELETE FROM cache_entries", [])?)).await
    }

    // ---- tools -------------------------------------------------------------

    /// Records a discovered tool. First sight pins it; a later difference is
    /// parked as pending. Returns whether the tool is usable as pinned.
    pub async fn observe_tool(
        &self,
        server: String,
        tool: String,
        fingerprint: String,
        definition: Value,
        now: i64,
    ) -> Result<bool, StoreError> {
        self.write(move |c| {
            let known: Option<String> =
                c.query_row("SELECT fingerprint FROM tool_schemas WHERE server=?1 AND tool=?2", params![server, tool], |r| r.get(0)).optional()?;
            match known {
                None => {
                    c.execute(
                        "INSERT INTO tool_schemas(server,tool,fingerprint,definition,updated_at) VALUES (?1,?2,?3,?4,?5)",
                        params![server, tool, fingerprint, definition.to_string(), now],
                    )?;
                    Ok(true)
                }
                Some(f) if f == fingerprint => {
                    c.execute(
                        "UPDATE tool_schemas SET pending_fingerprint=NULL,pending_definition=NULL WHERE server=?1 AND tool=?2 AND pending_fingerprint IS NOT NULL",
                        params![server, tool],
                    )?;
                    Ok(true)
                }
                Some(_) => {
                    c.execute(
                        "UPDATE tool_schemas SET pending_fingerprint=?3,pending_definition=?4,updated_at=?5 WHERE server=?1 AND tool=?2",
                        params![server, tool, fingerprint, definition.to_string(), now],
                    )?;
                    Ok(false)
                }
            }
        })
        .await
    }

    /// Accepts a drifted schema as the new pin.
    pub async fn accept_tool_schema(&self, server: String, tool: String, now: i64) -> Result<bool, StoreError> {
        self.write(move |c| {
            Ok(c.execute(
                "UPDATE tool_schemas SET fingerprint=pending_fingerprint,definition=pending_definition,pending_fingerprint=NULL,pending_definition=NULL,updated_at=?3
                 WHERE server=?1 AND tool=?2 AND pending_fingerprint IS NOT NULL",
                params![server, tool, now],
            )? > 0)
        })
        .await
    }

    pub async fn tool_schemas(&self) -> Result<Vec<ToolSchemaRow>, StoreError> {
        self.read(|c| {
            let j = |s: String| serde_json::from_str(&s).unwrap_or(Value::Null);
            Ok(c.prepare(
                "SELECT server,tool,fingerprint,definition,pending_fingerprint,pending_definition FROM tool_schemas ORDER BY server,tool",
            )?
            .query_map([], |r| {
                Ok(ToolSchemaRow {
                    server: r.get(0)?,
                    tool: r.get(1)?,
                    fingerprint: r.get(2)?,
                    definition: j(r.get(3)?),
                    pending_fingerprint: r.get(4)?,
                    pending_definition: r.get::<_, Option<String>>(5)?.map(j),
                })
            })?
            .collect::<Result<_, _>>()?)
        })
        .await
    }

    /// Creates a pending approval, or returns the open one for the same call.
    pub async fn request_approval(
        &self,
        i: ToolInvocation,
        arguments: Value,
        risk: ToolRisk,
        ttl_ms: i64,
        now: i64,
    ) -> Result<String, StoreError> {
        self.write(move |c| {
            let open: Option<String> = c
                .query_row(
                    "SELECT id FROM approvals WHERE tenant=?1 AND user_id=?2 AND session=?3 AND tool=?4 AND args_hash=?5 AND fingerprint=?6 AND status='pending' AND expires_at>?7",
                    params![i.tenant, i.user, i.session, i.tool, i.args_hash, i.fingerprint, now],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = open {
                return Ok(id);
            }
            let id = new_id("apr");
            c.execute(
                "INSERT INTO approvals(id,tenant,user_id,session,tool,arguments,args_hash,fingerprint,risk,status,created_at,expires_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'pending',?10,?11)",
                params![id, i.tenant, i.user, i.session, i.tool, arguments.to_string(), i.args_hash, i.fingerprint, name(&risk), now, now + ttl_ms],
            )?;
            Ok(id)
        })
        .await
    }

    pub async fn decide_approval(
        &self,
        id: String,
        tenant: Option<String>,
        approve: bool,
        max_uses: i64,
        ttl_ms: i64,
        actor: String,
        now: i64,
    ) -> Result<Approval, StoreError> {
        self.write(move |c| {
            let n = c.execute(
                "UPDATE approvals SET status=?2,max_uses=?3,expires_at=?4,decided_by=?5,decided_at=?6
                 WHERE id=?1 AND status='pending' AND expires_at>?6 AND (?7 IS NULL OR tenant=?7)",
                params![id, if approve { "approved" } else { "rejected" }, max_uses.max(1), now + ttl_ms, actor, now, tenant],
            )?;
            if n == 0 {
                return Err(StoreError::NotFound(format!("pending approval {id}")));
            }
            Ok(c.query_row(&format!("SELECT {APPROVAL_COLS} FROM approvals WHERE id=?1"), [&id], approval_row)?)
        })
        .await
    }

    /// Atomically spends one authorized use matching this exact invocation.
    pub async fn consume_approval(&self, i: ToolInvocation, now: i64) -> Result<Option<String>, StoreError> {
        self.write(move |c| {
            Ok(c.query_row(
                "UPDATE approvals SET uses=uses+1 WHERE id = (
                   SELECT id FROM approvals WHERE tenant=?1 AND user_id=?2 AND session=?3 AND tool=?4 AND args_hash=?5 AND fingerprint=?6
                     AND status='approved' AND uses<max_uses AND expires_at>?7 ORDER BY expires_at LIMIT 1)
                 RETURNING id",
                params![i.tenant, i.user, i.session, i.tool, i.args_hash, i.fingerprint, now],
                |r| r.get(0),
            )
            .optional()?)
        })
        .await
    }

    pub async fn approvals(&self, tenant: Option<String>, limit: u32) -> Result<Vec<Approval>, StoreError> {
        self.read(move |c| {
            let mut st = c.prepare(&format!(
                "SELECT {APPROVAL_COLS} FROM approvals WHERE (?1 IS NULL OR tenant=?1) ORDER BY created_at DESC LIMIT ?2"
            ))?;
            Ok(st.query_map(params![tenant, limit], approval_row)?.collect::<Result<_, _>>()?)
        })
        .await
    }

    /// Durably records intent before a tool runs.
    pub async fn begin_execution(
        &self,
        i: ToolInvocation,
        approval: Option<String>,
        idempotency: Option<String>,
        now: i64,
    ) -> Result<BeginExecution, StoreError> {
        self.write(move |c| {
            if let Some(k) = &idempotency {
                let prior: Option<(String, Option<String>, String)> = c
                    .query_row(
                        "SELECT state,result,args_hash FROM tool_executions WHERE tenant=?1 AND user_id=?2 AND tool=?3 AND idempotency_key=?4",
                        params![i.tenant, i.user, i.tool, k],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                if let Some((state, result, hash)) = prior {
                    if hash != i.args_hash {
                        return Err(StoreError::Conflict("idempotency key was used with different arguments".into()));
                    }
                    return Ok(BeginExecution::Replay { state, result });
                }
            }
            let id = new_id("exe");
            c.execute(
                "INSERT INTO tool_executions(id,tenant,user_id,session,tool,args_hash,approval_id,idempotency_key,state,started_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'started',?9)",
                params![id, i.tenant, i.user, i.session, i.tool, i.args_hash, approval, idempotency, now],
            )?;
            Ok(BeginExecution::Started(id))
        })
        .await
    }

    pub async fn finish_execution(&self, id: String, state: &'static str, result: Option<String>, now: i64) -> Result<(), StoreError> {
        self.write(move |c| {
            c.execute(
                "UPDATE tool_executions SET state=?2,result=?3,finished_at=?4 WHERE id=?1 AND state='started'",
                params![id, state, result, now],
            )?;
            Ok(())
        })
        .await
    }

    /// Executions interrupted by a crash have an unknown outcome.
    pub async fn recover_executions(&self) -> Result<usize, StoreError> {
        self.write(|c| Ok(c.execute("UPDATE tool_executions SET state='uncertain' WHERE state='started'", [])?)).await
    }

    /// Deletes expired data. Unresolved reservations and audit entries stay.
    pub async fn cleanup(&self, retention_ms: i64, ledger_ms: i64, now: i64) -> Result<usize, StoreError> {
        self.write(move |c| {
            let old = now - retention_ms;
            let ledger = now - ledger_ms.max(retention_ms);
            let mut n = c.execute("DELETE FROM requests WHERE at<?1", [old])?;
            n += c.execute("DELETE FROM sessions WHERE last_at<?1", [old])?;
            n += c.execute("DELETE FROM replay_fixtures WHERE at<?1", [old])?;
            n += c.execute("DELETE FROM agent_runs WHERE updated_at<?1", [old])?;
            n += c.execute("DELETE FROM cache_entries WHERE expires_at<?1", [now])?;
            n += c.execute("DELETE FROM approvals WHERE expires_at<?1", [old])?;
            n += c.execute("DELETE FROM tool_executions WHERE started_at<?1 AND state<>'started'", [old])?;
            // Request counters are finished once the request can no longer retry.
            n += c.execute(
                "DELETE FROM counters WHERE substr(dim,1,8)='request:' AND NOT EXISTS (
                   SELECT 1 FROM reservations r WHERE r.request_id=substr(dim,9) AND r.created_at>?1)",
                [now - 86_400_000],
            )?;
            n += c.execute("DELETE FROM counters WHERE win_end<?1", [ledger])?;
            // Lifetime ("total") counters need the full ledger to stay provable,
            // so rows are only pruned when no such counter exists.
            let lifetime: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM counters WHERE win='total' AND substr(dim,1,8)<>'request:')", [], |r| r.get(0))?;
            if !lifetime {
                c.execute("DELETE FROM ledger WHERE reservation_id IN (SELECT id FROM reservations WHERE created_at<?1 AND state IN ('settled','released'))", [ledger])?;
                n += c.execute("DELETE FROM reservations WHERE created_at<?1 AND state IN ('settled','released')", [ledger])?;
            }
            Ok(n)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn put_agent_run(
        &self,
        id: String,
        tenant: String,
        user: String,
        status: &'static str,
        detail: Value,
        sealed: Vec<u8>,
        now: i64,
    ) -> Result<(), StoreError> {
        self.write(move |c| {
            c.execute(
                "INSERT INTO agent_runs(id,tenant,user_id,status,detail,sealed,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?7)
                 ON CONFLICT(id) DO UPDATE SET status=?4, detail=?5, sealed=?6, updated_at=?7",
                params![id, tenant, user, status, detail.to_string(), sealed, now],
            )?;
            Ok(())
        })
        .await
    }

    /// Atomically claims a paused run, so two resumes cannot both proceed.
    pub async fn claim_agent_run(&self, id: String, tenant: String, user: String, now: i64) -> Result<Option<Vec<u8>>, StoreError> {
        self.write(move |c| {
            Ok(c.query_row(
                "UPDATE agent_runs SET status='running', updated_at=?4 WHERE id=?1 AND tenant=?2 AND user_id=?3 AND status='approval_required' RETURNING sealed",
                params![id, tenant, user, now],
                |r| r.get(0),
            )
            .optional()?)
        })
        .await
    }

    pub async fn agent_run(&self, id: String, tenant: String, user: String) -> Result<Option<Value>, StoreError> {
        self.read(move |c| {
            let row = c
                .query_row(
                    "SELECT status,detail FROM agent_runs WHERE id=?1 AND tenant=?2 AND user_id=?3",
                    params![id, tenant, user],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?;
            Ok(row.map(|(status, d)| {
                let mut v: Value = serde_json::from_str(&d).unwrap_or_default();
                v["status"] = status.into();
                v
            }))
        })
        .await
    }

    pub async fn fixtures(&self, tenant: Option<String>, limit: u32) -> Result<Vec<(String, String, i64)>, StoreError> {
        self.read(move |c| {
            let mut st =
                c.prepare("SELECT request_id,tenant,at FROM replay_fixtures WHERE ?1 IS NULL OR tenant=?1 ORDER BY at DESC LIMIT ?2")?;
            Ok(st.query_map(params![tenant, limit], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?)
        })
        .await
    }
}
