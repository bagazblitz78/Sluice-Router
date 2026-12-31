//! Budget reservations over SQLite alone or SQLite plus Redis.

use crate::coord::Counters;
use crate::state::{App, Snapshot};
use sluice_core::{ErrorKind, GatewayError, Money, Pricing, Usage};
use sluice_store::{BudgetPolicy, LimitHit, Outcome, Reserve};
use std::sync::Arc;

/// A granted reservation. It must be resolved; if the process dies first,
/// startup recovery keeps it counted as uncertain.
pub struct Hold {
    pub id: String,
    pub cost: Money,
    pub warnings: Vec<LimitHit>,
    pricing: Pricing,
    remote: Option<Counters>,
}

fn unavailable() -> GatewayError {
    GatewayError::new(ErrorKind::StorageUnavailable, "budget accounting is unavailable; refusing to dispatch")
}

pub async fn reserve(app: &App, snap: &Snapshot, r: Reserve) -> Result<Hold, GatewayError> {
    let now = app.clock.now_ms();
    let pricing = r.pricing;
    let (id, cost) = (r.id.clone(), r.exposure());
    let denied = |d: sluice_store::Denied| {
        let e = d.to_error(now);
        app.metrics.budget_rejections.get_or_create(&crate::telemetry::l1("reason", &e.kind.code())).inc();
        e
    };
    let mut remote = None;
    let mut policy = snap.budget.clone();
    if let Some(redis) = &app.redis {
        if r.free_only && cost > Money::ZERO {
            return Err(denied(sluice_store::Denied::PaidForbidden));
        }
        match redis.reserve(&policy, &r, now).await {
            Ok(Ok(c)) => remote = Some(c),
            Ok(Err(d)) => return Err(denied(d)),
            Err(e) => {
                tracing::error!(error = %e, "distributed budget unavailable");
                return Err(unavailable());
            }
        }
        // Limits were enforced globally; SQLite only journals here.
        policy = Arc::new(BudgetPolicy { limits: vec![], ..(*policy).clone() });
    }
    match app.store.reserve(policy, r, now).await {
        Ok(Ok(g)) => Ok(Hold { id, cost, warnings: g.warnings, pricing, remote }),
        other => {
            if let (Some(redis), Some(c)) = (&app.redis, &remote) {
                let _ = redis.settle(&id, c, None).await;
            }
            match other {
                Ok(Err(d)) => Err(denied(d)),
                _ => {
                    app.metrics.db_errors.inc();
                    Err(unavailable())
                }
            }
        }
    }
}

/// Resolves a hold and returns the accounted cost.
pub async fn resolve(app: &Arc<App>, hold: Hold, outcome: Outcome) -> Money {
    // Free attempts have no uncertain charge, only possibly unknown usage.
    let outcome = match outcome {
        Outcome::Uncertain(_) if hold.pricing.is_free() => Outcome::Release,
        o => o,
    };
    let actual = match &outcome {
        Outcome::Actual(u) | Outcome::Estimated(u) => Some((hold.pricing.charge(u), *u)),
        _ => None,
    };
    let uncertain = matches!(outcome, Outcome::Uncertain(_));
    let cost = actual.map(|a| a.0).unwrap_or(if uncertain { hold.cost } else { Money::ZERO });
    // Queued now, in order, but not waited for: every later reservation goes
    // through the same queue and sees it. If the process dies first, the hold
    // is recovered at its maximum, so spending is never under-counted.
    let (a, id) = (app.clone(), hold.id.clone());
    let mut write = Box::pin(async move {
        if let Err(e) = a.store.resolve(id.clone(), outcome, a.clock.now_ms()).await {
            a.metrics.db_errors.inc();
            tracing::error!(reservation = id, error = %e, "settlement was not recorded; reservation stays held");
        }
    });
    if futures_util::poll!(&mut write).is_pending() {
        tokio::spawn(write);
    }
    if let (Some(redis), Some(c), false) = (app.redis.clone(), hold.remote, uncertain)
        && redis.settle(&hold.id, &c, actual).await.is_err()
    {
        // Retry in the background; until then Redis over-counts, never under.
        let id = hold.id.clone();
        tokio::spawn(async move {
            for wait in [1, 5, 30, 120] {
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                if redis.settle(&id, &c, actual).await.is_ok() {
                    return;
                }
            }
            tracing::error!(reservation = id, "distributed settlement failed; the hold remains counted");
        });
    }
    cost
}

/// Usage for a stream whose provider never reported it.
pub fn unknown_usage(pricing_free: bool, estimate: Usage) -> Outcome {
    if pricing_free { Outcome::Estimated(estimate) } else { Outcome::Uncertain("provider reported no usage".into()) }
}
