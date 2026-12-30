//! After an outage: what still waits and why, what gave up, and starting it
//! again from where it was.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{audit, Error, Result};

/// Most that one request starts again. Ask again for the rest.
const AT_ONCE: i64 = 5000;

#[derive(Debug, Serialize, sqlx::FromRow)]
struct Waiting {
    channel: String,
    /// `reply` for what the inbox wrote, `journey` for the rest.
    from: String,
    /// Why the last try did not go through. None: not tried yet.
    reason: Option<String>,
    messages: i64,
    oldest: DateTime<Utc>,
    next_try: DateTime<Utc>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct GaveUp {
    channel: String,
    status: String,
    reason: Option<String>,
    messages: i64,
    last: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct Journeys {
    journey_id: Uuid,
    name: String,
    /// Trying again by themselves.
    retrying: i64,
    /// Stopped at a step. They go on from it with a retry.
    failed: i64,
    last_error: Option<String>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct Run {
    journey_id: Uuid,
    name: String,
    /// The run under way, which carries on after whoever it last started.
    run_at: Option<DateTime<Utc>>,
    entered: i64,
    last_run_at: Option<DateTime<Utc>>,
    next_run_at: Option<DateTime<Utc>>,
}

/// Everything not finished, in one place.
pub async fn backlog(pool: &PgPool, tenant: Uuid, now: DateTime<Utc>) -> Result<Value> {
    let waiting: Vec<Waiting> = sqlx::query_as(
        "SELECT channel, 'journey' AS \"from\", detail->>'reason' AS reason, count(*) AS messages, min(created_at) AS oldest,
            min(next_attempt_at) AS next_try FROM outbox_messages WHERE tenant_id=$1 AND status IN ('queued','sending') GROUP BY 1,3
         UNION ALL SELECT c.channel, 'reply', m.error, count(*), min(m.created_at), min(m.next_attempt_at)
            FROM conversation_messages m JOIN conversations c ON c.id=m.conversation_id
            WHERE m.tenant_id=$1 AND m.outbox_message_id IS NULL AND m.status IN ('queued','sending') GROUP BY 1,3
         ORDER BY messages DESC",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    let gave_up: Vec<GaveUp> = sqlx::query_as(
        "SELECT channel, status, detail->>'reason' AS reason, count(*) AS messages, max(finished_at) AS last FROM outbox_messages
         WHERE tenant_id=$1 AND status IN ('failed','expired','unknown') AND finished_at > $2 GROUP BY 1,2,3 ORDER BY messages DESC",
    )
    .bind(tenant)
    .bind(now - Duration::days(7))
    .fetch_all(pool)
    .await?;
    let journeys: Vec<Journeys> = sqlx::query_as(
        "SELECT e.journey_id, j.name, count(*) FILTER (WHERE e.status<>'failed') AS retrying,
            count(*) FILTER (WHERE e.status='failed') AS failed, (array_agg(e.last_error ORDER BY e.updated_at DESC))[1] AS last_error
         FROM executions e JOIN journeys j ON j.id=e.journey_id
         WHERE e.tenant_id=$1 AND e.last_error IS NOT NULL AND e.status IN ('pending','running','waiting','failed')
         GROUP BY 1,2 ORDER BY failed DESC LIMIT 200",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    let schedules: Vec<Run> = sqlx::query_as(
        "SELECT s.journey_id, j.name, s.run_at, s.entered, s.last_run_at, s.next_run_at FROM journey_schedules s
         JOIN journeys j ON j.id=s.journey_id WHERE s.tenant_id=$1 AND (s.run_at IS NOT NULL OR s.next_run_at IS NOT NULL)
         ORDER BY COALESCE(s.run_at, s.next_run_at) LIMIT 200",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    let (queued, dead): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE status='queued'), count(*) FILTER (WHERE status='dead') FROM channel_events WHERE tenant_id=$1",
    )
    .bind(tenant)
    .fetch_one(pool)
    .await?;
    Ok(
        json!({"waiting": waiting, "gave_up": gave_up, "journeys": journeys, "schedules": schedules,
        "incoming": {"waiting": queued, "gave_up": dead}}),
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryRuns {
    /// All journeys, if left out.
    pub journey_id: Option<Uuid>,
}

/// Failed runs go on from the step they stopped at.
pub async fn retry_runs(pool: &PgPool, tenant: Uuid, r: &RetryRuns, actor: &str, now: DateTime<Utc>) -> Result<i64> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query(
        "UPDATE executions SET status='running', exit_reason=NULL, finished_at=NULL, attempts=0, last_error=NULL, wake_at=$3,
            lease_token=NULL, lease_until=NULL, updated_at=$3
         WHERE id IN (SELECT id FROM executions WHERE tenant_id=$1 AND ($2::uuid IS NULL OR journey_id=$2) AND status='failed'
            ORDER BY finished_at LIMIT $4 FOR UPDATE SKIP LOCKED)",
    )
    .bind(tenant)
    .bind(r.journey_id)
    .bind(now)
    .bind(AT_ONCE)
    .execute(&mut *tx)
    .await?
    .rows_affected() as i64;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "execution.retry_all",
        &r.journey_id.map_or("all".into(), |j| j.to_string()),
        json!({"executions": n}),
    )
    .await?;
    tx.commit().await?;
    Ok(n)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resend {
    /// Either these messages, or a journey's.
    #[serde(default)]
    pub message_ids: Vec<Uuid>,
    pub journey_id: Option<Uuid>,
    /// `expired`, unless said otherwise. Also `failed`, and `unknown`.
    pub statuses: Option<Vec<String>>,
    /// Needed for `unknown`: some people may get the message twice.
    #[serde(default)]
    pub may_arrive_twice: bool,
}

/// The same messages, under the same ids, are queued again. Consent, limits
/// and quiet hours are asked again before each one goes.
pub async fn resend(pool: &PgPool, tenant: Uuid, r: &Resend, actor: &str, now: DateTime<Utc>) -> Result<i64> {
    let statuses = r.statuses.clone().unwrap_or_else(|| vec!["expired".into()]);
    if r.message_ids.is_empty() == r.journey_id.is_none() || r.message_ids.len() as i64 > AT_ONCE {
        return Err(Error::Invalid(format!(
            "name either a journey_id or up to {AT_ONCE} message_ids"
        )));
    }
    if statuses.is_empty()
        || statuses
            .iter()
            .any(|s| !["expired", "failed", "unknown"].contains(&s.as_str()))
    {
        return Err(Error::Invalid("statuses are expired, failed and unknown".into()));
    }
    if statuses.iter().any(|s| s == "unknown") && !r.may_arrive_twice {
        return Err(Error::Invalid(
            "nobody knows whether unknown messages arrived: say may_arrive_twice to send them again".into(),
        ));
    }
    let lifetime = crate::quality::settings(pool, tenant).await?.message_lifetime_hours;
    let mut tx = pool.begin().await?;
    // Devices that failed get another chance; those that took it do not.
    sqlx::query(
        "UPDATE push_deliveries p SET status='retry' FROM outbox_messages o JOIN executions e ON e.id=o.execution_id
         WHERE p.message_id=o.id AND p.status IN ('rejected','unknown') AND o.tenant_id=$1 AND o.status=ANY($2)
            AND (o.id=ANY($3) OR e.journey_id=$4)",
    )
    .bind(tenant)
    .bind(&statuses)
    .bind(&r.message_ids)
    .bind(r.journey_id)
    .execute(&mut *tx)
    .await?;
    let n = sqlx::query(
        "UPDATE outbox_messages SET status='queued', attempts=0, next_attempt_at=$5, expires_at=$6, finished_at=NULL,
            detail='{\"reason\":\"resent\"}', may_have_arrived=false, lease_token=NULL, lease_until=NULL
         WHERE id IN (SELECT o.id FROM outbox_messages o JOIN executions e ON e.id=o.execution_id
            WHERE o.tenant_id=$1 AND o.status=ANY($2) AND (o.id=ANY($3) OR e.journey_id=$4)
            ORDER BY o.created_at LIMIT $7 FOR UPDATE OF o SKIP LOCKED)",
    )
    .bind(tenant)
    .bind(&statuses)
    .bind(&r.message_ids)
    .bind(r.journey_id)
    .bind(now)
    .bind(now + Duration::hours(lifetime as i64))
    .bind(AT_ONCE)
    .execute(&mut *tx)
    .await?
    .rows_affected() as i64;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "message.resend",
        &r.journey_id.map_or("messages".into(), |j| j.to_string()),
        json!({"messages": n, "statuses": statuses, "may_arrive_twice": r.may_arrive_twice}),
    )
    .await?;
    tx.commit().await?;
    Ok(n)
}
