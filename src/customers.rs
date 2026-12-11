//! Profiles and channel permissions, for running without PyCustomerHub.
//!
//! When PyCustomerHub is configured it owns both, and the API refuses to
//! write here, so there are never two copies to disagree.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::graph::Channel;
use crate::intake::{check_id, lock_known};
use crate::outbox::{ConsentSource, Decision};
use crate::runner::ProfileSource;
use crate::{privacy, Error, Result, Tx};

const MAX_PROFILE_BYTES: usize = 64 * 1024;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    /// Merged by top-level key. `null` removes a key.
    pub profile: Option<Map<String, Value>>,
    /// When the source changed it. An older change than the last is ignored.
    pub changed_at: Option<DateTime<Utc>>,
    /// Permission for marketing, by channel.
    #[serde(default)]
    pub marketing: BTreeMap<Channel, bool>,
    /// Where the person gave it, such as `signup form v3`.
    pub source: Option<String>,
    /// When they decided. Defaults to now.
    pub decided_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub archived: Option<bool>,
}

#[derive(Debug, Serialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Changed {
    Applied,
    /// Something newer is already stored.
    Stale,
}

pub async fn change(pool: &PgPool, tenant: Uuid, customer: &str, c: &Change, now: DateTime<Utc>) -> Result<Changed> {
    check_id("customer_id", customer)?;
    let invalid = |m: &str| Err(Error::Invalid(m.into()));
    let future = now + Duration::minutes(5);
    if c.changed_at.is_some_and(|t| t > future) || c.decided_at.is_some_and(|t| t > future) {
        // Stored, it would make every real change look old.
        return invalid("changed_at and decided_at cannot be in the future");
    }
    let source = c.source.as_deref().map(str::trim).unwrap_or_default();
    if source.len() > 200 || (source.is_empty() && !c.marketing.is_empty()) {
        return invalid("say where the marketing permission came from in 'source' (at most 200 characters)");
    }
    let (mut tx, customer) = lock_known(pool, tenant, customer).await?;
    let held: Option<(Value, Option<DateTime<Utc>>, bool)> =
        sqlx::query_as("SELECT profile, changed_at, archived FROM customers WHERE tenant_id=$1 AND customer_id=$2")
            .bind(tenant)
            .bind(&customer)
            .fetch_optional(&mut *tx)
            .await?;
    let (profile, changed_at, archived) = held.unwrap_or((json!({}), None, false));
    // Permissions carry their own time, so they are kept either way.
    for (channel, allowed) in &c.marketing {
        sqlx::query(
            "INSERT INTO channel_permissions VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (tenant_id, customer_id, channel)
             DO UPDATE SET allowed=$4, source=$5, decided_at=$6 WHERE channel_permissions.decided_at < $6
                OR (channel_permissions.decided_at = $6 AND NOT $4)",
        )
        .bind(tenant)
        .bind(&customer)
        .bind(channel.as_str())
        .bind(allowed)
        .bind(source)
        .bind(c.decided_at.unwrap_or(now))
        .execute(&mut *tx)
        .await?;
    }
    if matches!((c.changed_at, changed_at), (Some(new), Some(old)) if new < old) {
        tx.commit().await?;
        return Ok(Changed::Stale);
    }
    let mut profile = match profile {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    for (k, v) in c.profile.iter().flatten() {
        match v {
            Value::Null => profile.remove(k),
            v => profile.insert(k.clone(), v.clone()),
        };
    }
    let profile = Value::Object(profile);
    if profile.to_string().len() > MAX_PROFILE_BYTES {
        return invalid("the profile is larger than 64 KB");
    }
    let archive = c.archived.unwrap_or(archived);
    sqlx::query(
        "INSERT INTO customers VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (tenant_id, customer_id)
         DO UPDATE SET profile=$3, changed_at=$4, archived=$5, updated_at=$6",
    )
    .bind(tenant)
    .bind(&customer)
    .bind(profile)
    .bind(c.changed_at.or(changed_at))
    .bind(archive)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if archive && !archived {
        privacy::stop_journeys(&mut tx, tenant, &customer, "archived", now).await?;
    }
    tx.commit().await?;
    Ok(Changed::Applied)
}

#[derive(Debug, Serialize)]
pub struct Customer {
    customer_id: String,
    profile: Value,
    changed_at: Option<DateTime<Utc>>,
    archived: bool,
    marketing: Value,
}

pub async fn get(pool: &PgPool, tenant: Uuid, customer: &str) -> Result<Customer> {
    let (mut tx, id) = lock_known(pool, tenant, customer).await?;
    let row: Option<(Value, Option<DateTime<Utc>>, bool)> =
        sqlx::query_as("SELECT profile, changed_at, archived FROM customers WHERE tenant_id=$1 AND customer_id=$2")
            .bind(tenant)
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
    let (profile, changed_at, archived) = row.ok_or(Error::NotFound("customer"))?;
    let marketing = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_object_agg(channel, jsonb_build_object('allowed', allowed, 'source', source,
            'decided_at', decided_at)), '{}') FROM channel_permissions WHERE tenant_id=$1 AND customer_id=$2",
    )
    .bind(tenant)
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    Ok(Customer {
        customer_id: id,
        profile,
        changed_at,
        archived,
        marketing,
    })
}

/// `None` when nobody recorded an answer for this channel.
pub async fn permission(
    db: &mut PgConnection,
    tenant: Uuid,
    customer: &str,
    channel: &str,
) -> Result<Option<(bool, String)>> {
    Ok(sqlx::query_as(
        "SELECT allowed, source FROM channel_permissions WHERE tenant_id=$1 AND customer_id=$2 AND channel=$3",
    )
    .bind(tenant)
    .bind(customer)
    .bind(channel)
    .fetch_optional(db)
    .await?)
}

pub(crate) async fn exists(tx: &mut Tx<'_>, tenant: Uuid, customer: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM customers WHERE tenant_id=$1 AND customer_id=$2)")
            .bind(tenant)
            .bind(customer)
            .fetch_one(&mut **tx)
            .await?,
    )
}

/// Who has this email address or phone number. People may share one.
pub async fn find(pool: &PgPool, tenant: Uuid, field: &str, value: &str) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT customer_id FROM customers WHERE tenant_id=$1
            AND (lower(profile #>> ARRAY['core/contact@1.0', $2]) = lower($3) OR lower(profile ->> $2) = lower($3))",
    )
    .bind(tenant)
    .bind(field)
    .bind(value)
    .fetch_all(pool)
    .await?)
}

/// Sets corrected values where they are held. Returns the fields that are
/// not. `mixin:field` names one place; a plain name is looked for in the
/// usual ones.
pub(crate) async fn correct(
    tx: &mut Tx<'_>,
    tenant: Uuid,
    customer: &str,
    values: &Map<String, Value>,
) -> Result<Vec<String>> {
    let Some(mut profile): Option<Value> =
        sqlx::query_scalar("SELECT profile FROM customers WHERE tenant_id=$1 AND customer_id=$2 FOR UPDATE")
            .bind(tenant)
            .bind(customer)
            .fetch_optional(&mut **tx)
            .await?
    else {
        return Ok(values.keys().cloned().collect());
    };
    let mut missing = vec![];
    for (name, value) in values {
        let places: Vec<Vec<&str>> = match name.split_once(':') {
            Some((mixin, field)) => vec![vec![mixin, field]],
            None => vec![
                vec!["core/contact@1.0", name],
                vec!["core/person@1.0", name],
                vec![name],
            ],
        };
        let mut set = false;
        for path in places {
            let slot = path.iter().try_fold(&mut profile, |v, k| v.get_mut(*k));
            if let Some(slot) = slot {
                *slot = value.clone();
                set = true;
            }
        }
        if !set {
            missing.push(name.clone());
        }
    }
    sqlx::query("UPDATE customers SET profile=$3 WHERE tenant_id=$1 AND customer_id=$2")
        .bind(tenant)
        .bind(customer)
        .bind(profile)
        .execute(&mut **tx)
        .await?;
    Ok(missing)
}

/// Used when PyCustomerHub is not configured.
pub struct Standalone(pub PgPool);

#[async_trait]
impl ProfileSource for Standalone {
    async fn profile(&self, tenant: Uuid, customer: &str) -> anyhow::Result<Value> {
        Ok(
            sqlx::query_scalar("SELECT profile FROM customers WHERE tenant_id=$1 AND customer_id=$2")
                .bind(tenant)
                .bind(customer)
                .fetch_optional(&self.0)
                .await?
                .unwrap_or(Value::Null),
        )
    }
}

#[async_trait]
impl ConsentSource for Standalone {
    /// The local records are checked before this and again at the last
    /// moment (`consent::check`), so there is nothing to add.
    async fn decide(&self, _: Uuid, _: &str, _: &str, _: &str) -> anyhow::Result<Option<Decision>> {
        Ok(None)
    }
}
