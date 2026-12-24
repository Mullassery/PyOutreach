//! Archiving old journeys, their history and audiences.
//!
//! Journeys can run for months, so the tables the engine works in would only
//! grow. Archiving moves what is finished out of them:
//!
//! * A finished execution moves to `archived_executions`, its steps folded
//!   into one history and its messages kept in `archived_messages` without
//!   their content. Re-entry rules, repeated entries, late opens and clicks,
//!   unsubscribe links, privacy requests, profile merges and undoing a load
//!   all still see it. Reports read `analytics_events`, which is never touched.
//! * A journey being archived takes nobody new; the people in it finish (or
//!   are cancelled), then it is archived: hidden, read-only, restorable.
//! * An audience is archived once nothing published uses it: it is retired and
//!   its members move aside, to come back if it is restored.
//! * An old event keeps its id, so a repeat is still recognised, and loses its
//!   data once no journey a customer is in could still look back at it.
//!
//! Deleting is separate, and off unless asked for: a policy can also delete
//! archived history and analytics past an age. A person who asks to be erased
//! is erased at once, whatever the policy.
//!
//! Each tenant can set a policy that the hourly sweep applies. Everything is
//! done in small batches, in transactions, and is safe to repeat or run on
//! several servers at once.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::intake::stored_graph;
use crate::runner::unsubscribe;
use crate::{audit, Error, Result, Tx};

/// Rows moved per batch.
pub const BATCH: i64 = 500;
const DELETE_BATCH: i64 = 5000;
/// Finished history younger than this is never archived by a policy.
pub const MIN_EXECUTION_DAYS: u32 = 30;
pub const MIN_EVENT_DAYS: u32 = 7;
/// Unsubscribe links must keep working long after an email; they need its
/// message. Late reports from providers do too.
pub const MIN_DELETE_DAYS: u32 = 90;
/// Events received this long before a run started are never needed by it.
const LOOKBACK_MARGIN_HOURS: i64 = 1;

// ---- Policy ----

/// What the hourly sweep archives, by age in days. Unset means never.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Finished runs, by when they finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executions_after_days: Option<u32>,
    /// Stopped journeys with no one in them and nothing finished since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journeys_after_days: Option<u32>,
    /// Retired audiences that nothing published uses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audiences_after_days: Option<u32>,
    /// The data of events no running journey can still need.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_after_days: Option<u32>,
    /// Deletes archived runs with their messages, and events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_history_after_days: Option<u32>,
    /// Deletes what reports are made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_analytics_after_days: Option<u32>,
}

impl Policy {
    pub fn problems(&self, longest_limit_days: u32) -> Vec<String> {
        let mut out = vec![];
        for (name, days) in [
            ("executions_after_days", self.executions_after_days),
            ("journeys_after_days", self.journeys_after_days),
            ("audiences_after_days", self.audiences_after_days),
            ("events_after_days", self.events_after_days),
            ("delete_history_after_days", self.delete_history_after_days),
            ("delete_analytics_after_days", self.delete_analytics_after_days),
        ] {
            if days.is_some_and(|d| d == 0 || d > 3650) {
                out.push(format!("{name} is 1 to 3650"));
            }
        }
        if let Some(d) = self.executions_after_days {
            if d < MIN_EXECUTION_DAYS {
                out.push(format!("executions_after_days is at least {MIN_EXECUTION_DAYS}"));
            }
            // Contact limits count messages sent within their window.
            if d < longest_limit_days {
                out.push(format!(
                    "executions_after_days must cover the longest contact limit window ({longest_limit_days} days)"
                ));
            }
        }
        if self.events_after_days.is_some_and(|d| d < MIN_EVENT_DAYS) {
            out.push(format!("events_after_days is at least {MIN_EVENT_DAYS}"));
        }
        if let Some(d) = self.delete_history_after_days {
            if d < MIN_DELETE_DAYS {
                out.push(format!("delete_history_after_days is at least {MIN_DELETE_DAYS}"));
            }
            match self.executions_after_days {
                None => {
                    out.push("delete_history_after_days deletes what is archived: set executions_after_days too".into())
                }
                Some(a) if d <= a => {
                    out.push("delete_history_after_days must be more than executions_after_days".into())
                }
                Some(_) => {}
            }
        }
        if self.delete_analytics_after_days.is_some_and(|d| d < MIN_DELETE_DAYS) {
            out.push(format!("delete_analytics_after_days is at least {MIN_DELETE_DAYS}"));
        }
        out
    }
}

async fn longest_limit_days(pool: &PgPool, tenant: Uuid) -> Result<u32> {
    let seconds: Option<i64> =
        sqlx::query_scalar("SELECT max(window_seconds)::bigint FROM contact_limits WHERE tenant_id=$1")
            .bind(tenant)
            .fetch_one(pool)
            .await?;
    Ok(seconds.map_or(0, |s| ((s + 86_399) / 86_400) as u32))
}

pub async fn policy(pool: &PgPool, tenant: Uuid) -> Result<Policy> {
    let raw: Option<Value> = sqlx::query_scalar("SELECT archive FROM tenant_settings WHERE tenant_id=$1")
        .bind(tenant)
        .fetch_optional(pool)
        .await?
        .flatten();
    Ok(raw.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default())
}

pub async fn save_policy(pool: &PgPool, tenant: Uuid, p: &Policy, actor: &str, now: DateTime<Utc>) -> Result<Policy> {
    let problems = p.problems(longest_limit_days(pool, tenant).await?);
    if !problems.is_empty() {
        return Err(Error::Invalid(problems.join("; ")));
    }
    let stored = (*p != Policy::default()).then(|| json!(p));
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO tenant_settings (tenant_id, archive) VALUES ($1,$2) ON CONFLICT (tenant_id) DO UPDATE SET archive=$2",
    )
    .bind(tenant)
    .bind(&stored)
    .execute(&mut *tx)
    .await?;
    audit(&mut tx, now, tenant, actor, "archive.policy", "archive", json!(p)).await?;
    tx.commit().await?;
    Ok(p.clone())
}

// ---- Executions ----

/// Finished runs that nothing is still working on: no lease, no message in
/// flight, no follow-on journey waiting to be offered.
const MOVABLE: &str = "e.finished_at IS NOT NULL AND e.status IN ('completed','exited','failed','cancelled')
    AND e.lease_token IS NULL
    AND NOT EXISTS (SELECT 1 FROM outbox_messages o WHERE o.execution_id=e.id AND o.status IN ('queued','sending'))
    AND NOT EXISTS (SELECT 1 FROM journey_signals s WHERE s.execution_id=e.id)";

/// Moves these finished executions to the archive. Returns how many moved.
async fn move_executions(tx: &mut Tx<'_>, ids: &[Uuid], now: DateTime<Utc>) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    sqlx::query(
        "INSERT INTO archived_executions (id, tenant_id, sandbox, journey_id, version, customer_id, entry_source, entry_key,
            instance_key, batch_id, status, exit_reason, current_node, vars, event, created_at, finished_at, steps, archived_at)
         SELECT e.id, e.tenant_id, e.sandbox, e.journey_id, e.version, e.customer_id, e.entry_source, e.entry_key,
            e.instance_key, e.batch_id, e.status, e.exit_reason, e.current_node, e.vars, e.event, e.created_at, e.finished_at,
            COALESCE((SELECT jsonb_agg(jsonb_build_object('step_no', s.step_no, 'phase', s.phase, 'node_id', s.node_id,
                'node_kind', s.node_kind, 'detail', s.detail, 'at', s.created_at) ORDER BY s.id)
                FROM execution_steps s WHERE s.execution_id=e.id), '[]'::jsonb), $2
         FROM executions e WHERE e.id=ANY($1)
         ON CONFLICT DO NOTHING",
    )
    .bind(ids)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO archived_messages (id, tenant_id, sandbox, execution_id, journey_id, version, node_id, customer_id, channel,
            purpose, template, template_version, variant, language, status, reason, created_at, finished_at)
         SELECT o.id, o.tenant_id, o.sandbox, o.execution_id, e.journey_id, e.version, o.node_id, o.customer_id, o.channel,
            o.purpose, o.template, o.template_version, o.variant, o.language, o.status, o.detail->>'reason', o.created_at, o.finished_at
         FROM outbox_messages o JOIN executions e ON e.id=o.execution_id
         WHERE o.execution_id=ANY($1) AND EXISTS (SELECT 1 FROM archived_executions a WHERE a.id=o.execution_id)
         ON CONFLICT DO NOTHING",
    )
    .bind(ids)
    .execute(&mut **tx)
    .await?;
    // Only what is safely in the archive leaves. Steps, subscriptions,
    // messages and push results go with their execution.
    Ok(sqlx::query(
        "DELETE FROM executions WHERE id=ANY($1) AND id IN (SELECT id FROM archived_executions WHERE id=ANY($1))",
    )
    .bind(ids)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// One batch of finished executions matching `scope` (SQL over `e`, with
/// `$1` a tenant or NULL and `$2` a time), oldest first.
async fn archive_where(
    pool: &PgPool,
    scope: &str,
    tenant: Option<Uuid>,
    at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(&format!(
        "SELECT e.id FROM executions e WHERE {MOVABLE} AND ($1::uuid IS NULL OR e.tenant_id=$1) AND {scope}
         ORDER BY e.finished_at LIMIT {BATCH} FOR UPDATE OF e SKIP LOCKED"
    ))
    .bind(tenant)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    let moved = move_executions(&mut tx, &ids, now).await?;
    tx.commit().await?;
    Ok(moved)
}

/// Archives this tenant's runs that finished before `before`. Returns how
/// many moved, at most one batch.
pub async fn archive_executions(pool: &PgPool, tenant: Uuid, before: DateTime<Utc>, now: DateTime<Utc>) -> Result<u64> {
    archive_where(pool, "e.finished_at < $2", Some(tenant), before, now).await
}

// ---- Journeys ----

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Running {
    /// The people in it carry on to the end; then it is archived.
    #[default]
    Finish,
    /// They are stopped now.
    Cancel,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ArchiveJourney {
    pub running: Running,
    /// Also archive audiences that no other journey uses.
    pub audiences: bool,
}

#[derive(Debug, Serialize)]
pub struct JourneyArchive {
    pub journey_id: Uuid,
    /// `archiving` while people are still in it, then `archived`.
    pub state: &'static str,
    pub still_in_it: i64,
    pub cancelled: usize,
}

pub async fn archive_journey(
    pool: &PgPool,
    tenant: Uuid,
    id: Uuid,
    how: &ArchiveJourney,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<JourneyArchive> {
    let mut tx = pool.begin().await?;
    let found: Option<Option<DateTime<Utc>>> =
        sqlx::query_scalar("SELECT archived_at FROM journeys WHERE tenant_id=$1 AND id=$2 FOR UPDATE")
            .bind(tenant)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let already = found.ok_or(Error::NotFound("journey"))?;
    if already.is_none() {
        sqlx::query(
            "UPDATE journeys SET published_version=NULL, archive_requested_at=COALESCE(archive_requested_at,$3),
                archive_audiences=archive_audiences OR $4, updated_at=$3 WHERE id=$1 AND tenant_id=$2",
        )
        .bind(id)
        .bind(tenant)
        .bind(now)
        .bind(how.audiences)
        .execute(&mut *tx)
        .await?;
        crate::schedules::pause(&mut tx, id, now).await?;
    }
    let mut cancelled = 0;
    if how.running == Running::Cancel {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE executions SET status='cancelled', exit_reason='journey_archived', finished_at=$3, updated_at=$3,
                wake_at=NULL, paused_from=NULL, lease_token=NULL, lease_until=NULL
             WHERE tenant_id=$1 AND journey_id=$2 AND finished_at IS NULL RETURNING id",
        )
        .bind(tenant)
        .bind(id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        for e in &ids {
            unsubscribe(&mut tx, *e).await?;
        }
        sqlx::query(
            "UPDATE outbox_messages SET status='cancelled', finished_at=$2, lease_token=NULL, lease_until=NULL,
             detail='{\"reason\":\"journey_archived\"}' WHERE execution_id=ANY($1) AND status='queued'",
        )
        .bind(&ids)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        cancelled = ids.len();
    }
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "journey.archive",
        &id.to_string(),
        json!({"running": if how.running == Running::Cancel { "cancel" } else { "finish" }, "audiences": how.audiences, "cancelled": cancelled}),
    )
    .await?;
    tx.commit().await?;
    finish_journeys(pool, Some(tenant), actor, now).await?;
    let (archived, still_in_it): (Option<DateTime<Utc>>, i64) = sqlx::query_as(
        "SELECT j.archived_at, (SELECT count(*) FROM executions e WHERE e.journey_id=j.id AND e.finished_at IS NULL)
         FROM journeys j WHERE j.id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(JourneyArchive {
        journey_id: id,
        state: if archived.is_some() { "archived" } else { "archiving" },
        still_in_it,
        cancelled,
    })
}

/// Journeys being archived that nobody is in any more become archived, and
/// take the audiences only they used with them if asked to.
async fn finish_journeys(pool: &PgPool, tenant: Option<Uuid>, actor: &str, now: DateTime<Utc>) -> Result<u64> {
    let done: Vec<(Uuid, Uuid, bool)> = sqlx::query_as(
        "UPDATE journeys j SET archived_at=$2 WHERE archive_requested_at IS NOT NULL AND archived_at IS NULL
           AND ($1::uuid IS NULL OR tenant_id=$1)
           AND NOT EXISTS (SELECT 1 FROM executions e WHERE e.journey_id=j.id AND e.finished_at IS NULL)
         RETURNING id, tenant_id, archive_audiences",
    )
    .bind(tenant)
    .bind(now)
    .fetch_all(pool)
    .await?;
    for (journey, tenant, audiences) in &done {
        if *audiences {
            for a in unused_audiences(pool, *tenant, *journey).await? {
                archive_audience(pool, *tenant, &a, actor, now).await?;
            }
        }
    }
    Ok(done.len() as u64)
}

/// Audiences this journey used in any version that no journey still in use
/// mentions, published or in its draft.
async fn unused_audiences(pool: &PgPool, tenant: Uuid, journey: Uuid) -> Result<Vec<String>> {
    let mine: Vec<Value> = sqlx::query_scalar("SELECT graph FROM journey_versions WHERE journey_id=$1")
        .bind(journey)
        .fetch_all(pool)
        .await?;
    let mut wanted = std::collections::BTreeSet::new();
    for g in mine {
        wanted.extend(stored_graph(g)?.audiences());
    }
    let others: Vec<(Value, Option<Value>)> = sqlx::query_as(
        "SELECT j.draft, v.graph FROM journeys j LEFT JOIN journey_versions v ON v.journey_id=j.id AND v.version=j.published_version
         WHERE j.tenant_id=$1 AND j.id<>$2 AND j.archive_requested_at IS NULL",
    )
    .bind(tenant)
    .bind(journey)
    .fetch_all(pool)
    .await?;
    for (draft, published) in others {
        for g in [Some(draft), published].into_iter().flatten() {
            // A draft may not be a valid graph yet; it can still name one.
            if let Ok(g) = stored_graph(g) {
                for a in g.audiences() {
                    wanted.remove(&a);
                }
            }
        }
    }
    let archived: Vec<String> = sqlx::query_scalar(
        "SELECT audience_id FROM audiences WHERE tenant_id=$1 AND audience_id=ANY($2) AND archived_at IS NULL",
    )
    .bind(tenant)
    .bind(wanted.into_iter().collect::<Vec<_>>())
    .fetch_all(pool)
    .await?;
    Ok(archived)
}

/// Back in the list and editable again, still stopped. Its history stays in
/// the archive, where it can still be read.
pub async fn restore_journey(pool: &PgPool, tenant: Uuid, id: Uuid, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query(
        "UPDATE journeys SET archive_requested_at=NULL, archived_at=NULL, archive_audiences=false, updated_at=$3
         WHERE tenant_id=$1 AND id=$2",
    )
    .bind(tenant)
    .bind(id)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(Error::NotFound("journey"));
    }
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "journey.restore",
        &id.to_string(),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---- Audiences ----

/// Retires the audience and moves its members aside. Refused while a
/// published journey uses it.
pub async fn archive_audience(pool: &PgPool, tenant: Uuid, id: &str, actor: &str, now: DateTime<Utc>) -> Result<Value> {
    let audience = crate::audiences::get(pool, tenant, id).await?;
    if !audience.used_by.is_empty() {
        let names: Vec<_> = audience.used_by.iter().map(|j| j.name.as_str()).collect();
        return Err(Error::Conflict(format!(
            "published journeys still use this audience: {}. Stop or archive them first",
            names.join(", ")
        )));
    }
    let mut tx = pool.begin().await?;
    // Waits for membership changes in flight; later ones see it retired.
    sqlx::query("SELECT 1 FROM audiences WHERE tenant_id=$1 AND audience_id=$2 FOR UPDATE")
        .bind(tenant)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE audiences SET retired_at=COALESCE(retired_at,$3), archived_at=COALESCE(archived_at,$3)
         WHERE tenant_id=$1 AND audience_id=$2",
    )
    .bind(tenant)
    .bind(id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let moved = sqlx::query(
        "WITH gone AS (DELETE FROM audience_members WHERE tenant_id=$1 AND audience_id=$2 RETURNING *)
         INSERT INTO archived_audience_members SELECT tenant_id, audience_id, customer_id, is_member, changed_at FROM gone
         ON CONFLICT (tenant_id, audience_id, customer_id) DO UPDATE SET is_member=EXCLUDED.is_member, changed_at=EXCLUDED.changed_at",
    )
    .bind(tenant)
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let result = json!({"audience_id": id, "archived": true, "members_moved": moved});
    audit(&mut tx, now, tenant, actor, "audience.archive", id, result.clone()).await?;
    tx.commit().await?;
    Ok(result)
}

/// Brings the members back. The audience stays retired until reactivated.
pub(crate) async fn restore_members(tx: &mut Tx<'_>, tenant: Uuid, id: &str) -> Result<u64> {
    let n = sqlx::query(
        "WITH back AS (DELETE FROM archived_audience_members WHERE tenant_id=$1 AND audience_id=$2 RETURNING *)
         INSERT INTO audience_members SELECT tenant_id, audience_id, customer_id, is_member, changed_at FROM back
         ON CONFLICT (tenant_id, audience_id, customer_id) DO NOTHING",
    )
    .bind(tenant)
    .bind(id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    sqlx::query("UPDATE audiences SET archived_at=NULL WHERE tenant_id=$1 AND audience_id=$2")
        .bind(tenant)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(n)
}

pub async fn restore_audience(pool: &PgPool, tenant: Uuid, id: &str, actor: &str, now: DateTime<Utc>) -> Result<Value> {
    crate::audiences::get(pool, tenant, id).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM audiences WHERE tenant_id=$1 AND audience_id=$2 FOR UPDATE")
        .bind(tenant)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let back = restore_members(&mut tx, tenant, id).await?;
    let result = json!({"audience_id": id, "archived": false, "members_restored": back});
    audit(&mut tx, now, tenant, actor, "audience.restore", id, result.clone()).await?;
    tx.commit().await?;
    Ok(result)
}

// ---- Events ----

/// Drops the data of events received before `before` that no running
/// journey of that customer could still look at. Returns how many.
pub async fn compact_events(pool: &PgPool, tenant: Uuid, before: DateTime<Utc>, now: DateTime<Utc>) -> Result<u64> {
    Ok(sqlx::query(&format!(
        "UPDATE event_inbox SET data='{{}}'::jsonb, compacted_at=$3 WHERE seq IN (
            SELECT i.seq FROM event_inbox i WHERE i.tenant_id=$1 AND i.compacted_at IS NULL AND i.received_at < $2
              AND {} ORDER BY i.seq LIMIT {BATCH} FOR UPDATE SKIP LOCKED)",
        unneeded_event()
    ))
    .bind(tenant)
    .bind(before)
    .bind(now)
    .execute(pool)
    .await?
    .rows_affected())
}

// ---- Deleting by age ----

/// Archived runs `a` that must be remembered so that someone is not let into
/// a journey again: it allows one entry, or its cooldown is not over. $3 is now.
const REMEMBERED: &str = "EXISTS (SELECT 1 FROM journeys j LEFT JOIN journey_versions v ON v.journey_id=j.id
        AND v.version=COALESCE(j.published_version, (SELECT max(version) FROM journey_versions WHERE journey_id=j.id))
    CROSS JOIN LATERAL (VALUES (v.graph->'reentry'), (j.draft->'reentry')) g(rule)
    WHERE j.id=a.journey_id AND j.archived_at IS NULL AND (g.rule->>'mode'='once' OR (g.rule->>'mode'='after_exit'
        AND a.finished_at + make_interval(secs => COALESCE((g.rule->>'cooldown_seconds')::float8, 0)) > $3)))";

/// Events `i` that no run of that customer still going could look back at.
fn unneeded_event() -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM executions e WHERE e.tenant_id=i.tenant_id AND e.customer_id=i.customer_id
            AND e.finished_at IS NULL AND i.received_at >= e.created_at - interval '{LOOKBACK_MARGIN_HOURS} hours')"
    )
}

/// Deletes one batch of archived runs that finished before `before`, with
/// their messages, and of events received before it. A run that must be
/// remembered for its journey's re-entry rule keeps only who and when.
pub async fn delete_history(pool: &PgPool, tenant: Uuid, before: DateTime<Utc>, now: DateTime<Utc>) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let emptied = sqlx::query(&format!(
        "WITH old AS (SELECT a.id FROM archived_executions a WHERE a.tenant_id=$1 AND a.finished_at < $2 AND {REMEMBERED}
                AND (a.steps <> '[]' OR a.vars <> '{{}}' OR a.event IS NOT NULL
                    OR EXISTS (SELECT 1 FROM archived_messages m WHERE m.execution_id=a.id))
                LIMIT {BATCH} FOR UPDATE OF a SKIP LOCKED),
              gone AS (DELETE FROM archived_messages WHERE execution_id IN (SELECT id FROM old))
         UPDATE archived_executions SET steps='[]', vars='{{}}', event=NULL WHERE id IN (SELECT id FROM old)"
    ))
    .bind(tenant)
    .bind(before)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // Their messages go with them.
    let deleted = sqlx::query(&format!(
        "DELETE FROM archived_executions WHERE id IN (SELECT a.id FROM archived_executions a
            WHERE a.tenant_id=$1 AND a.finished_at < $2 AND NOT {REMEMBERED} LIMIT {BATCH} FOR UPDATE OF a SKIP LOCKED)"
    ))
    .bind(tenant)
    .bind(before)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let events = sqlx::query(&format!(
        "DELETE FROM event_inbox WHERE seq IN (SELECT i.seq FROM event_inbox i WHERE i.tenant_id=$1 AND i.received_at < $2
            AND {} ORDER BY i.received_at LIMIT {DELETE_BATCH} FOR UPDATE SKIP LOCKED)",
        unneeded_event()
    ))
    .bind(tenant)
    .bind(before)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(emptied + deleted + events)
}

/// Deletes one batch of analytics events that happened before `before`.
pub async fn delete_analytics(pool: &PgPool, tenant: Uuid, before: DateTime<Utc>) -> Result<u64> {
    Ok(sqlx::query(&format!(
        "DELETE FROM analytics_events WHERE ctid IN (SELECT ctid FROM analytics_events
            WHERE tenant_id=$1 AND occurred_at < $2 LIMIT {DELETE_BATCH} FOR UPDATE SKIP LOCKED)"
    ))
    .bind(tenant)
    .bind(before)
    .execute(pool)
    .await?
    .rows_affected())
}

// ---- The sweep ----

const POLICY_ACTOR: &str = "archive policy";

/// Stopped journeys, once published, with nobody in them and nothing
/// finished since `cutoff`.
const STALE_JOURNEYS: &str = "SELECT j.id FROM journeys j WHERE j.tenant_id=$1 AND j.published_version IS NULL
    AND j.archive_requested_at IS NULL AND j.updated_at < $2
    AND EXISTS (SELECT 1 FROM journey_versions v WHERE v.journey_id=j.id)
    AND NOT EXISTS (SELECT 1 FROM executions e WHERE e.journey_id=j.id AND (e.finished_at IS NULL OR e.finished_at >= $2))
    AND NOT EXISTS (SELECT 1 FROM archived_executions a WHERE a.journey_id=j.id AND a.finished_at >= $2)";

/// Retired before `cutoff`, not archived.
const STALE_AUDIENCES: &str =
    "SELECT audience_id FROM audiences WHERE tenant_id=$1 AND retired_at < $2 AND archived_at IS NULL";

/// One round of everything: journeys whose last customer left, the history
/// of archived journeys, and each tenant's policy. Returns how much it did.
pub async fn sweep(pool: &PgPool, now: DateTime<Utc>) -> Result<u64> {
    let mut done = finish_journeys(pool, None, POLICY_ACTOR, now).await?;
    done += archive_where(
        pool,
        "e.journey_id IN (SELECT id FROM journeys WHERE archived_at IS NOT NULL) AND $2::timestamptz IS NOT NULL",
        None,
        now,
        now,
    )
    .await?;
    let policies: Vec<(Uuid, Value)> =
        sqlx::query_as("SELECT tenant_id, archive FROM tenant_settings WHERE archive IS NOT NULL")
            .fetch_all(pool)
            .await?;
    for (tenant, raw) in policies {
        let Ok(p) = serde_json::from_value::<Policy>(raw) else {
            tracing::warn!(%tenant, "archive policy is not readable; skipped");
            continue;
        };
        let days = |d: u32| now - Duration::days(d as i64);
        if let Some(d) = p.executions_after_days {
            // Never inside a contact limit window added since.
            let d = d.max(longest_limit_days(pool, tenant).await?).max(MIN_EXECUTION_DAYS);
            done += archive_executions(pool, tenant, days(d), now).await?;
        }
        if let Some(d) = p.journeys_after_days {
            let ids: Vec<Uuid> = sqlx::query_scalar(&format!("{STALE_JOURNEYS} LIMIT {BATCH}"))
                .bind(tenant)
                .bind(days(d))
                .fetch_all(pool)
                .await?;
            for id in ids {
                archive_journey(pool, tenant, id, &ArchiveJourney::default(), POLICY_ACTOR, now).await?;
                done += 1;
            }
        }
        if let Some(d) = p.audiences_after_days {
            let ids: Vec<String> = sqlx::query_scalar(&format!("{STALE_AUDIENCES} LIMIT {BATCH}"))
                .bind(tenant)
                .bind(days(d))
                .fetch_all(pool)
                .await?;
            for id in ids {
                match archive_audience(pool, tenant, &id, POLICY_ACTOR, now).await {
                    Ok(_) => done += 1,
                    // Still used by a published journey: left as it is.
                    Err(Error::Conflict(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        if let Some(d) = p.events_after_days {
            done += compact_events(pool, tenant, days(d.max(MIN_EVENT_DAYS)), now).await?;
        }
        if let Some(d) = p.delete_history_after_days {
            done += delete_history(pool, tenant, days(d.max(MIN_DELETE_DAYS)), now).await?;
        }
        if let Some(d) = p.delete_analytics_after_days {
            done += delete_analytics(pool, tenant, days(d.max(MIN_DELETE_DAYS))).await?;
        }
    }
    Ok(done)
}

/// Runs the sweep until there is nothing left to do now, at most `rounds`.
pub async fn sweep_all(pool: &PgPool, now: DateTime<Utc>, rounds: usize) -> Result<u64> {
    let mut total = 0;
    for _ in 0..rounds {
        let n = sweep(pool, now).await?;
        total += n;
        if n == 0 {
            break;
        }
    }
    Ok(total)
}

/// What the policy would archive now, without doing it.
pub async fn preview(pool: &PgPool, tenant: Uuid, now: DateTime<Utc>) -> Result<Value> {
    let p = policy(pool, tenant).await?;
    let days = |d: u32| now - Duration::days(d as i64);
    let count = |sql: String, at: DateTime<Utc>| async move {
        sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM ({sql}) x"))
            .bind(tenant)
            .bind(at)
            .fetch_one(pool)
            .await
    };
    let mut out = json!({"policy": p});
    if let Some(d) = p.executions_after_days {
        let d = d.max(longest_limit_days(pool, tenant).await?).max(MIN_EXECUTION_DAYS);
        out["executions"] = json!(
            count(
                format!("SELECT 1 FROM executions e WHERE {MOVABLE} AND e.tenant_id=$1 AND e.finished_at < $2"),
                days(d)
            )
            .await?
        );
    }
    if let Some(d) = p.journeys_after_days {
        let names: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT name FROM journeys WHERE id IN ({STALE_JOURNEYS}) ORDER BY name"
        ))
        .bind(tenant)
        .bind(days(d))
        .fetch_all(pool)
        .await?;
        out["journeys"] = json!(names);
    }
    if let Some(d) = p.audiences_after_days {
        let ids: Vec<String> = sqlx::query_scalar(&format!("{STALE_AUDIENCES} ORDER BY audience_id"))
            .bind(tenant)
            .bind(days(d))
            .fetch_all(pool)
            .await?;
        out["audiences"] = json!(ids);
    }
    if let Some(d) = p.events_after_days {
        out["events"] = json!(
            count(
                format!(
                    "SELECT 1 FROM event_inbox i WHERE i.tenant_id=$1 AND i.compacted_at IS NULL AND i.received_at < $2
                     AND {}",
                    unneeded_event()
                ),
                days(d.max(MIN_EVENT_DAYS))
            )
            .await?
        );
    }
    if let Some(d) = p.delete_history_after_days {
        let at = days(d.max(MIN_DELETE_DAYS));
        let runs: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM archived_executions a WHERE a.tenant_id=$1 AND a.finished_at < $2 AND NOT {REMEMBERED}"
        ))
        .bind(tenant)
        .bind(at)
        .bind(now)
        .fetch_one(pool)
        .await?;
        let events = count(
            format!(
                "SELECT 1 FROM event_inbox i WHERE i.tenant_id=$1 AND i.received_at < $2 AND {}",
                unneeded_event()
            ),
            at,
        );
        out["delete"] = json!({"archived_executions": runs, "events": events.await?});
    }
    if let Some(d) = p.delete_analytics_after_days {
        let sql = "SELECT 1 FROM analytics_events WHERE tenant_id=$1 AND occurred_at < $2";
        out["delete_analytics_events"] = json!(count(sql.into(), days(d.max(MIN_DELETE_DAYS))).await?);
    }
    let pending: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM journeys WHERE tenant_id=$1 AND archive_requested_at IS NOT NULL AND archived_at IS NULL ORDER BY name",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    out["journeys_archiving"] = json!(pending);
    Ok(out)
}

/// Sizes of the working and archive tables, for the operator.
pub async fn sizes(pool: &PgPool, tenant: Uuid) -> Result<Value> {
    let row: (i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM executions WHERE tenant_id=$1),
                (SELECT count(*) FROM archived_executions WHERE tenant_id=$1),
                (SELECT count(*) FROM outbox_messages WHERE tenant_id=$1),
                (SELECT count(*) FROM archived_messages WHERE tenant_id=$1),
                (SELECT count(*) FROM event_inbox WHERE tenant_id=$1),
                (SELECT count(*) FROM event_inbox WHERE tenant_id=$1 AND compacted_at IS NOT NULL),
                (SELECT count(*) FROM archived_audience_members WHERE tenant_id=$1)",
    )
    .bind(tenant)
    .fetch_one(pool)
    .await?;
    Ok(
        json!({"executions": row.0, "archived_executions": row.1, "messages": row.2, "archived_messages": row.3,
        "events": row.4, "compacted_events": row.5, "archived_audience_members": row.6}),
    )
}
