//! Journeys that start without an event: at set times for an audience or
//! everyone, or when another system posts to the journey's own address.

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{Acquire, PgPool};
use uuid::Uuid;

use crate::clock::Clock;
use crate::graph::{key_value, Graph, Issue, Trigger};
use crate::intake::{event_view, stored_graph, Entry, Intake};
use crate::runner::Scope;
use crate::{audit, Error, Result, Tx};

/// Journey, tenant, next run, run under way, cursor, graph.
type Due = (
    Uuid,
    Uuid,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<String>,
    Value,
);

/// Customers started per page of a scheduled run.
pub const PAGE: i64 = 500;

/// The first run of `trigger` at or after `from`, and after `last`.
pub fn next_run(trigger: &Trigger, from: DateTime<Utc>, last: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    let Trigger::Schedule {
        start,
        every,
        unit,
        until,
        ..
    } = trigger
    else {
        return None;
    };
    let ok = |t: DateTime<Utc>| t >= from && last.is_none_or(|l| t > l);
    let fits = |t: DateTime<Utc>| until.is_none_or(|u| t <= u);
    let Some(every) = every.filter(|n| *n > 0) else {
        return (ok(*start) && fits(*start)).then_some(*start);
    };
    // Counted from the start each time, so months keep their day.
    for k in 0..200_000i64 {
        let t = unit.add(*start, every.checked_mul(k)?)?;
        if !fits(t) {
            return None;
        }
        if ok(t) {
            return Some(t);
        }
    }
    None
}

/// Kept with each published version: when its schedule next runs.
pub(crate) async fn publish(
    tx: &mut Tx<'_>,
    tenant: Uuid,
    journey: Uuid,
    version: i32,
    graph: &Graph,
    now: DateTime<Utc>,
) -> Result<()> {
    if !matches!(graph.trigger, Trigger::Schedule { .. }) {
        sqlx::query("DELETE FROM journey_schedules WHERE journey_id=$1")
            .bind(journey)
            .execute(&mut **tx)
            .await?;
        return Ok(());
    }
    let last: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT GREATEST(last_run_at, run_at) FROM journey_schedules WHERE journey_id=$1")
            .bind(journey)
            .fetch_optional(&mut **tx)
            .await?
            .flatten();
    let next = next_run(&graph.trigger, now, last);
    if next.is_none() {
        return Err(Error::Issues(vec![Issue {
            code: "trigger",
            node: None,
            message: "the schedule has no runs left: its time has passed".into(),
        }]));
    }
    sqlx::query(
        "INSERT INTO journey_schedules (journey_id, tenant_id, version, next_run_at, updated_at) VALUES ($1,$2,$3,$4,$5)
         ON CONFLICT (journey_id) DO UPDATE SET version=$3, next_run_at=$4, updated_at=$5",
    )
    .bind(journey)
    .bind(tenant)
    .bind(version)
    .bind(next)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Unpublished: no more runs, but one under way finishes its page.
pub(crate) async fn pause(tx: &mut Tx<'_>, journey: Uuid, now: DateTime<Utc>) -> Result<()> {
    sqlx::query(
        "UPDATE journey_schedules SET next_run_at=NULL, run_at=NULL, cursor=NULL, updated_at=$2 WHERE journey_id=$1",
    )
    .bind(journey)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Schedule {
    pub next_run_at: Option<DateTime<Utc>>,
    /// A run under way, and the customers it has started so far.
    pub run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub entered: i64,
}

pub async fn get(db: &PgPool, tenant: Uuid, journey: Uuid) -> Result<Option<Schedule>> {
    Ok(sqlx::query_as(
        "SELECT next_run_at, run_at, last_run_at, entered FROM journey_schedules WHERE tenant_id=$1 AND journey_id=$2",
    )
    .bind(tenant)
    .bind(journey)
    .fetch_optional(db)
    .await?)
}

/// Runs what is due, one page of customers per schedule. Runs missed while
/// nothing was running become one run, not many.
pub async fn run_due(pool: &PgPool, clock: &Clock, scope: Scope, limit: i64) -> Result<usize> {
    let now = clock.now();
    let mut tx = pool.begin().await?;
    let due: Vec<Due> = sqlx::query_as(
        "SELECT s.journey_id, s.tenant_id, s.next_run_at, s.run_at, s.cursor, v.graph FROM journey_schedules s
         JOIN journeys j ON j.id = s.journey_id
         JOIN journey_versions v ON v.journey_id = j.id AND v.version = j.published_version
         WHERE (s.run_at IS NOT NULL OR s.next_run_at <= $1)
           AND s.sandbox = ($2::uuid IS NOT NULL) AND ($2::uuid IS NULL OR s.tenant_id = $2)
         ORDER BY COALESCE(s.run_at, s.next_run_at) LIMIT $3 FOR UPDATE OF s SKIP LOCKED",
    )
    .bind(now)
    .bind(scope.sandbox())
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    let intake = Intake {
        pool: pool.clone(),
        clock: clock.clone(),
        tag_salt: None,
    };
    let mut started = 0;
    for (journey, tenant, next, run, cursor, raw) in due {
        // Each schedule in its own savepoint: one that fails rolls back
        // alone, and the others still run. A failure used to return from
        // here, rolling back every schedule's progress, and the failing one
        // came first again on the next pass.
        let graph = match stored_graph(raw) {
            Ok(g) => g,
            Err(e) => {
                tracing::error!(%journey, error = %e, "a scheduled journey cannot be read; its schedule is paused");
                pause(&mut tx, journey, now).await?;
                continue;
            }
        };
        let mut one = tx.begin().await?;
        match run_one(&mut one, &intake, journey, tenant, next, run, cursor, &graph, now).await {
            Ok(entered) => {
                one.commit().await?;
                started += entered;
            }
            Err(e) => {
                one.rollback().await?;
                tracing::warn!(%journey, error = %e, "a scheduled run failed; it is tried again next pass");
            }
        }
    }
    tx.commit().await?;
    Ok(started)
}

/// One page of one schedule's run. Returns how many customers it started.
#[allow(clippy::too_many_arguments)]
async fn run_one(
    tx: &mut Tx<'_>,
    intake: &Intake,
    journey: Uuid,
    tenant: Uuid,
    next: Option<DateTime<Utc>>,
    run: Option<DateTime<Utc>>,
    cursor: Option<String>,
    graph: &Graph,
    now: DateTime<Utc>,
) -> Result<usize> {
    let Trigger::Schedule { audience_id, .. } = &graph.trigger else {
        return Ok(0);
    };
    let (run, cursor) = match run {
        Some(r) => (r, cursor.unwrap_or_default()),
        None => (next.unwrap_or(now), String::new()),
    };
    let customers: Vec<String> = match audience_id {
        Some(a) => sqlx::query_scalar(
            "SELECT customer_id FROM audience_members WHERE tenant_id=$1 AND audience_id=$2 AND is_member AND customer_id > $3
             ORDER BY customer_id LIMIT $4",
        )
        .bind(tenant)
        .bind(a)
        .bind(&cursor)
        .bind(PAGE)
        .fetch_all(&mut **tx)
        .await?,
        None => sqlx::query_scalar(
            "SELECT customer_id FROM customers WHERE tenant_id=$1 AND NOT archived AND customer_id > $2
             ORDER BY customer_id LIMIT $3",
        )
        .bind(tenant)
        .bind(&cursor)
        .bind(PAGE)
        .fetch_all(&mut **tx)
        .await?,
    };
    let mut reached = cursor;
    let mut entered = 0i64;
    let mut stopped = false;
    let vars = json!({"schedule": {"run_at": run}});
    for customer in &customers {
        let key = format!("schedule:{}", run.to_rfc3339());
        match intake
            .start(tenant, journey, customer, "schedule", &key, None, vars.clone())
            .await
        {
            Ok(Entry::Entered { .. }) => entered += 1,
            Ok(_) | Err(Error::Erased) | Err(Error::Invalid(_)) | Err(Error::NotFound(_)) => {}
            Err(e) => {
                tracing::warn!(%journey, error = %e, "a scheduled run stopped part way; it carries on from here");
                stopped = true;
                break;
            }
        }
        reached = customer.clone();
    }
    let done = !stopped && (customers.len() as i64) < PAGE;
    let following = next_run(&graph.trigger, now + Duration::seconds(1), Some(run));
    if done {
        sqlx::query(
            "UPDATE journey_schedules SET run_at=NULL, cursor=NULL, last_run_at=$2, entered=entered+$3,
                next_run_at=$4, updated_at=$5 WHERE journey_id=$1",
        )
        .bind(journey)
        .bind(run)
        .bind(entered)
        .bind(following)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE journey_schedules SET run_at=$2, cursor=$3, entered=entered+$4, next_run_at=$5, updated_at=$6
             WHERE journey_id=$1",
        )
        .bind(journey)
        .bind(run)
        .bind(&reached)
        .bind(entered)
        .bind(following)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(entered as usize)
}

// ---- A journey's own address ----

fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// Makes a new secret address for a journey, replacing any it had. Only
/// this answer ever shows the secret.
pub async fn new_hook(db: &PgPool, tenant: Uuid, journey: Uuid, actor: &str, now: DateTime<Utc>) -> Result<String> {
    let mut tx = db.begin().await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM journeys WHERE tenant_id=$1 AND id=$2)")
        .bind(tenant)
        .bind(journey)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Err(Error::NotFound("journey"));
    }
    let token = format!("jh_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    sqlx::query("DELETE FROM journey_hooks WHERE journey_id=$1")
        .bind(journey)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO journey_hooks (token_hash, tenant_id, journey_id, created_by, created_at) VALUES ($1,$2,$3,$4,$5)",
    )
    .bind(hash(&token))
    .bind(tenant)
    .bind(journey)
    .bind(actor)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "journey.hook",
        &journey.to_string(),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(token)
}

pub async fn remove_hook(db: &PgPool, tenant: Uuid, journey: Uuid, actor: &str, now: DateTime<Utc>) -> Result<bool> {
    let mut tx = db.begin().await?;
    let gone = sqlx::query("DELETE FROM journey_hooks WHERE tenant_id=$1 AND journey_id=$2")
        .bind(tenant)
        .bind(journey)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        > 0;
    if gone {
        audit(
            &mut tx,
            now,
            tenant,
            actor,
            "journey.hook_removed",
            &journey.to_string(),
            json!({}),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(gone)
}

/// Something posted to a journey's address. `key`, from the caller's
/// Idempotency-Key, makes a repeated post harmless; without it, the same
/// body twice is the same entry.
pub async fn hooked(intake: &Intake, token: &str, body: Value, key: Option<&str>) -> Result<Entry> {
    let found: Option<(Uuid, Uuid)> =
        sqlx::query_as("SELECT tenant_id, journey_id FROM journey_hooks WHERE token_hash=$1")
            .bind(hash(token))
            .fetch_optional(&intake.pool)
            .await?;
    let Some((tenant, journey)) = found else {
        return Err(Error::NotFound("hook"));
    };
    let limit = crate::quality::settings(&intake.pool, tenant)
        .await?
        .hook_posts_per_minute;
    let now = intake.clock.now();
    if let Some(wait) = crate::limits::take(&intake.pool, &format!("hook:{journey}"), limit, now).await? {
        return Err(Error::TooMany(wait.num_seconds()));
    }
    let raw: Option<Value> = sqlx::query_scalar(
        "SELECT v.graph FROM journeys j JOIN journey_versions v ON v.journey_id=j.id AND v.version=j.published_version
         WHERE j.id=$1",
    )
    .bind(journey)
    .fetch_optional(&intake.pool)
    .await?;
    let Some(graph) = raw.map(stored_graph).transpose()? else {
        return Err(Error::Conflict("this journey is not published".into()));
    };
    let Trigger::Webhook { customer_path } = &graph.trigger else {
        return Err(Error::Conflict("this journey does not start from its webhook".into()));
    };
    if !body.is_object() {
        return Err(Error::Invalid("post a JSON object".into()));
    }
    let customer = key_value(customer_path, &body)
        .ok_or_else(|| Error::Invalid(format!("no customer id at '{}'", customer_path.join("."))))?;
    let key = match key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) if k.len() <= 200 => k.to_string(),
        Some(_) => {
            return Err(Error::Invalid(
                "the Idempotency-Key is longer than 200 characters".into(),
            ))
        }
        None => Sha256::digest(body.to_string().as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    };
    let id = uuid::Builder::from_custom_bytes(
        Sha256::digest(format!("{journey}:{key}"))[..16]
            .try_into()
            .expect("16 bytes"),
    )
    .into_uuid();
    let event = event_view(id, "webhook", intake.clock.now(), &body);
    intake
        .start(
            tenant,
            journey,
            &customer,
            "webhook",
            &format!("webhook:{key}"),
            Some(event),
            json!({}),
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }
    fn schedule(v: Value) -> Trigger {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn runs_come_round() {
        let weekly = schedule(
            json!({"kind": "schedule", "everyone": true, "start": "2027-01-04T09:00:00Z", "every": 1, "unit": "weeks"}),
        );
        assert_eq!(
            next_run(&weekly, at("2027-01-01T00:00:00Z"), None),
            Some(at("2027-01-04T09:00:00Z"))
        );
        assert_eq!(
            next_run(&weekly, at("2027-01-05T00:00:00Z"), None),
            Some(at("2027-01-11T09:00:00Z"))
        );
        // Missed runs are not made up one by one.
        assert_eq!(
            next_run(&weekly, at("2027-03-01T10:00:00Z"), Some(at("2027-01-04T09:00:00Z"))),
            Some(at("2027-03-08T09:00:00Z"))
        );
        let monthly = schedule(
            json!({"kind": "schedule", "everyone": true, "start": "2027-01-31T09:00:00Z", "every": 1, "unit": "months", "until": "2027-04-01T00:00:00Z"}),
        );
        assert_eq!(
            next_run(&monthly, at("2027-02-01T00:00:00Z"), None),
            Some(at("2027-02-28T09:00:00Z"))
        );
        assert_eq!(
            next_run(&monthly, at("2027-03-01T00:00:00Z"), None),
            Some(at("2027-03-31T09:00:00Z"))
        );
        assert_eq!(next_run(&monthly, at("2027-04-01T00:00:00Z"), None), None);
        let once = schedule(json!({"kind": "schedule", "audience_id": "vip", "start": "2027-01-04T09:00:00Z"}));
        assert_eq!(
            next_run(&once, at("2027-01-04T09:00:00Z"), None),
            Some(at("2027-01-04T09:00:00Z"))
        );
        assert_eq!(
            next_run(&once, at("2027-01-04T09:00:00Z"), Some(at("2027-01-04T09:00:00Z"))),
            None
        );
    }
}
