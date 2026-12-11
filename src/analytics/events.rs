//! Analytics events from outside. They never start or move a journey, so they
//! may be old, out of order and about people nobody has identified yet.
//! `POST /v1/events` does both: it reaches journeys and is recorded here.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::intake::{check_id, lock_customer, Event, Intake};
use crate::{privacy, Error, Result};

pub const MAX_BATCH: usize = 1000;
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
