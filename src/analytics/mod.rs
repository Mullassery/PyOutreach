//! Journey analytics and attribution.
//!
//! * `events`: taking analytics events in. Journeys and messages are recorded
//!   by the database triggers in migration 0006, in the engine's transactions.
//! * `members`: who is in a cohort, when their clock started, when they
//!   converted, and how they can be grouped. Most reports are folds over it.
//! * `cohorts`, `attribution`, `journeys`, `lift`, `trends`, `experiment`: the reports.
//! * `freshness`: how late data arrives, and from when numbers are provisional.
//! * `stats`: the arithmetic, with no database in it.
//!
//! Reports read the `analytics` view and nothing of the engine's own.

pub mod attribution;
pub mod cohorts;
pub mod events;
pub mod experiment;
pub mod freshness;
pub mod journeys;
pub mod lift;
pub mod members;
pub mod stats;
pub mod trends;

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{audit, Error, Result, Tx};

pub type Query<'a> = sqlx::QueryBuilder<'a, sqlx::Postgres>;
/// Amounts are never added up across currencies.
pub type Money = BTreeMap<String, f64>;

pub(crate) fn add_money(to: &mut Money, from: &Money, share: f64) {
    for (currency, amount) in from {
        *to.entry(currency.clone()).or_default() += amount * share;
    }
}

// ---- Goals ----

/// What counts as a conversion.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Goal {
    pub name: String,
    /// The event that shows it happened.
    pub event: String,
    /// Fields the event must have, such as `{"stage": "CUSTOMER"}`.
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub matches: Option<Value>,
    /// Counted once per value of this field, such as `["deal_id"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unique_by: Vec<String>,
    /// Where the amount is. By default the event's `revenue`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revenue_path: Vec<String>,
    /// Multiplies it: 0.01 for cents.
    #[serde(default = "one")]
    pub revenue_scale: f64,
    /// Where the currency is. By default the event's `currency`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub currency_path: Vec<String>,
}
fn one() -> f64 {
    1.0
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct SavedGoal {
    pub key: String,
    #[sqlx(json)]
    #[serde(flatten)]
    pub config: Goal,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

pub async fn goals(pool: &PgPool, tenant: Uuid) -> Result<Vec<SavedGoal>> {
    Ok(sqlx::query_as(
        "SELECT key, config, updated_by, updated_at FROM analytics_goals WHERE tenant_id=$1 ORDER BY key",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?)
}

pub async fn save_goal(
    pool: &PgPool,
    tenant: Uuid,
    key: &str,
    goal: &Goal,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<SavedGoal> {
    let invalid = |m: &str| Err(Error::Invalid(m.into()));
    if key.trim().is_empty() || key.len() > 100 || goal.name.trim().is_empty() || goal.event.trim().is_empty() {
        return invalid("a goal needs a key of at most 100 characters, a name and an event");
    }
    if goal.matches.as_ref().is_some_and(|m| !m.is_object()) {
        return invalid("'match' must be an object of fields and values");
    }
    if !goal.revenue_scale.is_finite() || goal.revenue_scale <= 0.0 {
        return invalid("revenue_scale must be above 0");
    }
    let mut tx = pool.begin().await?;
    let saved = sqlx::query_as(
        "INSERT INTO analytics_goals VALUES ($1,$2,$3,$4,$5) ON CONFLICT (tenant_id, key)
         DO UPDATE SET config=$3, updated_by=$4, updated_at=$5 RETURNING key, config, updated_by, updated_at",
    )
    .bind(tenant)
    .bind(key)
    .bind(json!(goal))
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    audit(&mut tx, now, tenant, actor, "goal.save", key, json!(goal)).await?;
    tx.commit().await?;
    Ok(saved)
}

pub async fn remove_goal(pool: &PgPool, tenant: Uuid, key: &str, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query("DELETE FROM analytics_goals WHERE tenant_id=$1 AND key=$2")
        .bind(tenant)
        .bind(key)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(Error::NotFound("goal"));
    }
    audit(&mut tx, now, tenant, actor, "goal.delete", key, json!({})).await?;
    Ok(tx.commit().await?)
}

// ---- What a report is asked for ----

/// One set of parameters for every report, so they mean the same everywhere.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Params {
    pub goal: Option<String>,
    /// The period. By default the 90 days up to now.
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    /// Up to three dimensions, separated by commas.
    pub by: Option<String>,
    /// `{"source": "google"}`
    #[serde(rename = "where")]
    pub filter: Option<String>,
    pub start: Option<String>,
    pub window_days: Option<i64>,
    pub journey_id: Option<String>,
    pub version: Option<i32>,
    pub touch: Option<String>,
    pub lookback_days: Option<i64>,
    pub half_life_days: Option<f64>,
    pub weights: Option<String>,
    pub split: Option<String>,
    pub steps: Option<String>,
    pub event: Option<String>,
    pub limit: Option<usize>,
    /// A studio email, for `experiment`.
    pub template: Option<String>,
    /// Read by the key check.
    pub sandbox: Option<String>,
}

/// A report in the making: one consistent snapshot, read only, and stopped if
/// it takes so long that it would get in the way of the journeys.
pub struct Report<'a> {
    pub tx: Tx<'a>,
    pub tenant: Uuid,
    pub now: DateTime<Utc>,
    pub p: &'a Params,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

pub async fn run(pool: &PgPool, tenant: Uuid, now: DateTime<Utc>, name: &str, p: &Params) -> Result<Value> {
    let mut r = Report::open(pool, tenant, now, p).await?;
    match name {
        "overview" => r.overview().await,
        "experiment" => r.experiment().await,
        "cohorts" => r.cohorts().await,
        "velocity" => r.velocity().await,
        "retention" => r.retention().await,
        "attribution" => r.attribution().await,
        "paths" => r.paths().await,
        "journeys" => r.journeys().await,
        "steps" => r.steps().await,
        "funnel" => r.funnel().await,
        "lift" => r.lift().await,
        "overlap" => r.overlap().await,
        "frequency" => r.frequency().await,
        "event-names" => r.event_names().await,
        "freshness" => r.freshness().await,
        _ => Err(Error::NotFound("report")),
    }
}

impl<'a> Report<'a> {
    pub async fn open(pool: &PgPool, tenant: Uuid, now: DateTime<Utc>, p: &'a Params) -> Result<Self> {
        let to = p.to.unwrap_or(now);
        let from = p.from.unwrap_or(to - Duration::days(90));
        if from >= to || to - from > Duration::days(3 * 366) {
            return Err(Error::Invalid(
                "'from' must be before 'to', and at most 3 years before".into(),
            ));
        }
        let mut tx = pool.begin().await?;
        for sql in [
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY",
            "SET LOCAL statement_timeout='60s'",
        ] {
            sqlx::query(sql).execute(&mut *tx).await?;
        }
        Ok(Report {
            tx,
            tenant,
            now,
            p,
            from,
            to,
        })
    }

    pub async fn goal(&mut self) -> Result<Goal> {
        let key = self.p.goal.as_deref().ok_or_else(|| {
            Error::Invalid("name a 'goal'; PUT /v1/analytics/goals/:key says what counts as a conversion".into())
        })?;
        let raw: Option<Value> = sqlx::query_scalar("SELECT config FROM analytics_goals WHERE tenant_id=$1 AND key=$2")
            .bind(self.tenant)
            .bind(key)
            .fetch_optional(&mut *self.tx)
            .await?;
        serde_json::from_value(raw.ok_or(Error::NotFound("goal"))?)
            .map_err(|e| Error::Invalid(format!("the stored goal is unreadable: {e}")))
    }

    pub fn window_days(&self) -> Result<i64> {
        days("window_days", self.p.window_days, 30)
    }

    pub fn journey_ids(&self) -> Result<Vec<Uuid>> {
        let ids = self.p.journey_id.iter().flat_map(|s| s.split(','));
        ids.map(|s| {
            Uuid::parse_str(s.trim()).map_err(|_| Error::Invalid(format!("journey_id '{s}' is not a journey id")))
        })
        .collect()
    }

    /// For reports about one journey: its name, and the version asked for,
    /// published, or last published.
    pub async fn journey(&mut self) -> Result<(Uuid, String, i32, crate::graph::Graph)> {
        let ids = self.journey_ids()?;
        let [id] = ids[..] else {
            return Err(Error::Invalid("name one journey_id".into()));
        };
        let row: Option<(String, i32, Value)> = sqlx::query_as(
            "SELECT j.name, v.version, v.graph FROM journeys j JOIN journey_versions v ON v.journey_id=j.id
             WHERE j.tenant_id=$1 AND j.id=$2 AND ($3::int IS NULL OR v.version=$3)
             ORDER BY (v.version=j.published_version) DESC NULLS LAST, v.version DESC LIMIT 1",
        )
        .bind(self.tenant)
        .bind(id)
        .bind(self.p.version)
        .fetch_optional(&mut *self.tx)
        .await?;
        let (name, version, graph) = row.ok_or(Error::NotFound("published journey version"))?;
        Ok((id, name, version, crate::intake::stored_graph(graph)?))
    }
}

pub(crate) fn days(what: &str, given: Option<i64>, default: i64) -> Result<i64> {
    let d = given.unwrap_or(default);
    if !(1..=366).contains(&d) {
        return Err(Error::Invalid(format!("{what} must be 1 to 366")));
    }
    Ok(d)
}

/// `conv(uid, person, at, event_id, revenue, currency)`: the conversions,
/// each once.
pub(crate) fn push_conversions(q: &mut Query<'_>, tenant: Uuid, goal: &Goal) {
    q.push("conv AS MATERIALIZED (SELECT DISTINCT ON (uid) * FROM (SELECT ");
    if goal.unique_by.is_empty() {
        q.push("COALESCE(conversion_id, 'event:' || event_id)");
    } else {
        q.push("COALESCE(properties #>> ").push_bind(goal.unique_by.clone());
        q.push(", 'event:' || event_id)");
    }
    q.push(" AS uid, person, customer_id IS NULL AS unknown_person, occurred_at AS at, event_id, (");
    if goal.revenue_path.is_empty() {
        q.push("revenue");
    } else {
        q.push("analytics_number(properties #>> ")
            .push_bind(goal.revenue_path.clone())
            .push(")");
    }
    q.push(" * ")
        .push_bind(goal.revenue_scale)
        .push("::numeric)::float8 AS revenue, COALESCE(");
    if goal.currency_path.is_empty() {
        q.push("currency");
    } else {
        q.push("upper(properties #>> ")
            .push_bind(goal.currency_path.clone())
            .push(")");
    }
    q.push(", 'unknown') AS currency FROM analytics WHERE tenant_id=")
        .push_bind(tenant);
    q.push(" AND event_name=").push_bind(goal.event.clone());
    q.push(" AND properties @> ")
        .push_bind(goal.matches.clone().unwrap_or_else(|| json!({})));
    q.push(") c ORDER BY uid, unknown_person, at)");
}

/// Came to us from somewhere: an event that names a source or a campaign.
pub(crate) const VISIT: &str = "(origin <> 'pyoutreach' AND (source IS NOT NULL OR campaign_id IS NOT NULL))";
