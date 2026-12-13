//! Analytics events from outside. They never start or move a journey, so they
//! may be old, out of order and about people nobody has identified yet.
//! `POST /v1/events` does both: it reaches journeys and is recorded here.
//!
//! What a customer did with one of our messages (`email.opened` with its
//! `message_id`) is recorded as `message.opened` of that message and its
//! journey, as `POST /v1/events` does, so engagement reported late or loaded
//! afterwards counts in every report.
//!
//! `backfill` loads many rows at once, as JSON, NDJSON or CSV, always under a
//! batch id so the whole load can be taken back.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::intake::{check_id, lock_customer, Event, Intake};
use crate::{privacy, Error, Result};

pub const MAX_BATCH: usize = 1000;
/// Rows in one backfill.
pub const MAX_BACKFILL: usize = 100_000;
/// What a customer can do with a message, as in migration 0006.
const VERBS: [&str; 8] = [
    "delivered",
    "displayed",
    "opened",
    "clicked",
    "replied",
    "bounced",
    "complained",
    "unsubscribed",
];
const MAX_PROPERTIES: usize = 64 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Canonical {
    pub event_id: String,
    pub event_name: String,
    pub event_timestamp: DateTime<Utc>,
    pub customer_id: Option<String>,
    /// With `customer_id` too, links the visitor to the customer.
    pub anonymous_id: Option<String>,
    pub source: Option<String>,
    pub medium: Option<String>,
    pub campaign_id: Option<String>,
    pub channel: Option<String>,
    pub conversion_id: Option<String>,
    pub revenue: Option<f64>,
    pub currency: Option<String>,
    #[serde(default)]
    pub properties: Map<String, Value>,
}

#[derive(Debug, Default, Serialize)]
pub struct Taken {
    pub accepted: usize,
    pub duplicates: usize,
    /// About someone who was erased, so not kept.
    pub erased: usize,
    pub rejected: Vec<Rejected>,
}
#[derive(Debug, Serialize)]
pub struct Rejected {
    pub index: usize,
    pub problem: String,
}

#[derive(Debug, PartialEq)]
pub enum Added {
    Accepted,
    Duplicate,
}

pub async fn take(
    pool: &PgPool,
    tenant: Uuid,
    origin: &str,
    batch: Option<&str>,
    events: Vec<Value>,
    now: DateTime<Utc>,
) -> Result<Taken> {
    if events.is_empty() || events.len() > MAX_BATCH {
        return Err(Error::Invalid(format!("send 1 to {MAX_BATCH} events at a time")));
    }
    let mut out = Taken::default();
    for (index, raw) in events.into_iter().enumerate() {
        let done = match serde_json::from_value::<Canonical>(raw) {
            Ok(e) => add(pool, tenant, origin, batch, &e, now).await,
            Err(e) => Err(Error::Invalid(e.to_string())),
        };
        match done {
            Ok(Added::Accepted) => out.accepted += 1,
            Ok(Added::Duplicate) => out.duplicates += 1,
            Err(Error::Erased) => out.erased += 1,
            Err(Error::Invalid(problem)) => out.rejected.push(Rejected { index, problem }),
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

pub async fn add(
    pool: &PgPool,
    tenant: Uuid,
    origin: &str,
    batch: Option<&str>,
    e: &Canonical,
    now: DateTime<Utc>,
) -> Result<Added> {
    check_id("event_id", &e.event_id)?;
    check_id("event_name", &e.event_name)?;
    if e.event_timestamp > now + Duration::minutes(10) {
        return Err(Error::Invalid("event_timestamp is in the future".into()));
    }
    if e.revenue.is_some_and(|r| !r.is_finite() || r.abs() > 1e15) {
        return Err(Error::Invalid("revenue is not a usable amount".into()));
    }
    let properties = Value::Object(e.properties.clone());
    if properties.to_string().len() > MAX_PROPERTIES {
        return Err(Error::Invalid("properties are larger than 64 KB".into()));
    }
    let person = match (&e.customer_id, &e.anonymous_id) {
        (Some(c), _) => c,
        (None, Some(a)) => a,
        (None, None) => return Err(Error::Invalid("customer_id or anonymous_id is required".into())),
    };
    check_id("customer_id", person)?;
    if let Some(a) = &e.anonymous_id {
        check_id("anonymous_id", a)?;
    }
    let (mut tx, resolved) = lock_customer(pool, tenant, person).await?;
    for id in [Some(person), Some(&resolved), e.anonymous_id.as_ref()]
        .into_iter()
        .flatten()
    {
        if privacy::is_erased(&mut tx, tenant, id).await? {
            return Err(Error::Erased);
        }
    }
    let customer = match (&e.customer_id, &e.anonymous_id) {
        (Some(_), a) => {
            if let Some(a) = a {
                sqlx::query("SELECT analytics_link($1,$2,$3,$4)")
                    .bind(tenant)
                    .bind(a)
                    .bind(&resolved)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
            }
            Some(resolved)
        }
        (None, a) => {
            // The same lock as analytics_link, so a link in progress is seen.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1 || ':anonymous:' || $2, 0))")
                .bind(tenant.to_string())
                .bind(a)
                .execute(&mut *tx)
                .await?;
            sqlx::query_scalar("SELECT customer_id FROM analytics_identities WHERE tenant_id=$1 AND anonymous_id=$2")
                .bind(tenant)
                .bind(a)
                .fetch_optional(&mut *tx)
                .await?
        }
    };
    if let Some(n) = engagement(&mut tx, tenant, customer.as_deref(), e, batch, now).await? {
        tx.commit().await?;
        return Ok(if n == 1 { Added::Accepted } else { Added::Duplicate });
    }
    let n = sqlx::query(
        "INSERT INTO analytics_events (tenant_id, event_id, origin, event_name, occurred_at, received_at, customer_id, anonymous_id,
            source, medium, campaign_id, channel, conversion_id, revenue, currency, properties, batch_id)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8, COALESCE($9, analytics_text($16,'utm_source')), COALESCE($10, analytics_text($16,'utm_medium')),
            COALESCE($11, analytics_text($16,'utm_campaign')), $12, COALESCE($13, analytics_text($16,'conversion_id')),
            COALESCE($14::numeric, analytics_number($16->>'revenue')), upper(COALESCE($15, analytics_text($16,'currency'))), $16, $17)
         ON CONFLICT DO NOTHING",
    )
    .bind(tenant)
    .bind(&e.event_id)
    .bind(origin)
    .bind(&e.event_name)
    .bind(e.event_timestamp)
    .bind(now)
    .bind(customer)
    .bind(&e.anonymous_id)
    .bind(&e.source)
    .bind(&e.medium)
    .bind(&e.campaign_id)
    .bind(&e.channel)
    .bind(&e.conversion_id)
    .bind(e.revenue)
    .bind(&e.currency)
    .bind(properties)
    .bind(batch)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(if n == 1 { Added::Accepted } else { Added::Duplicate })
}

/// Records `<channel>.<verb>` about one of our messages as `message.<verb>`
/// of that message, with its journey. `None` when it is not about one.
async fn engagement(
    tx: &mut crate::Tx<'_>,
    tenant: Uuid,
    customer: Option<&str>,
    e: &Canonical,
    batch: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<u64>> {
    let Some((channel, verb)) = e.event_name.split_once('.') else {
        return Ok(None);
    };
    let message = e
        .properties
        .get("message_id")
        .and_then(Value::as_str)
        .and_then(|m| Uuid::parse_str(m).ok());
    let (Some(customer), Some(message), true) = (customer, message, VERBS.contains(&verb)) else {
        return Ok(None);
    };
    let n = sqlx::query(
        "INSERT INTO analytics_events (tenant_id, event_id, origin, event_name, occurred_at, received_at, customer_id, source,
            channel, journey_id, journey_version, journey_step_id, execution_id, message_id, properties, batch_id)
         SELECT o.tenant_id, $4, 'pyoutreach', 'message.' || $6, $7, $8, o.customer_id, 'journey', o.channel,
            x.journey_id, x.version, o.node_id, o.execution_id, o.id, $9, $10
         FROM outbox_messages o JOIN executions x ON x.id=o.execution_id
         WHERE o.id=$1 AND o.tenant_id=$2 AND o.customer_id=$3 AND o.channel=$5
         ON CONFLICT DO NOTHING",
    )
    .bind(message)
    .bind(tenant)
    .bind(customer)
    .bind(&e.event_id)
    .bind(channel)
    .bind(verb)
    .bind(e.event_timestamp)
    .bind(now)
    .bind(Value::Object(e.properties.clone()))
    .bind(batch)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if n == 1 {
        return Ok(Some(1));
    }
    // A duplicate, or not one of ours: tell them apart.
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM outbox_messages WHERE id=$1 AND tenant_id=$2 AND customer_id=$3 AND channel=$4)",
    )
    .bind(message)
    .bind(tenant)
    .bind(customer)
    .bind(channel)
    .fetch_one(&mut **tx)
    .await?;
    Ok(known.then_some(0))
}

// ---- Backfill ----

/// What a backfill did.
#[derive(Debug, Default, Serialize)]
pub struct Backfilled {
    pub batch_id: String,
    #[serde(flatten)]
    pub taken: Taken,
    /// When the earliest and latest accepted rows happened: reports for
    /// this time changed.
    pub earliest: Option<DateTime<Utc>>,
    pub latest: Option<DateTime<Utc>>,
    /// Rows rejected; `rejected` lists the first thousand.
    pub rejected_total: usize,
}

/// The rows of a backfill, as sent.
pub enum Rows<'a> {
    /// A JSON list, or `{"events": [...]}`.
    Json(&'a [u8]),
    /// One JSON object a line.
    Ndjson(&'a [u8]),
    /// A header row with `event_id`, `event_name`, `event_timestamp` and
    /// `customer_id` or `anonymous_id`; other known fields if wanted; any
    /// other column goes into `properties`.
    Csv(&'a [u8]),
}

const COLUMNS: [&str; 12] = [
    "event_id",
    "event_name",
    "event_timestamp",
    "customer_id",
    "anonymous_id",
    "source",
    "medium",
    "campaign_id",
    "channel",
    "conversion_id",
    "revenue",
    "currency",
];

impl Rows<'_> {
    fn parse(&self) -> Result<Vec<Value>> {
        let bad = |what: &str, e: String| Error::Invalid(format!("the {what} is not readable: {e}"));
        let rows = match self {
            Rows::Json(raw) => match serde_json::from_slice::<Value>(raw).map_err(|e| bad("JSON", e.to_string()))? {
                Value::Array(rows) => rows,
                Value::Object(mut o) => match o.remove("events") {
                    Some(Value::Array(rows)) => rows,
                    _ => return Err(Error::Invalid("send a list of events, or {\"events\": [...]}".into())),
                },
                _ => return Err(Error::Invalid("send a list of events, or {\"events\": [...]}".into())),
            },
            Rows::Ndjson(raw) => std::str::from_utf8(raw)
                .map_err(|e| bad("NDJSON", e.to_string()))?
                .lines()
                .filter(|l| !l.trim().is_empty())
                .enumerate()
                .map(|(i, l)| serde_json::from_str(l).map_err(|e| bad("NDJSON", format!("line {}: {e}", i + 1))))
                .collect::<Result<_>>()?,
            Rows::Csv(raw) => {
                let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(*raw);
                let headers: Vec<String> = reader
                    .headers()
                    .map_err(|e| bad("CSV", e.to_string()))?
                    .iter()
                    .map(|h| h.trim().to_string())
                    .collect();
                let mut rows = vec![];
                for record in reader.records() {
                    let record = record.map_err(|e| bad("CSV", e.to_string()))?;
                    let (mut row, mut properties) = (Map::new(), Map::new());
                    for (h, v) in headers.iter().zip(record.iter()) {
                        if v.is_empty() {
                            continue;
                        }
                        let value = match h.as_str() {
                            "revenue" => v.parse::<f64>().map(Value::from).unwrap_or_else(|_| Value::from(v)),
                            _ => Value::from(v),
                        };
                        if COLUMNS.contains(&h.as_str()) {
                            row.insert(h.clone(), value);
                        } else {
                            properties.insert(h.strip_prefix("properties.").unwrap_or(h).to_string(), value);
                        }
                    }
                    row.insert("properties".into(), Value::Object(properties));
                    rows.push(Value::Object(row));
                }
                rows
            }
        };
        if rows.is_empty() || rows.len() > MAX_BACKFILL {
            return Err(Error::Invalid(format!("send 1 to {MAX_BACKFILL} rows at a time")));
        }
        Ok(rows)
    }
}

/// Loads history or late data for analytics only: nothing here starts,
/// wakes or moves a journey. Taken back with `POST /v1/batches/:id/cancel`.
pub async fn backfill(
    pool: &PgPool,
    tenant: Uuid,
    origin: &str,
    batch: &str,
    rows: Rows<'_>,
    now: DateTime<Utc>,
) -> Result<Backfilled> {
    let rows = rows.parse()?;
    let mut out = Backfilled {
        batch_id: batch.to_string(),
        ..Default::default()
    };
    for (index, raw) in rows.into_iter().enumerate() {
        let parsed = serde_json::from_value::<Canonical>(raw).map_err(|e| Error::Invalid(e.to_string()));
        let done = match &parsed {
            Ok(e) => add(pool, tenant, origin, Some(batch), e, now).await,
            Err(e) => Err(Error::Invalid(e.to_string())),
        };
        match done {
            Ok(Added::Accepted) => {
                out.taken.accepted += 1;
                if let Ok(e) = &parsed {
                    let at = e.event_timestamp;
                    out.earliest = Some(out.earliest.map_or(at, |t| t.min(at)));
                    out.latest = Some(out.latest.map_or(at, |t| t.max(at)));
                }
            }
            Ok(Added::Duplicate) => out.taken.duplicates += 1,
            Err(Error::Erased) => out.taken.erased += 1,
            Err(Error::Invalid(problem)) => {
                out.rejected_total += 1;
                // The first thousand say why; the count says how many.
                if out.taken.rejected.len() < 1000 {
                    out.taken.rejected.push(Rejected { index, problem })
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

// ---- PyTagShield ----

/// PyTagShield's webhook destination (`pytagshield.event.v1`). It has already
/// applied consent. Fields we do not use are ignored and not stored.
#[derive(Debug, Deserialize)]
pub struct TagEvent {
    schema: String,
    event_id: String,
    event: String,
    distinct_id: String,
    timestamp: DateTime<Utc>,
    #[serde(default)]
    properties: Map<String, Value>,
}

/// `known` says that `distinct_id` is the customer id. Otherwise it names a
/// visitor, and the event is for analytics only.
pub async fn from_pytagshield(intake: &Intake, tenant: Uuid, known: bool, e: TagEvent) -> Result<Value> {
    if e.schema != "pytagshield.event.v1" {
        return Err(Error::Invalid(
            "unsupported schema, expected pytagshield.event.v1".into(),
        ));
    }
    if known {
        let event = Event {
            event_id: Uuid::parse_str(&e.event_id)
                .map_err(|_| Error::Invalid("event_id must be a UUID to reach journeys".into()))?,
            event_type: e.event,
            customer_id: e.distinct_id,
            occurred_at: e.timestamp,
            data: Value::Object(e.properties),
            batch_id: None,
        };
        return Ok(json!(intake.receive(tenant, "pytagshield", event).await?));
    }
    let text = |k: &str| e.properties.get(k).and_then(Value::as_str).map(String::from);
    let event = Canonical {
        customer_id: text("customer_id"),
        event_id: e.event_id,
        event_name: e.event,
        event_timestamp: e.timestamp,
        anonymous_id: Some(e.distinct_id),
        source: None,
        medium: None,
        campaign_id: None,
        channel: None,
        conversion_id: None,
        revenue: None,
        currency: None,
        properties: e.properties,
    };
    match add(&intake.pool, tenant, "pytagshield", None, &event, intake.clock.now()).await {
        Ok(Added::Accepted) => Ok(json!({"result": "accepted"})),
        Ok(Added::Duplicate) => Ok(json!({"result": "duplicate"})),
        Err(Error::Erased) => Ok(json!({"result": "erased"})),
        Err(e) => Err(e),
    }
}
