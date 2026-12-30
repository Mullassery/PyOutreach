//! Guarding against wrong data. An integration can send anything, so input is
//! checked before it can touch a customer. What looks wrong is quarantined:
//! it has no effect, the sender is told why, and an operator can correct it,
//! release it or discard it. A whole bad load can be undone by batch.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::graph::AUDIENCE_ENTERED;
use crate::intake::{AudienceChange, AudienceOutcome, Event, Intake, Receipt, AUDIENCE_EXITED};
use crate::quiet::QuietHours;
use crate::{audit, Error, Result};

const MAX_FUTURE_SECONDS: i64 = 600;
pub const QUARANTINE_DAYS: i64 = 30;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Problem {
    pub code: String,
    pub message: String,
}

fn problem(code: &str, message: impl Into<String>) -> Problem {
    Problem {
        code: code.into(),
        message: message.into(),
    }
}

// ---- Event contracts ----

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    String,
    Number,
    Integer,
    Boolean,
    Datetime,
    Object,
    Array,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub path: Vec<String>,
    #[serde(rename = "type")]
    pub kind: FieldType,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_of: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

impl Field {
    fn check(&self, data: &Value, out: &mut Vec<Problem>) {
        let name = self.path.join(" > ");
        let value = self
            .path
            .iter()
            .try_fold(data, |v, k| v.get(k))
            .filter(|v| !v.is_null());
        let Some(v) = value else {
            if self.required {
                out.push(problem("missing_field", format!("'{name}' is required")));
            }
            return;
        };
        let right_type = match self.kind {
            FieldType::String => v.is_string(),
            FieldType::Number => v.is_number(),
            FieldType::Integer => v.is_i64() || v.is_u64(),
            FieldType::Boolean => v.is_boolean(),
            FieldType::Datetime => v.as_str().is_some_and(|s| DateTime::parse_from_rfc3339(s).is_ok()),
            FieldType::Object => v.is_object(),
            FieldType::Array => v.is_array(),
        };
        // Messages name the field and the rule but not the value, which may be personal.
        if !right_type {
            let kind = json!(self.kind);
            out.push(problem(
                "wrong_type",
                format!("'{name}' is not a {}", kind.as_str().unwrap_or("value")),
            ));
        } else if self.one_of.as_ref().is_some_and(|l| !l.contains(v)) {
            out.push(problem(
                "not_allowed",
                format!("'{name}' is not one of the allowed values"),
            ));
        } else if v
            .as_f64()
            .is_some_and(|n| self.min.is_some_and(|m| n < m) || self.max.is_some_and(|m| n > m))
        {
            out.push(problem("out_of_range", format!("'{name}' is out of range")));
        }
    }
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Contract {
    pub event_type: String,
    #[sqlx(json)]
    pub fields: Vec<Field>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    pub unknown_events: String,
    pub max_event_age_seconds: i64,
    pub require_sandbox: bool,
    #[sqlx(json(nullable))]
    pub quiet_hours: Option<QuietHours>,
    /// Email must be approved by a second person before it is published.
    pub require_email_approval: bool,
    /// Where test email may go: addresses, or `@domain` for a whole domain.
    #[sqlx(json)]
    pub test_recipients: Vec<String>,
    /// Webhook steps' calls to one server, in all journeys together. Over it,
    /// steps wait their turn.
    pub webhook_calls_per_minute: i32,
    /// Posts to one journey's own address. Over it, they are answered 429.
    pub hook_posts_per_minute: i32,
    /// How long a message may wait before it is too old to send.
    pub message_lifetime_hours: i32,
}
impl Default for Settings {
    fn default() -> Self {
        Settings {
            unknown_events: "accept".into(),
            max_event_age_seconds: 7 * 86_400,
            require_sandbox: false,
            quiet_hours: None,
            require_email_approval: false,
            test_recipients: vec![],
            webhook_calls_per_minute: 600,
            hook_posts_per_minute: 600,
            message_lifetime_hours: 24,
        }
    }
}

pub async fn settings(pool: &PgPool, tenant: Uuid) -> Result<Settings> {
    Ok(sqlx::query_as(
        "SELECT unknown_events, max_event_age_seconds, require_sandbox, quiet_hours, require_email_approval, test_recipients,
            webhook_calls_per_minute, hook_posts_per_minute, message_lifetime_hours FROM tenant_settings WHERE tenant_id=$1",
    )
    .bind(tenant)
    .fetch_optional(pool)
    .await?
    .unwrap_or_default())
}

pub async fn save_settings(pool: &PgPool, tenant: Uuid, s: &Settings, actor: &str, now: DateTime<Utc>) -> Result<()> {
    if !["accept", "quarantine"].contains(&s.unknown_events.as_str()) || s.max_event_age_seconds < 1 {
        return Err(Error::Invalid(
            "unknown_events must be accept or quarantine, and max_event_age_seconds above 0".into(),
        ));
    }
    for (name, n) in [
        ("webhook_calls_per_minute", s.webhook_calls_per_minute),
        ("hook_posts_per_minute", s.hook_posts_per_minute),
    ] {
        if !(1..=100_000).contains(&n) {
            return Err(Error::Invalid(format!("{name} is 1 to 100000")));
        }
    }
    if !(1..=720).contains(&s.message_lifetime_hours) {
        return Err(Error::Invalid("message_lifetime_hours is 1 to 720".into()));
    }
    if let Some(q) = &s.quiet_hours {
        q.check().map_err(Error::Invalid)?;
    }
    for r in &s.test_recipients {
        let address = r.strip_prefix('@').map_or(r.clone(), |d| format!("x@{d}"));
        if s.test_recipients.len() > 100 || address.parse::<lettre::Address>().is_err() {
            return Err(Error::Invalid(format!("'{r}' is not an address or @domain")));
        }
    }
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO tenant_settings (tenant_id, unknown_events, max_event_age_seconds, require_sandbox, quiet_hours,
            require_email_approval, test_recipients, webhook_calls_per_minute, hook_posts_per_minute, message_lifetime_hours)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT (tenant_id)
         DO UPDATE SET unknown_events=$2, max_event_age_seconds=$3, require_sandbox=$4, quiet_hours=$5,
            require_email_approval=$6, test_recipients=$7, webhook_calls_per_minute=$8, hook_posts_per_minute=$9,
            message_lifetime_hours=$10",
    )
    .bind(tenant)
    .bind(&s.unknown_events)
    .bind(s.max_event_age_seconds)
    .bind(s.require_sandbox)
    .bind(s.quiet_hours.as_ref().map(|q| json!(q)))
    .bind(s.require_email_approval)
    .bind(json!(s.test_recipients))
    .bind(s.webhook_calls_per_minute)
    .bind(s.hook_posts_per_minute)
    .bind(s.message_lifetime_hours)
    .execute(&mut *tx)
    .await?;
    audit(&mut tx, now, tenant, actor, "settings.save", "settings", json!(s)).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn contracts(pool: &PgPool, tenant: Uuid) -> Result<Vec<Contract>> {
    Ok(sqlx::query_as(
        "SELECT event_type, fields, updated_at FROM event_contracts WHERE tenant_id=$1 ORDER BY event_type",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?)
}

pub async fn save_contract(
    pool: &PgPool,
    tenant: Uuid,
    event_type: &str,
    fields: &[Field],
    actor: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    if event_type.trim().is_empty()
        || fields
            .iter()
            .any(|f| f.path.is_empty() || f.path.iter().any(|p| p.is_empty()))
    {
        return Err(Error::Invalid(
            "a contract needs an event type, and every field a path".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO event_contracts VALUES ($1,$2,$3,$4) ON CONFLICT (tenant_id, event_type) DO UPDATE SET fields=$3, updated_at=$4",
    )
    .bind(tenant)
    .bind(event_type)
    .bind(json!(fields))
    .bind(now)
    .execute(&mut *tx)
    .await?;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "contract.save",
        event_type,
        json!({"fields": fields.len()}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn delete_contract(
    pool: &PgPool,
    tenant: Uuid,
    event_type: &str,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query("DELETE FROM event_contracts WHERE tenant_id=$1 AND event_type=$2")
        .bind(tenant)
        .bind(event_type)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(Error::NotFound("contract"));
    }
    audit(&mut tx, now, tenant, actor, "contract.delete", event_type, json!({})).await?;
    tx.commit().await?;
    Ok(())
}

// ---- Checks ----

/// Values that pipelines write when they have no id. Accepting one would
/// merge many people into a single customer.
const PLACEHOLDERS: [&str; 13] = [
    "null",
    "undefined",
    "none",
    "nil",
    "nan",
    "n/a",
    "na",
    "unknown",
    "anonymous",
    "0",
    "-1",
    "-",
    "[object object]",
];

pub fn check_customer_id(id: &str, out: &mut Vec<Problem>) {
    let p = if id.trim().is_empty() {
        "the customer id is empty"
    } else if id.len() > 256 {
        "the customer id is longer than 256 characters"
    } else if id.trim() != id || id.chars().any(char::is_control) {
        "the customer id has stray spaces or control characters"
    } else if PLACEHOLDERS.contains(&id.to_lowercase().as_str()) || id == Uuid::nil().to_string() {
        "the customer id is a placeholder, not a person"
    } else if id.contains('@') {
        "the customer id looks like an email address; send the PyCustomerHub profile id"
    } else {
        return;
    };
    out.push(problem("customer_id", p));
}

fn check_time(at: DateTime<Utc>, now: DateTime<Utc>, max_age: i64, out: &mut Vec<Problem>) {
    if at > now + Duration::seconds(MAX_FUTURE_SECONDS) {
        out.push(problem(
            "in_future",
            "it is dated in the future; check the sender's clock and time zone",
        ));
    } else if (now - at).num_seconds() > max_age {
        out.push(problem(
            "too_old",
            format!("it is older than {max_age} seconds; an old load must not start journeys"),
        ));
    }
}

// ---- Receiving ----

#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Received<T> {
    Accepted(T),
    /// This person was erased. Nothing was stored, not even the refusal.
    Erased,
    /// Kept for review, with no effect. Sending it again changes nothing.
    Quarantined {
        quarantine_id: Uuid,
        problems: Vec<Problem>,
    },
}

fn accepted<T>(r: Result<T>) -> Result<Received<T>> {
    match r {
        Err(Error::Erased) => Ok(Received::Erased),
        r => r.map(Received::Accepted),
    }
}

struct Hold<'a> {
    kind: &'a str,
    source: &'a str,
    dedupe_key: String,
    customer_id: &'a str,
    payload: Value,
    problems: Vec<Problem>,
}

impl Intake {
    /// An event from outside.
    pub async fn receive(&self, tenant: Uuid, source: &str, event: Event) -> Result<Received<Receipt>> {
        if crate::privacy::is_erased(&mut *self.pool.acquire().await?, tenant, &event.customer_id).await? {
            return Ok(Received::Erased);
        }
        let problems = self.event_problems(tenant, &event).await?;
        if problems.is_empty() {
            return accepted(self.event(tenant, event).await);
        }
        self.hold(
            tenant,
            Hold {
                kind: "event",
                source,
                dedupe_key: event.event_id.to_string(),
                customer_id: &event.customer_id,
                payload: json!(event),
                problems,
            },
        )
        .await
    }

    async fn event_problems(&self, tenant: Uuid, event: &Event) -> Result<Vec<Problem>> {
        let mut out = vec![];
        check_customer_id(&event.customer_id, &mut out);
        if event.event_type.trim().is_empty() || event.event_type.len() > 256 {
            out.push(problem("event_type", "the event type must be 1 to 256 characters"));
        } else if [AUDIENCE_ENTERED, AUDIENCE_EXITED].contains(&event.event_type.as_str()) {
            out.push(problem("event_type", "audience changes must use an audience route"));
        }
        let s = settings(&self.pool, tenant).await?;
        check_time(event.occurred_at, self.clock.now(), s.max_event_age_seconds, &mut out);
        if !event.data.is_object() {
            out.push(problem("data", "'data' must be an object"));
            return Ok(out);
        }
        let fields: Option<Value> =
            sqlx::query_scalar("SELECT fields FROM event_contracts WHERE tenant_id=$1 AND event_type=$2")
                .bind(tenant)
                .bind(&event.event_type)
                .fetch_optional(&self.pool)
                .await?;
        match fields {
            Some(f) => serde_json::from_value::<Vec<Field>>(f)
                .map_err(|e| Error::Invalid(format!("stored contract is unreadable: {e}")))?
                .iter()
                .for_each(|f| f.check(&event.data, &mut out)),
            None if s.unknown_events == "quarantine" => {
                out.push(problem("unknown_event", "this event type has no contract"))
            }
            None => {}
        }
        Ok(out)
    }

    /// An audience change from outside.
    pub async fn receive_audience_change(
        &self,
        tenant: Uuid,
        source: &str,
        change: AudienceChange,
    ) -> Result<Received<AudienceOutcome>> {
        if crate::privacy::is_erased(&mut *self.pool.acquire().await?, tenant, &change.customer_id).await? {
            return Ok(Received::Erased);
        }
        let mut problems = vec![];
        check_customer_id(&change.customer_id, &mut problems);
        if change.audience_id.trim().is_empty() || change.audience_id.len() > 256 {
            problems.push(problem("audience_id", "the audience id must be 1 to 256 characters"));
        }
        // Old changes are fine: a first sync replays history, and only the
        // latest state per customer counts.
        check_time(change.occurred_at, self.clock.now(), i64::MAX, &mut problems);
        let origin: Option<String> =
            sqlx::query_scalar("SELECT origin FROM audiences WHERE tenant_id=$1 AND audience_id=$2")
                .bind(tenant)
                .bind(&change.audience_id)
                .fetch_optional(&self.pool)
                .await?;
        if origin.as_deref() == Some("import") {
            problems.push(problem(
                "audience_id",
                "this audience is an uploaded list, not a synced one",
            ));
        }
        if problems.is_empty() {
            return accepted(self.audience_change(tenant, change).await);
        }
        self.hold(
            tenant,
            Hold {
                kind: "audience_change",
                source,
                dedupe_key: format!(
                    "{}:{}:{}:{}",
                    change.audience_id, change.customer_id, change.entered, change.occurred_at
                ),
                customer_id: &change.customer_id,
                payload: json!(change),
                problems,
            },
        )
        .await
    }

    async fn hold<T>(&self, tenant: Uuid, h: Hold<'_>) -> Result<Received<T>> {
        // Postgres text cannot hold NUL, which a broken sender may well send.
        let clean = |s: &str| s.replace('\0', "\u{fffd}");
        let payload = serde_json::from_str(&h.payload.to_string().replace("\\u0000", "\\ufffd")).unwrap_or(Value::Null);
        // DO UPDATE only so that RETURNING also gives the id of a repeat.
        let quarantine_id = sqlx::query_scalar(
            "INSERT INTO quarantine (id, tenant_id, source, kind, dedupe_key, customer_id, payload, problems, created_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)
             ON CONFLICT (tenant_id, kind, dedupe_key) DO UPDATE SET source=quarantine.source RETURNING id",
        )
        .bind(Uuid::new_v4())
        .bind(tenant)
        .bind(h.source)
        .bind(h.kind)
        .bind(clean(&h.dedupe_key))
        .bind(clean(&h.customer_id.chars().take(256).collect::<String>()))
        .bind(payload)
        .bind(json!(h.problems))
        .bind(self.clock.now())
        .fetch_one(&self.pool)
        .await?;
        Ok(Received::Quarantined {
            quarantine_id,
            problems: h.problems,
        })
    }

    /// Lets a quarantined item through. `corrected` replaces the payload.
    /// It is checked again unless `force`, and even then a customer id that
    /// cannot be a person is refused.
    pub async fn release(
        &self,
        tenant: Uuid,
        id: Uuid,
        corrected: Option<Value>,
        force: bool,
        actor: &str,
    ) -> Result<Value> {
        let item = quarantined(&self.pool, tenant, id).await?;
        if item.status != "open" {
            return Err(Error::Conflict(format!("this item was already {}", item.status)));
        }
        let was_corrected = corrected.is_some();
        let payload = corrected.unwrap_or(item.payload);
        let unreadable =
            |e: serde_json::Error| Error::Invalid(format!("the payload is not a valid {}: {e}", item.kind));
        let still_wrong = |p: Vec<Problem>| {
            let list: Vec<_> = p.into_iter().map(|p| p.message).collect();
            Error::Invalid(format!("still has problems: {}", list.join("; ")))
        };
        // Applying is idempotent (event id, membership state, entry key), so a
        // crash before the item is marked released is safe to repeat.
        let outcome = match item.kind.as_str() {
            "event" => {
                let event: Event = serde_json::from_value(payload).map_err(unreadable)?;
                let mut p = self.event_problems(tenant, &event).await?;
                if force {
                    p.retain(|p| ["customer_id", "event_type", "data"].contains(&p.code.as_str()));
                }
                if !p.is_empty() {
                    return Err(still_wrong(p));
                }
                json!(self.event(tenant, event).await?)
            }
            "audience_change" => {
                let change: AudienceChange = serde_json::from_value(payload).map_err(unreadable)?;
                let mut p = vec![];
                check_customer_id(&change.customer_id, &mut p);
                if !p.is_empty() {
                    return Err(still_wrong(p));
                }
                json!(self.audience_change(tenant, change).await?)
            }
            _ => json!(self.release_entry(tenant, &item.customer_id, payload).await?),
        };
        self.resolve(
            tenant,
            id,
            "released",
            json!({"corrected": was_corrected, "force": force}),
            actor,
        )
        .await?;
        Ok(outcome)
    }

    pub async fn discard(&self, tenant: Uuid, id: Uuid, actor: &str) -> Result<()> {
        quarantined(&self.pool, tenant, id).await?;
        self.resolve(tenant, id, "discarded", json!({}), actor).await
    }

    async fn resolve(&self, tenant: Uuid, id: Uuid, status: &str, detail: Value, actor: &str) -> Result<()> {
        let (now, mut tx) = (self.clock.now(), self.pool.begin().await?);
        let n = sqlx::query(
            "UPDATE quarantine SET status=$3, resolved_at=$4, resolved_by=$5 WHERE tenant_id=$1 AND id=$2 AND status='open'",
        )
        .bind(tenant)
        .bind(id)
        .bind(status)
        .bind(now)
        .bind(actor)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n == 0 {
            return Err(Error::Conflict("this item was already resolved".into()));
        }
        audit(
            &mut tx,
            now,
            tenant,
            actor,
            &format!("quarantine.{status}"),
            &id.to_string(),
            detail,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Undoes a bad load: stops every journey it started and withdraws the
    /// messages not yet sent. What was already sent is counted, not hidden.
    pub async fn cancel_batch(&self, tenant: Uuid, batch: &str, actor: &str) -> Result<Value> {
        let (now, mut tx) = (self.clock.now(), self.pool.begin().await?);
        // Locking the executions first fences off any worker in the middle of one.
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE executions SET
                status=CASE WHEN finished_at IS NULL THEN 'cancelled' ELSE status END,
                exit_reason=CASE WHEN finished_at IS NULL THEN 'batch_cancelled' ELSE exit_reason END,
                finished_at=COALESCE(finished_at,$3), updated_at=$3, wake_at=NULL, paused_from=NULL, lease_token=NULL, lease_until=NULL
             WHERE tenant_id=$1 AND batch_id=$2 RETURNING id",
        )
        .bind(tenant)
        .bind(batch)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        // Runs of the load already archived are finished; their entries go too.
        let archived: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM archived_executions WHERE tenant_id=$1 AND batch_id=$2")
                .bind(tenant)
                .bind(batch)
                .fetch_all(&mut *tx)
                .await?;
        if ids.is_empty() && archived.is_empty() {
            // A backfill starts nothing: its analytics rows alone make a batch.
            let loaded: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM analytics_events WHERE tenant_id=$1 AND batch_id=$2)")
                    .bind(tenant)
                    .bind(batch)
                    .fetch_one(&mut *tx)
                    .await?;
            if !loaded {
                return Err(Error::NotFound("batch"));
            }
        }
        sqlx::query("DELETE FROM event_subscriptions WHERE execution_id=ANY($1)")
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        let withdrawn = sqlx::query(
            "UPDATE outbox_messages SET status='cancelled', finished_at=$2, lease_token=NULL, lease_until=NULL,
             detail='{\"reason\":\"batch_cancelled\"}' WHERE execution_id=ANY($1) AND status='queued'",
        )
        .bind(&ids)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let already_sent: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM outbox_messages WHERE execution_id=ANY($1) AND status IN ('sending','sent','unknown')",
        )
        .bind(&ids)
        .fetch_one(&mut *tx)
        .await?;
        let cancelled: i64 =
            sqlx::query_scalar("SELECT count(*) FROM executions WHERE id=ANY($1) AND exit_reason='batch_cancelled'")
                .bind(&ids)
                .fetch_one(&mut *tx)
                .await?;
        let ids: Vec<Uuid> = ids.into_iter().chain(archived).collect();
        // The load's own events and entries never really happened. What was
        // sent because of it did, so messages stay.
        sqlx::query(
            "DELETE FROM analytics_events WHERE tenant_id=$1 AND (batch_id=$2 OR (execution_id=ANY($3) AND event_name LIKE 'journey.%')
                OR (event_name='journey.finished' AND properties->>'execution_id' = ANY($3::text[])))",
        )
        .bind(tenant)
        .bind(batch)
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
        let result = json!({"executions_cancelled": cancelled, "messages_withdrawn": withdrawn, "messages_already_sent": already_sent});
        audit(&mut tx, now, tenant, actor, "batch.cancel", batch, result.clone()).await?;
        tx.commit().await?;
        Ok(result)
    }
}

// ---- Review ----

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Quarantined {
    pub id: Uuid,
    pub source: String,
    pub kind: String,
    pub customer_id: String,
    pub payload: Value,
    pub problems: Value,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub resolved_by: Option<String>,
}
const COLS: &str = "id, source, kind, customer_id, payload, problems, status, created_at, resolved_at, resolved_by";

pub async fn list_quarantine(pool: &PgPool, tenant: Uuid, status: &str, limit: i64) -> Result<Vec<Quarantined>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM quarantine WHERE tenant_id=$1 AND status=$2 ORDER BY created_at DESC, id LIMIT $3"
    ))
    .bind(tenant)
    .bind(status)
    .bind(limit.clamp(1, 1000))
    .fetch_all(pool)
    .await?)
}

pub async fn quarantined(pool: &PgPool, tenant: Uuid, id: Uuid) -> Result<Quarantined> {
    sqlx::query_as(&format!("SELECT {COLS} FROM quarantine WHERE tenant_id=$1 AND id=$2"))
        .bind(tenant)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::NotFound("quarantined item"))
}

/// What came in over the last 24 hours, and what is wrong with it.
pub async fn health(pool: &PgPool, tenant: Uuid, now: DateTime<Utc>) -> Result<Value> {
    let since = now - Duration::hours(24);
    let accepted: Vec<(String, i64, DateTime<Utc>)> = sqlx::query_as(
        "SELECT event_type, count(*), max(received_at) FROM event_inbox WHERE tenant_id=$1 AND received_at > $2
         GROUP BY event_type ORDER BY 2 DESC LIMIT 100",
    )
    .bind(tenant)
    .bind(since)
    .fetch_all(pool)
    .await?;
    let open: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT source, p->>'code', count(*) FROM quarantine, jsonb_array_elements(problems) p
         WHERE tenant_id=$1 AND status='open' GROUP BY 1,2 ORDER BY 3 DESC LIMIT 100",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    let by_source = open
        .into_iter()
        .fold(BTreeMap::<String, Vec<Value>>::new(), |mut m, (source, code, n)| {
            m.entry(source).or_default().push(json!({"problem": code, "count": n}));
            m
        });
    Ok(json!({
        "accepted_last_24h": accepted.into_iter()
            .map(|(t, n, last)| json!({"event_type": t, "count": n, "last_received_at": last})).collect::<Vec<_>>(),
        "quarantined_by_source": by_source,
    }))
}

/// Quarantine can hold personal data, so it does not keep it for ever.
pub async fn purge(pool: &PgPool, now: DateTime<Utc>) -> Result<u64> {
    crate::limits::purge(pool, now).await?;
    crate::channels::conversations::purge(pool, now).await?;
    crate::engagement::purge(pool, now).await?;
    Ok(sqlx::query("DELETE FROM quarantine WHERE created_at < $1")
        .bind(now - Duration::days(QUARANTINE_DAYS))
        .execute(pool)
        .await?
        .rows_affected())
}
