//! Looking at executions and controlling them by hand.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::runner::unsubscribe;
use crate::{audit, Error, Result};

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Execution {
    pub id: Uuid,
    pub journey_id: Uuid,
    pub version: i32,
    pub customer_id: String,
    pub entry_source: String,
    pub instance_key: String,
    pub batch_id: Option<String>,
    pub status: String,
    pub current_node: String,
    /// When the current wait ends at the latest.
    pub deadline: Option<DateTime<Utc>>,
    pub vars: Value,
    pub event: Option<Value>,
    pub attempts: i32,
    pub last_error: Option<String>,
    pub exit_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct StepRow {
    pub step_no: i32,
    pub phase: String,
    pub node_id: String,
    pub node_kind: String,
    pub detail: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct MessageRow {
    pub id: Uuid,
    pub node_id: String,
    pub channel: String,
    pub purpose: String,
    pub template: String,
    pub template_version: Option<i32>,
    /// Exactly what was or would be sent.
    pub rendered: Option<Value>,
    pub status: String,
    pub detail: Option<Value>,
    pub provider_ref: Option<String>,
    pub attempts: i32,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// The whole story of one customer's pass through one journey.
#[derive(Debug, Serialize)]
pub struct Inspection {
    #[serde(flatten)]
    pub execution: Execution,
    pub waiting_for_events: Vec<String>,
    pub steps: Vec<StepRow>,
    pub messages: Vec<MessageRow>,
    pub push: Vec<crate::push::Delivery>,
    /// Set for a finished run moved to the archive. Its messages keep no
    /// content, and it cannot be retried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Filter {
    pub journey_id: Option<Uuid>,
    pub customer_id: Option<String>,
    pub status: Option<String>,
    pub limit: Option<i64>,
    /// Archived runs instead of those in the working tables.
    #[serde(default)]
    pub archived: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum Control {
    Pause,
    Resume,
    Cancel,
    Retry,
}

const COLS: &str =
    "id, journey_id, version, customer_id, entry_source, instance_key, batch_id, status, current_node, deadline, vars,
    event, attempts, last_error, exit_reason, created_at, updated_at, finished_at";

/// An archived run in the shape of a working one.
const ARCHIVED_COLS: &str =
    "id, journey_id, version, customer_id, entry_source, instance_key, batch_id, status, current_node,
    NULL::timestamptz AS deadline, vars, event, 0 AS attempts, NULL::text AS last_error, exit_reason, created_at,
    archived_at AS updated_at, finished_at";

pub async fn list(pool: &PgPool, tenant: Uuid, f: &Filter) -> Result<Vec<Execution>> {
    let (cols, table) = if f.archived {
        (ARCHIVED_COLS, "archived_executions")
    } else {
        (COLS, "executions")
    };
    Ok(sqlx::query_as(&format!(
        "SELECT {cols} FROM {table} WHERE tenant_id=$1 AND ($2::uuid IS NULL OR journey_id=$2)
           AND ($3::text IS NULL OR customer_id=$3) AND ($4::text IS NULL OR status=$4)
         ORDER BY created_at DESC, id LIMIT $5"
    ))
    .bind(tenant)
    .bind(f.journey_id)
    .bind(&f.customer_id)
    .bind(&f.status)
    .bind(f.limit.unwrap_or(100).clamp(1, 1000))
    .fetch_all(pool)
    .await?)
}

pub async fn inspect(pool: &PgPool, tenant: Uuid, id: Uuid) -> Result<Inspection> {
    let execution: Option<Execution> =
        sqlx::query_as(&format!("SELECT {COLS} FROM executions WHERE tenant_id=$1 AND id=$2"))
            .bind(tenant)
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let Some(execution) = execution else {
        return inspect_archived(pool, tenant, id).await;
    };
    Ok(Inspection {
        archived_at: None,
        execution,
        waiting_for_events: sqlx::query_scalar(
            "SELECT event_type FROM event_subscriptions WHERE execution_id=$1 ORDER BY event_type",
        )
        .bind(id)
        .fetch_all(pool)
        .await?,
        steps: sqlx::query_as(
            "SELECT step_no, phase, node_id, node_kind, detail, created_at FROM execution_steps WHERE execution_id=$1 ORDER BY id",
        )
        .bind(id)
        .fetch_all(pool)
        .await?,
        push: crate::push::deliveries(pool, id).await?,
        messages: sqlx::query_as(
            "SELECT id, node_id, channel, purpose, template, template_version, rendered, status, detail, provider_ref, attempts, created_at, finished_at
             FROM outbox_messages WHERE execution_id=$1 ORDER BY step_no",
        )
        .bind(id)
        .fetch_all(pool)
        .await?,
    })
}

/// Clearing the lease is what stops a worker that is mid-step: its commit
/// checks the token and is discarded.
async fn inspect_archived(pool: &PgPool, tenant: Uuid, id: Uuid) -> Result<Inspection> {
    let found: Option<(Value, DateTime<Utc>)> =
        sqlx::query_as("SELECT steps, archived_at FROM archived_executions WHERE tenant_id=$1 AND id=$2")
            .bind(tenant)
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let (steps, archived_at) = found.ok_or(Error::NotFound("execution"))?;
    let execution = sqlx::query_as(&format!("SELECT {ARCHIVED_COLS} FROM archived_executions WHERE id=$1"))
        .bind(id)
        .fetch_one(pool)
        .await?;
    let steps = steps
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| StepRow {
            step_no: s["step_no"].as_i64().unwrap_or_default() as i32,
            phase: s["phase"].as_str().unwrap_or_default().into(),
            node_id: s["node_id"].as_str().unwrap_or_default().into(),
            node_kind: s["node_kind"].as_str().unwrap_or_default().into(),
            detail: s["detail"].clone(),
            created_at: serde_json::from_value(s["at"].clone()).unwrap_or(archived_at),
        })
        .collect();
    Ok(Inspection {
        execution,
        waiting_for_events: vec![],
        steps,
        messages: sqlx::query_as(
            "SELECT id, node_id, channel, purpose, template, template_version, NULL::jsonb AS rendered, status,
                CASE WHEN reason IS NULL THEN NULL ELSE jsonb_build_object('reason', reason) END AS detail,
                NULL::text AS provider_ref, 0 AS attempts, created_at, finished_at
             FROM archived_messages WHERE execution_id=$1 ORDER BY created_at",
        )
        .bind(id)
        .fetch_all(pool)
        .await?,
        push: vec![],
        archived_at: Some(archived_at),
    })
}

pub async fn control(
    pool: &PgPool,
    tenant: Uuid,
    id: Uuid,
    what: Control,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Execution> {
    let (name, allowed, set) = match what {
        Control::Pause => (
            "pause",
            "status IN ('pending','running','waiting')",
            "paused_from=status, status='paused'",
        ),
        // Deadlines keep counting while paused, and events that arrived in
        // the meantime are still considered.
        Control::Resume => (
            "resume",
            "status='paused'",
            "status=paused_from, paused_from=NULL, wake_at=$3",
        ),
        Control::Cancel => (
            "cancel",
            "status IN ('pending','running','waiting','paused')",
            "status='cancelled', paused_from=NULL, exit_reason='cancelled', finished_at=$3, wake_at=NULL",
        ),
        Control::Retry => (
            "retry",
            "status='failed'",
            "status='running', exit_reason=NULL, finished_at=NULL, attempts=0, last_error=NULL, wake_at=$3",
        ),
    };
    let mut tx = pool.begin().await?;
    let status: String = sqlx::query_scalar("SELECT status FROM executions WHERE tenant_id=$1 AND id=$2 FOR UPDATE")
        .bind(tenant)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound("execution"))?;
    let row: Option<Execution> = sqlx::query_as(&format!(
        "UPDATE executions SET {set}, lease_token=NULL, lease_until=NULL, updated_at=$3
         WHERE tenant_id=$1 AND id=$2 AND {allowed} RETURNING {COLS}"
    ))
    .bind(tenant)
    .bind(id)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(Error::Conflict(format!("cannot {name} an execution that is {status}")));
    };
    if matches!(what, Control::Cancel) {
        unsubscribe(&mut tx, id).await?;
        sqlx::query(
            "UPDATE outbox_messages SET status='cancelled', finished_at=$2, lease_token=NULL, lease_until=NULL,
             detail='{\"reason\":\"execution_cancelled\"}' WHERE execution_id=$1 AND status='queued'",
        )
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        &format!("execution.{name}"),
        &id.to_string(),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(row)
}
