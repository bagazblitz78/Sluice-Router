//! Reservation-based budget accounting.
//!
//! Every upstream attempt holds a reservation for its maximum exposure before
//! it is dispatched. Counters are keyed by dimension (`tenant:acme`), metric,
//! and window, and always equal the sum of the matching reservation rows.

use crate::db::{Store, StoreError};
use crate::window::window_bounds;
use chrono_tz::Tz;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sluice_config::{LimitRule, Metric, Scope, Window};
use sluice_core::{ErrorKind, GatewayError, Money, Pricing, Usage, new_id};
use std::sync::Arc;

/// Who and what an attempt is charged to.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Dims {
    pub request: String,
    pub tenant: String,
    pub team: Option<String>,
    pub project: Option<String>,
    pub user: Option<String>,
    pub api_key: Option<String>,
    pub session: Option<String>,
    pub conversation: Option<String>,
    pub provider: String,
    pub model: String,
}

const SCOPES: [Scope; 11] = [
    Scope::Global,
    Scope::Tenant,
    Scope::Team,
    Scope::Project,
    Scope::User,
    Scope::ApiKey,
    Scope::Session,
    Scope::Conversation,
    Scope::Provider,
    Scope::Model,
    Scope::Request,
];

impl Dims {
    pub fn entity(&self, s: Scope) -> Option<&str> {
        match s {
            Scope::Global => Some("*"),
            Scope::Tenant => Some(&self.tenant),
            Scope::Team => self.team.as_deref(),
            Scope::Project => self.project.as_deref(),
            Scope::User => self.user.as_deref(),
            Scope::ApiKey => self.api_key.as_deref(),
            Scope::Session => self.session.as_deref(),
            Scope::Conversation => self.conversation.as_deref(),
            Scope::Provider => Some(&self.provider),
            Scope::Model => Some(&self.model),
            Scope::Request => Some(&self.request),
        }
    }

    /// Entities with the same name in different tenants stay separate.
    pub fn key(&self, s: Scope) -> Option<String> {
        let e = self.entity(s)?;
        Some(match s {
            Scope::Team | Scope::Project | Scope::User | Scope::Session | Scope::Conversation => {
                format!("{}:{}/{e}", name(&s), self.tenant)
            }
            _ => format!("{}:{e}", name(&s)),
        })
    }
}

fn column(s: Scope) -> Option<&'static str> {
    Some(match s {
        Scope::Global => return None,
        Scope::Tenant => "tenant",
        Scope::Team => "team",
        Scope::Project => "project",
        Scope::User => "user_id",
        Scope::ApiKey => "api_key",
        Scope::Session => "session",
        Scope::Conversation => "conversation",
        Scope::Provider => "provider",
        Scope::Model => "model",
        Scope::Request => "request_id",
    })
}

fn metric_column(m: Metric) -> &'static str {
    match m {
        Metric::Cost => "cost",
        Metric::InputTokens => "input_tokens",
        Metric::OutputTokens => "output_tokens",
        Metric::CachedTokens => "cached_tokens",
        Metric::ReasoningTokens => "reasoning_tokens",
        Metric::TotalTokens => "total_tokens",
        Metric::ToolResultTokens => "tool_result_tokens",
    }
}

/// snake_case name of a unit enum variant.
pub(crate) fn name<T: Serialize>(t: &T) -> String {
    serde_json::to_value(t).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
}
pub(crate) fn parse_name<T: for<'de> Deserialize<'de>>(s: &str) -> Result<T, StoreError> {
    serde_json::from_value(serde_json::Value::String(s.into())).map_err(|e| StoreError::Corrupt(e.to_string()))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Limit {
    pub id: String,
    pub scope: Scope,
    pub entity: String,
    pub window: Window,
    pub metric: Metric,
    /// Nano-units for cost, tokens otherwise.
    pub value: i64,
    pub hard: bool,
}

impl Limit {
    pub fn from_rule(id: String, r: &LimitRule) -> Result<Self, String> {
        let value = if r.metric == Metric::Cost {
            r.limit.parse::<Money>().map_err(|e| e.to_string())?.0
        } else {
            r.limit.parse::<i64>().map_err(|e| e.to_string())?
        };
        if value < 0 {
            return Err("limit must not be negative".into());
        }
        Ok(Self { id, scope: r.scope, entity: r.id.clone(), window: r.window, metric: r.metric, value, hard: r.hard })
    }

    /// Limits implied by the configuration file.
    pub fn from_config(b: &sluice_config::Budget) -> Vec<Limit> {
        let mut out = vec![];
        let mut add = |id: &str, scope, window, v: Option<Money>| {
            if let Some(v) = v {
                out.push(Limit {
                    id: format!("config:{id}"),
                    scope,
                    entity: "*".into(),
                    window,
                    metric: Metric::Cost,
                    value: v.0,
                    hard: true,
                });
            }
        };
        add("hourly_limit", Scope::Global, Window::Hour, b.hourly_limit);
        add("daily_limit", Scope::Global, Window::Day, b.daily_limit);
        add("weekly_limit", Scope::Global, Window::Week, b.weekly_limit);
        add("monthly_limit", Scope::Global, Window::Month, b.monthly_limit);
        add("request_limit", Scope::Request, Window::Total, b.request_limit);
        add("session_limit", Scope::Session, Window::Total, b.session_limit);
        // Validation has already rejected malformed rules.
        out.extend(b.limits.iter().enumerate().filter_map(|(i, r)| Limit::from_rule(format!("config:limits[{i}]"), r).ok()));
        out
    }
}

#[derive(Debug, Clone)]
pub struct Reserve {
    pub id: String,
    pub attempt: u32,
    /// completion | repair | summarize | embedding | hedge
    pub purpose: &'static str,
    pub dims: Dims,
    pub pricing: Pricing,
    pub max_input: u64,
    pub max_output: u64,
    pub tool_result_tokens: u64,
    pub free_only: bool,
}

impl Reserve {
    pub fn exposure(&self) -> Money {
        self.pricing.max_exposure(self.max_input, self.max_output)
    }
}

/// Policy shared by every reservation; rebuilt when configuration changes.
#[derive(Debug, Clone)]
pub struct BudgetPolicy {
    pub enabled: bool,
    pub tz: Tz,
    pub limits: Vec<Limit>,
    pub warn_percent: u8,
    pub ttl_ms: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LimitHit {
    pub limit_id: String,
    pub scope: Scope,
    pub window: Window,
    pub metric: Metric,
    pub limit: i64,
    pub used: i64,
    pub requested: i64,
    pub resets_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Denied {
    Limit(LimitHit),
    Frozen(String),
    PaidForbidden,
}

impl Denied {
    pub fn to_error(&self, now_ms: i64) -> GatewayError {
        match self {
            Denied::Frozen(r) => GatewayError::new(ErrorKind::SpendingFrozen, format!("spending is frozen: {r}")),
            Denied::PaidForbidden => GatewayError::new(ErrorKind::BudgetExceeded, "this request may only use free models"),
            Denied::Limit(h) => {
                let f = |v: i64| if h.metric == Metric::Cost { Money(v).to_string() } else { v.to_string() };
                GatewayError::new(
                    ErrorKind::BudgetExceeded,
                    format!(
                        "{} {} budget for {} would be exceeded: limit {}, used or reserved {}, this attempt needs up to {}",
                        name(&h.window),
                        name(&h.metric),
                        name(&h.scope),
                        f(h.limit),
                        f(h.used),
                        f(h.requested)
                    ),
                )
                .retry_after(h.resets_at_ms.map(|t| ((t - now_ms).max(0) as u64).div_ceil(1000)))
                .details(serde_json::to_value(h).unwrap_or_default())
            }
        }
    }
}

/// A granted reservation, with any soft limits or thresholds it crossed.
#[derive(Debug, Clone)]
pub struct Granted {
    pub id: String,
    pub cost: Money,
    pub warnings: Vec<LimitHit>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Provider reported usage.
    Actual(Usage),
    /// Completed without a usage report; amounts are Sluice's own count.
    Estimated(Usage),
    /// Certainly not billed.
    Release,
    /// Possibly billed; keep the full reservation counted.
    Uncertain(String),
}

fn amounts(cost: Money, u: &Usage, tool: u64) -> [(Metric, i64); 7] {
    let i = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    [
        (Metric::Cost, cost.0),
        (Metric::InputTokens, i(u.input)),
        (Metric::OutputTokens, i(u.output)),
        (Metric::CachedTokens, i(u.cached_input)),
        (Metric::ReasoningTokens, i(u.reasoning)),
        (Metric::TotalTokens, i(u.total())),
        (Metric::ToolResultTokens, i(tool)),
    ]
}

fn value(a: &[(Metric, i64); 7], m: Metric) -> i64 {
    a.iter().find(|(k, _)| *k == m).map_or(0, |(_, v)| *v)
}

/// Loads a counter, materializing it from reservations on first use.
fn counter(c: &Connection, d: &Dims, scope: Scope, dim: &str, metric: Metric, win: Window, bounds: (i64, i64)) -> Result<i64, StoreError> {
    let (mn, wn) = (name(&metric), name(&win));
    let found: Option<i64> = c
        .prepare_cached("SELECT used + held FROM counters WHERE dim=?1 AND metric=?2 AND win=?3 AND win_start=?4")?
        .query_row(params![dim, mn, wn, bounds.0], |r| r.get(0))
        .optional()?;
    if let Some(v) = found {
        return Ok(v);
    }
    let col = metric_column(metric);
    let mut sql = format!(
        "SELECT coalesce(sum(CASE WHEN state='settled' THEN {col} ELSE 0 END),0),
                coalesce(sum(CASE WHEN state IN ('held','uncertain') THEN {col} ELSE 0 END),0)
         FROM reservations WHERE created_at >= ?1 AND created_at < ?2"
    );
    let entity = d.entity(scope).unwrap_or("*");
    let row = |r: &rusqlite::Row<'_>| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?));
    let (used, held) = match column(scope) {
        None => c.prepare_cached(&sql)?.query_row(params![bounds.0, bounds.1], row)?,
        Some(k) => {
            sql.push_str(&format!(" AND {k} = ?3 AND (tenant = ?4 OR ?5)"));
            let any_tenant = matches!(scope, Scope::ApiKey | Scope::Provider | Scope::Model | Scope::Request | Scope::Tenant);
            c.prepare_cached(&sql)?.query_row(params![bounds.0, bounds.1, entity, d.tenant, any_tenant], row)?
        }
    };
    c.prepare_cached("INSERT INTO counters(dim,metric,win,win_start,win_end,used,held) VALUES (?1,?2,?3,?4,?5,?6,?7)")?
        .execute(params![dim, mn, wn, bounds.0, bounds.1, used, held])?;
    Ok(used + held)
}

/// Applies deltas to every materialized counter covering this attempt.
fn bump(c: &Connection, d: &Dims, at: i64, used: &[(Metric, i64); 7], held: &[(Metric, i64); 7]) -> Result<(), StoreError> {
    let mut find = c.prepare_cached("SELECT DISTINCT metric FROM counters WHERE dim=?1 AND win_start<=?2 AND win_end>?2")?;
    let mut upd =
        c.prepare_cached("UPDATE counters SET used=used+?3, held=held+?4 WHERE dim=?1 AND metric=?2 AND win_start<=?5 AND win_end>?5")?;
    for s in SCOPES {
        let Some(dim) = d.key(s) else { continue };
        let metrics: Vec<String> = find.query_map(params![dim, at], |r| r.get(0))?.collect::<Result<_, _>>()?;
        for m in metrics {
            let metric: Metric = parse_name(&m)?;
            upd.execute(params![dim, m, value(used, metric), value(held, metric), at])?;
        }
    }
    Ok(())
}

pub(crate) fn db_limits(c: &Connection) -> Result<Vec<Limit>, StoreError> {
    let mut st = c.prepare_cached("SELECT id,scope,entity,win,metric,value,hard FROM budgets ORDER BY id")?;
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get(5)?,
            r.get(6)?,
        ))
    })?;
    let mut out = vec![];
    for r in rows {
        let (id, s, entity, w, m, value, hard) = r?;
        out.push(Limit { id, scope: parse_name(&s)?, entity, window: parse_name(&w)?, metric: parse_name(&m)?, value, hard });
    }
    Ok(out)
}

fn reserve(c: &Connection, p: &BudgetPolicy, r: &Reserve, now: i64) -> Result<Result<Granted, Denied>, StoreError> {
    let cost = r.exposure();
    let freeze: Option<String> =
        c.prepare_cached("SELECT value FROM meta WHERE key='spending_freeze'")?.query_row([], |x| x.get(0)).optional()?;
    if cost > Money::ZERO {
        if let Some(reason) = freeze {
            return Ok(Err(Denied::Frozen(reason)));
        }
        if r.free_only {
            return Ok(Err(Denied::PaidForbidden));
        }
    }
    let bound = Usage { input: r.max_input, output: r.max_output, cached_input: r.max_input, reasoning: r.max_output, cache_write: 0 };
    let amt = amounts(cost, &bound, r.tool_result_tokens);
    let mut warnings = vec![];
    if p.enabled {
        for l in p.limits.iter().cloned().chain(db_limits(c)?) {
            let (Some(entity), Some(dim)) = (r.dims.entity(l.scope), r.dims.key(l.scope)) else { continue };
            if l.entity != "*" && l.entity != entity {
                continue;
            }
            let bounds = window_bounds(l.window, now, p.tz);
            let used = counter(c, &r.dims, l.scope, &dim, l.metric, l.window, bounds)?;
            let requested = value(&amt, l.metric);
            let after = used.saturating_add(requested);
            let hit = || LimitHit {
                limit_id: l.id.clone(),
                scope: l.scope,
                window: l.window,
                metric: l.metric,
                limit: l.value,
                used,
                requested,
                resets_at_ms: (bounds.1 != i64::MAX).then_some(bounds.1),
            };
            if after > l.value && l.hard && requested > 0 {
                return Ok(Err(Denied::Limit(hit())));
            }
            if after as i128 * 100 >= l.value as i128 * p.warn_percent as i128 && requested > 0 {
                warnings.push(hit());
            }
        }
    }
    let d = &r.dims;
    c.prepare_cached(
        "INSERT INTO reservations(id,request_id,attempt,purpose,tenant,team,project,user_id,api_key,session,conversation,provider,model,
           state,pricing,cost,input_tokens,output_tokens,cached_tokens,reasoning_tokens,total_tokens,tool_result_tokens,reserved_cost,created_at,expires_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,'held',?14,?15,?16,?17,?18,?19,?20,?21,?15,?22,?23)",
    )?
    .execute(params![
        r.id,
        d.request,
        r.attempt,
        r.purpose,
        d.tenant,
        d.team,
        d.project,
        d.user,
        d.api_key,
        d.session,
        d.conversation,
        d.provider,
        d.model,
        serde_json::to_string(&r.pricing)?,
        cost.0,
        value(&amt, Metric::InputTokens),
        value(&amt, Metric::OutputTokens),
        value(&amt, Metric::CachedTokens),
        value(&amt, Metric::ReasoningTokens),
        value(&amt, Metric::TotalTokens),
        value(&amt, Metric::ToolResultTokens),
        now,
        now + p.ttl_ms,
    ])?;
    journal(c, &r.id, "reserve", cost, None, "gateway", now)?;
    bump(c, d, now, &amounts(Money::ZERO, &Usage::default(), 0), &amt)?;
    Ok(Ok(Granted { id: r.id.clone(), cost, warnings }))
}

fn journal(c: &Connection, id: &str, kind: &str, cost: Money, note: Option<&str>, actor: &str, at: i64) -> Result<(), StoreError> {
    c.prepare_cached("INSERT INTO ledger(reservation_id,kind,cost,note,actor,at) VALUES (?1,?2,?3,?4,?5,?6)")?
        .execute(params![id, kind, cost.0, note, actor, at])?;
    Ok(())
}

/// One reservation row as exposed to operators.
#[derive(Debug, Clone, Serialize)]
pub struct ReservationRow {
    pub id: String,
    pub request_id: String,
    pub attempt: u32,
    pub purpose: String,
    pub tenant: String,
    pub provider: String,
    pub model: String,
    pub state: String,
    pub cost: Money,
    pub reserved_cost: Money,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub estimated: bool,
    pub note: Option<String>,
    pub created_at: i64,
}

/// Resolves a reservation. Returns the final cost, or `None` when it was
/// already resolved (making settlement idempotent).
pub(crate) fn resolve(c: &Connection, id: &str, o: &Outcome, actor: &str, now: i64) -> Result<Option<Money>, StoreError> {
    let row = c
        .prepare_cached(
            "SELECT state,pricing,cost,input_tokens,output_tokens,cached_tokens,reasoning_tokens,total_tokens,tool_result_tokens,created_at,
                    request_id,tenant,team,project,user_id,api_key,session,conversation,provider,model FROM reservations WHERE id=?1",
        )?
        .query_row([id], |r| {
            let held = [
                (Metric::Cost, r.get(2)?),
                (Metric::InputTokens, r.get(3)?),
                (Metric::OutputTokens, r.get(4)?),
                (Metric::CachedTokens, r.get(5)?),
                (Metric::ReasoningTokens, r.get(6)?),
                (Metric::TotalTokens, r.get(7)?),
                (Metric::ToolResultTokens, r.get::<_, i64>(8)?),
            ];
            let d = Dims {
                request: r.get(10)?,
                tenant: r.get(11)?,
                team: r.get(12)?,
                project: r.get(13)?,
                user: r.get(14)?,
                api_key: r.get(15)?,
                session: r.get(16)?,
                conversation: r.get(17)?,
                provider: r.get(18)?,
                model: r.get(19)?,
            };
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, held, r.get::<_, i64>(9)?, d))
        })
        .optional()?;
    let Some((state, pricing, held, created, dims)) = row else {
        return Err(StoreError::NotFound(format!("reservation {id}")));
    };
    if state == "settled" || state == "released" {
        return Ok(None);
    }
    let tool = value(&held, Metric::ToolResultTokens) as u64;
    let (new_state, kind, amt, estimated, note) = match o {
        Outcome::Uncertain(n) => {
            if state == "held" {
                c.prepare_cached("UPDATE reservations SET state='uncertain', note=?2 WHERE id=?1")?.execute(params![id, n])?;
                journal(c, id, "uncertain", Money(value(&held, Metric::Cost)), Some(n), actor, now)?;
            }
            return Ok(Some(Money(value(&held, Metric::Cost))));
        }
        Outcome::Release => ("released", "release", amounts(Money::ZERO, &Usage::default(), 0), false, None),
        Outcome::Actual(u) | Outcome::Estimated(u) => {
            let p: Pricing = serde_json::from_str(&pricing)?;
            let est = matches!(o, Outcome::Estimated(_));
            ("settled", "settle", amounts(p.charge(u), u, tool), est, est.then_some("usage not reported by provider"))
        }
    };
    let cost = Money(value(&amt, Metric::Cost));
    c.prepare_cached(
        "UPDATE reservations SET state=?2,cost=?3,input_tokens=?4,output_tokens=?5,cached_tokens=?6,reasoning_tokens=?7,total_tokens=?8,
           tool_result_tokens=?9,estimated=?10,note=coalesce(?11,note),resolved_at=?12 WHERE id=?1",
    )?
    .execute(params![id, new_state, amt[0].1, amt[1].1, amt[2].1, amt[3].1, amt[4].1, amt[5].1, amt[6].1, estimated, note, now])?;
    journal(c, id, kind, cost, note, actor, now)?;
    bump(c, &dims, created, &amt, &held.map(|(m, v)| (m, -v)))?;
    Ok(Some(cost))
}

/// Settles an unresolved reservation for an exact operator-supplied amount.
fn reconcile_exact(c: &Connection, id: &str, cost: Money, actor: &str, now: i64) -> Result<bool, StoreError> {
    // Keep the conservative token counts; only the charge is known.
    let row: Option<(String, i64, i64, i64, i64)> = c
        .query_row("SELECT state,input_tokens,output_tokens,cached_tokens,reasoning_tokens FROM reservations WHERE id=?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    let Some((state, input, output, cached, reasoning)) = row else {
        return Err(StoreError::NotFound(format!("reservation {id}")));
    };
    if state == "settled" || state == "released" {
        return Ok(false);
    }
    let fixed = Pricing { per_request: cost, ..Pricing::FREE };
    c.execute("UPDATE reservations SET pricing=?2 WHERE id=?1", params![id, serde_json::to_string(&fixed)?])?;
    let u = Usage { input: input as u64, output: output as u64, cached_input: cached as u64, reasoning: reasoning as u64, cache_write: 0 };
    Ok(resolve(c, id, &Outcome::Actual(u), actor, now)?.is_some())
}

#[derive(Debug, Clone, Serialize)]
pub struct BudgetStatus {
    #[serde(flatten)]
    pub limit: Limit,
    pub entity_key: String,
    pub used: i64,
    pub held: i64,
    pub resets_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct UsageRow {
    pub group: String,
    pub attempts: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
    pub reasoning_tokens: i64,
    pub settled: Money,
    pub unresolved: Money,
}

impl Store {
    pub async fn reserve(&self, p: Arc<BudgetPolicy>, r: Reserve, now: i64) -> Result<Result<Granted, Denied>, StoreError> {
        self.write(move |c| reserve(c, &p, &r, now)).await
    }

    pub async fn resolve(&self, id: String, o: Outcome, now: i64) -> Result<Option<Money>, StoreError> {
        self.write(move |c| resolve(c, &id, &o, "gateway", now)).await
    }

    /// Startup recovery: attempts in flight when the process died have an
    /// unknown outcome and stay counted.
    pub async fn recover_reservations(&self, now: i64) -> Result<usize, StoreError> {
        self.mark_uncertain("state='held'", "gateway stopped before settlement", now).await
    }

    async fn mark_uncertain(&self, filter: &'static str, note: &'static str, now: i64) -> Result<usize, StoreError> {
        self.write(move |c| {
            let ids: Vec<String> = c
                .prepare(&format!("SELECT id FROM reservations WHERE state='held' AND {filter} AND created_at <= ?1"))?
                .query_map([now], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for id in &ids {
                resolve(c, id, &Outcome::Uncertain(note.into()), "recovery", now)?;
            }
            Ok(ids.len())
        })
        .await
    }

    /// Periodic sweep. Expired holds become uncertain; with `charge_max`,
    /// expired uncertain reservations are settled for the full bound.
    pub async fn sweep_reservations(&self, charge_max: bool, now: i64) -> Result<(usize, usize), StoreError> {
        let marked = self.mark_uncertain("expires_at < ?1", "reservation expired", now).await?;
        if !charge_max {
            return Ok((marked, 0));
        }
        let charged = self
            .write(move |c| {
                let rows: Vec<(String, i64)> = c
                    .prepare("SELECT id, cost FROM reservations WHERE state='uncertain' AND expires_at < ?1")?
                    .query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                for (id, cost) in &rows {
                    reconcile_exact(c, id, Money(*cost), "policy:charge_max", now)?;
                }
                Ok(rows.len())
            })
            .await?;
        Ok((marked, charged))
    }

    /// Operator reconciliation: `Some(amount)` settles, `None` releases.
    pub async fn reconcile(&self, id: String, amount: Option<Money>, actor: String, now: i64) -> Result<bool, StoreError> {
        self.write(move |c| match amount {
            Some(m) => reconcile_exact(c, &id, m, &actor, now),
            None => Ok(resolve(c, &id, &Outcome::Release, &actor, now)?.is_some()),
        })
        .await
    }

    pub async fn unresolved(&self, limit: u32) -> Result<Vec<ReservationRow>, StoreError> {
        self.reservations("state IN ('held','uncertain')", "", limit).await
    }

    pub async fn reservations_for_request(&self, request_id: &str) -> Result<Vec<ReservationRow>, StoreError> {
        self.reservations("request_id = ?1", request_id, 100).await
    }

    async fn reservations(&self, filter: &'static str, arg: &str, limit: u32) -> Result<Vec<ReservationRow>, StoreError> {
        let arg = arg.to_string();
        self.read(move |c| {
            let mut st = c.prepare(&format!(
                "SELECT id,request_id,attempt,purpose,tenant,provider,model,state,cost,reserved_cost,input_tokens,output_tokens,estimated,note,created_at
                 FROM reservations WHERE {filter} AND ?1 = ?1 ORDER BY created_at DESC, attempt LIMIT ?2"
            ))?;
            let rows = st.query_map(params![arg, limit], |r| {
                Ok(ReservationRow {
                    id: r.get(0)?,
                    request_id: r.get(1)?,
                    attempt: r.get(2)?,
                    purpose: r.get(3)?,
                    tenant: r.get(4)?,
                    provider: r.get(5)?,
                    model: r.get(6)?,
                    state: r.get(7)?,
                    cost: Money(r.get(8)?),
                    reserved_cost: Money(r.get(9)?),
                    input_tokens: r.get(10)?,
                    output_tokens: r.get(11)?,
                    estimated: r.get(12)?,
                    note: r.get(13)?,
                    created_at: r.get(14)?,
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
    }

    pub async fn set_freeze(&self, reason: Option<String>) -> Result<(), StoreError> {
        self.write(move |c| {
            match reason {
                Some(r) => {
                    c.execute("INSERT INTO meta(key,value) VALUES('spending_freeze',?1) ON CONFLICT(key) DO UPDATE SET value=?1", [r])?
                }
                None => c.execute("DELETE FROM meta WHERE key='spending_freeze'", [])?,
            };
            Ok(())
        })
        .await
    }

    pub async fn freeze_reason(&self) -> Result<Option<String>, StoreError> {
        self.read(|c| Ok(c.query_row("SELECT value FROM meta WHERE key='spending_freeze'", [], |r| r.get(0)).optional()?)).await
    }

    pub async fn put_budget(&self, rule: LimitRule, now: i64) -> Result<Limit, StoreError> {
        let l = Limit::from_rule(new_id("bud"), &rule).map_err(StoreError::Conflict)?;
        self.write(move |c| {
            c.execute(
                "INSERT INTO budgets(id,scope,entity,win,metric,value,hard,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(scope,entity,win,metric) DO UPDATE SET value=excluded.value, hard=excluded.hard",
                params![l.id, name(&l.scope), l.entity, name(&l.window), name(&l.metric), l.value, l.hard, now],
            )?;
            Ok(l)
        })
        .await
    }

    pub async fn delete_budget(&self, id: String) -> Result<bool, StoreError> {
        self.write(move |c| Ok(c.execute("DELETE FROM budgets WHERE id=?1", [id])? > 0)).await
    }

    /// Current utilization of every limit, one row per tracked entity.
    pub async fn budget_status(&self, p: Arc<BudgetPolicy>, now: i64) -> Result<Vec<BudgetStatus>, StoreError> {
        self.write(move |c| {
            let mut out = vec![];
            for l in p.limits.iter().cloned().chain(db_limits(c)?) {
                let bounds = window_bounds(l.window, now, p.tz);
                let resets = (bounds.1 != i64::MAX).then_some(bounds.1);
                if l.scope == Scope::Global {
                    counter(c, &Dims::default(), l.scope, "global:*", l.metric, l.window, bounds)?;
                }
                let pat = format!("{}:", name(&l.scope));
                let mut st = c.prepare_cached(
                    "SELECT dim,used,held FROM counters WHERE substr(dim,1,length(?1))=?1 AND metric=?2 AND win=?3 AND win_start=?4 ORDER BY used+held DESC LIMIT 50",
                )?;
                let rows: Vec<(String, i64, i64)> = st
                    .query_map(params![pat, name(&l.metric), name(&l.window), bounds.0], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<Result<_, _>>()?;
                let rows: Vec<_> = rows.into_iter().filter(|(d, ..)| l.scope != Scope::Request && (l.entity == "*" || d.ends_with(&l.entity))).collect();
                if rows.is_empty() {
                    out.push(BudgetStatus { entity_key: format!("{pat}{}", l.entity), limit: l, used: 0, held: 0, resets_at_ms: resets });
                } else {
                    out.extend(rows.into_iter().map(|(d, used, held)| BudgetStatus { limit: l.clone(), entity_key: d, used, held, resets_at_ms: resets }));
                }
            }
            Ok(out)
        })
        .await
    }

    /// Ledger totals grouped by a column. `tenant` restricts visibility.
    pub async fn usage(&self, group: &str, from: i64, to: i64, tenant: Option<String>) -> Result<Vec<UsageRow>, StoreError> {
        let expr = match group {
            "model" => "model",
            "provider" => "provider",
            "tenant" => "tenant",
            "user" => "coalesce(user_id,'-')",
            "api_key" => "coalesce(api_key,'-')",
            "purpose" => "purpose",
            "day" => "strftime('%Y-%m-%d', created_at/1000, 'unixepoch')",
            "total" => "'total'",
            other => return Err(StoreError::NotFound(format!("usage grouping {other:?}"))),
        };
        self.read(move |c| {
            let mut st = c.prepare(&format!(
                "SELECT {expr}, count(*), coalesce(sum(CASE state WHEN 'settled' THEN input_tokens ELSE 0 END),0),
                   coalesce(sum(CASE state WHEN 'settled' THEN output_tokens ELSE 0 END),0),
                   coalesce(sum(CASE state WHEN 'settled' THEN cached_tokens ELSE 0 END),0),
                   coalesce(sum(CASE state WHEN 'settled' THEN reasoning_tokens ELSE 0 END),0),
                   coalesce(sum(CASE state WHEN 'settled' THEN cost ELSE 0 END),0),
                   coalesce(sum(CASE WHEN state IN ('held','uncertain') THEN cost ELSE 0 END),0)
                 FROM reservations WHERE created_at>=?1 AND created_at<?2 AND (?3 IS NULL OR tenant=?3) GROUP BY 1 ORDER BY 7 DESC, 2 DESC LIMIT 1000"
            ))?;
            let rows = st.query_map(params![from, to, tenant], |r| {
                Ok(UsageRow {
                    group: r.get(0)?,
                    attempts: r.get(1)?,
                    input_tokens: r.get(2)?,
                    output_tokens: r.get(3)?,
                    cached_tokens: r.get(4)?,
                    reasoning_tokens: r.get(5)?,
                    settled: Money(r.get(6)?),
                    unresolved: Money(r.get(7)?),
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
    }

    /// Compares every counter to the ledger; returns mismatching dimensions.
    pub async fn verify_counters(&self) -> Result<Vec<String>, StoreError> {
        self.write(|c| {
            let rows: Vec<(String, String, String, i64, i64, i64, i64)> = c
                .prepare("SELECT dim,metric,win,win_start,win_end,used,held FROM counters")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
                .collect::<Result<_, _>>()?;
            let mut bad = vec![];
            for (dim, metric, win, a, b, used, held) in rows {
                let (scope, entity) = dim.split_once(':').ok_or_else(|| StoreError::Corrupt(dim.clone()))?;
                let scope: Scope = parse_name(scope)?;
                let col = metric_column(parse_name(&metric)?);
                let tenant_scoped = matches!(scope, Scope::Team | Scope::Project | Scope::User | Scope::Session | Scope::Conversation);
                let (tenant, entity) = if tenant_scoped { entity.split_once('/').unwrap_or(("", entity)) } else { ("", entity) };
                let filter = column(scope).map_or("?3=?3 AND ?4=?4".to_string(), |k| format!("{k}=?3 AND (?4='' OR tenant=?4)"));
                let (u, h): (i64, i64) = c.query_row(
                    &format!(
                        "SELECT coalesce(sum(CASE state WHEN 'settled' THEN {col} ELSE 0 END),0), coalesce(sum(CASE WHEN state IN ('held','uncertain') THEN {col} ELSE 0 END),0)
                         FROM reservations WHERE created_at>=?1 AND created_at<?2 AND {filter}"
                    ),
                    params![a, b, entity, tenant],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if (u, h) != (used, held) {
                    bad.push(format!("{dim} {metric} {win}: counter {used}+{held}, ledger {u}+{h}"));
                }
            }
            Ok(bad)
        })
        .await
    }
}
