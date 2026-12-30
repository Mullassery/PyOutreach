//! What each customer wants to get: whole channels, and topics within them.
//!
//! A topic is something marketing is about, such as "offers" or "product
//! news". A journey step names the topic it sends about; the send-time
//! consent gate then holds it back from anyone who said no, or, for an
//! opt-in topic, who never said yes. Customers change their choices on a
//! page linked from every email, or any system can set them over the API.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::intake::lock_customer;
use crate::{audit, Error, Result};

pub const CHANNELS: [&str; 4] = ["email", "sms", "push", "whatsapp"];

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Topic {
    pub key: String,
    pub name: String,
    pub description: String,
    pub opt_in: bool,
    pub created_at: DateTime<Utc>,
    pub retired_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTopic {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub opt_in: bool,
}

/// Why this customer does not get messages about the topic, if they don't.
pub async fn declined(
    db: &mut PgConnection,
    tenant: Uuid,
    customer: &str,
    topic: &str,
) -> Result<Option<&'static str>> {
    let found: Option<(bool, bool, Option<bool>)> = sqlx::query_as(
        "SELECT t.retired_at IS NOT NULL, t.opt_in, c.wanted FROM topics t
         LEFT JOIN topic_choices c ON c.tenant_id=t.tenant_id AND c.topic=t.key AND c.customer_id=$3
         WHERE t.tenant_id=$1 AND t.key=$2",
    )
    .bind(tenant)
    .bind(topic)
    .bind(customer)
    .fetch_optional(db)
    .await?;
    Ok(match found {
        None => Some("unknown_topic"),
        Some((true, _, _)) => Some("topic_retired"),
        Some((_, _, Some(false))) => Some("declined"),
        Some((_, true, None)) => Some("not_chosen"),
        Some(_) => None,
    })
}

pub async fn topics(pool: &PgPool, tenant: Uuid, retired: bool) -> Result<Vec<Topic>> {
    Ok(sqlx::query_as(
        "SELECT key, name, description, opt_in, created_at, retired_at FROM topics WHERE tenant_id=$1
           AND ($2 OR retired_at IS NULL) ORDER BY name, key",
    )
    .bind(tenant)
    .bind(retired)
    .fetch_all(pool)
    .await?)
}

pub async fn save_topic(
    pool: &PgPool,
    tenant: Uuid,
    key: &str,
    t: &NewTopic,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Topic> {
    let good = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c);
    if key.is_empty() || key.len() > 64 || !key.chars().all(good) {
        return Err(Error::Invalid(
            "a topic key is 1 to 64 lowercase letters, digits, '-' or '_'".into(),
        ));
    }
    if t.name.trim().is_empty() || t.name.len() > 100 || t.description.len() > 500 {
        return Err(Error::Invalid(
            "a topic needs a name of up to 100 characters, and at most 500 to describe it".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    let old: Option<bool> = sqlx::query_scalar("SELECT opt_in FROM topics WHERE tenant_id=$1 AND key=$2")
        .bind(tenant)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;
    // Making a topic opt-out would send it to people who never agreed.
    if old == Some(true) && !t.opt_in {
        return Err(Error::Conflict(
            "an opt-in topic stays opt-in: make a new topic instead".into(),
        ));
    }
    let saved: Topic = sqlx::query_as(
        "INSERT INTO topics VALUES ($1,$2,$3,$4,$5,$6,NULL) ON CONFLICT (tenant_id, key)
         DO UPDATE SET name=$3, description=$4, opt_in=$5, retired_at=NULL
         RETURNING key, name, description, opt_in, created_at, retired_at",
    )
    .bind(tenant)
    .bind(key)
    .bind(t.name.trim())
    .bind(t.description.trim())
    .bind(t.opt_in)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "topic.save",
        key,
        json!({"name": saved.name, "opt_in": saved.opt_in}),
    )
    .await?;
    tx.commit().await?;
    Ok(saved)
}

/// Stops offering it. Choices are kept, should it come back.
pub async fn retire_topic(pool: &PgPool, tenant: Uuid, key: &str, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query("UPDATE topics SET retired_at=$3 WHERE tenant_id=$1 AND key=$2 AND retired_at IS NULL")
        .bind(tenant)
        .bind(key)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(Error::NotFound("topic"));
    }
    audit(&mut tx, now, tenant, actor, "topic.retire", key, json!({})).await?;
    tx.commit().await?;
    Ok(())
}

/// A customer's choices. A channel or topic they never decided on is left out.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Choices {
    #[serde(default)]
    pub channels: BTreeMap<String, bool>,
    #[serde(default)]
    pub topics: BTreeMap<String, bool>,
}

pub async fn choices(pool: &PgPool, tenant: Uuid, customer: &str) -> Result<Choices> {
    let channels: Vec<(String, bool)> =
        sqlx::query_as("SELECT channel, allowed FROM channel_permissions WHERE tenant_id=$1 AND customer_id=$2")
            .bind(tenant)
            .bind(customer)
            .fetch_all(pool)
            .await?;
    let topics: Vec<(String, bool)> =
        sqlx::query_as("SELECT topic, wanted FROM topic_choices WHERE tenant_id=$1 AND customer_id=$2")
            .bind(tenant)
            .bind(customer)
            .fetch_all(pool)
            .await?;
    Ok(Choices {
        channels: channels.into_iter().collect(),
        topics: topics.into_iter().collect(),
    })
}

/// Records what the customer chose; what they did not mention stays as it was.
/// Returns what changed.
pub async fn choose(
    pool: &PgPool,
    tenant: Uuid,
    customer: &str,
    c: &Choices,
    source: &str,
    now: DateTime<Utc>,
) -> Result<Choices> {
    if let Some(bad) = c.channels.keys().find(|k| !CHANNELS.contains(&k.as_str())) {
        return Err(Error::Invalid(format!(
            "'{bad}' is not a channel: use email, sms, push or whatsapp"
        )));
    }
    let known: Vec<String> = sqlx::query_scalar("SELECT key FROM topics WHERE tenant_id=$1")
        .bind(tenant)
        .fetch_all(pool)
        .await?;
    if let Some(bad) = c.topics.keys().find(|k| !known.contains(k)) {
        return Err(Error::Invalid(format!("there is no topic called '{bad}'")));
    }
    let before = choices(pool, tenant, customer).await?;
    let (mut tx, customer) = lock_customer(pool, tenant, customer).await?;
    let mut changed = Choices::default();
    for (channel, allowed) in &c.channels {
        if before.channels.get(channel) == Some(allowed) {
            continue;
        }
        sqlx::query(
            "INSERT INTO channel_permissions VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (tenant_id, customer_id, channel)
             DO UPDATE SET allowed=$4, source=$5, decided_at=$6",
        )
        .bind(tenant)
        .bind(&customer)
        .bind(channel)
        .bind(allowed)
        .bind(source)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        changed.channels.insert(channel.clone(), *allowed);
    }
    for (topic, wanted) in &c.topics {
        if before.topics.get(topic) == Some(wanted) {
            continue;
        }
        sqlx::query(
            "INSERT INTO topic_choices VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (tenant_id, customer_id, topic)
             DO UPDATE SET wanted=$4, source=$5, decided_at=$6",
        )
        .bind(tenant)
        .bind(&customer)
        .bind(topic)
        .bind(wanted)
        .bind(source)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        changed.topics.insert(topic.clone(), *wanted);
    }
    tx.commit().await?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_name_only_what_was_decided() {
        let c: Choices = serde_json::from_value(json!({"topics": {"offers": false}})).unwrap();
        assert!(c.channels.is_empty() && !c.topics["offers"]);
        assert!(serde_json::from_value::<Choices>(json!({"topic": {}})).is_err());
    }
}
