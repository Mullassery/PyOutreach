//! Answers people use again and again. Choosing one only fills in the
//! message; sending it is a reply like any other.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::{replies, Outgoing};
use crate::{audit, Error, Result};

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct QuickReply {
    pub name: String,
    pub content: Value,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Save {
    pub content: Outgoing,
}

pub async fn list(pool: &PgPool, tenant: Uuid) -> Result<Vec<QuickReply>> {
    Ok(sqlx::query_as(
        "SELECT name, content, updated_by, updated_at FROM quick_replies WHERE tenant_id=$1 ORDER BY lower(name)",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?)
}

pub async fn save(
    pool: &PgPool,
    tenant: Uuid,
    name: &str,
    s: &Save,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<QuickReply> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 60 {
        return Err(Error::Invalid("a quick reply's name has 1 to 60 characters".into()));
    }
    if matches!(s.content, Outgoing::Template { .. } | Outgoing::Reaction { .. }) {
        return Err(Error::Invalid(
            "a quick reply is a message of your own, not a template or a reaction".into(),
        ));
    }
    // An uploaded file is gone from Meta after a month.
    if json!(s.content).to_string().contains("\"media_id\"") {
        return Err(Error::Invalid(
            "a quick reply's file needs an https 'link': uploads are deleted after a while".into(),
        ));
    }
    replies::check(&s.content).map_err(Error::Invalid)?;
    let mut tx = pool.begin().await?;
    let saved = sqlx::query_as(
        "INSERT INTO quick_replies VALUES ($1,$2,$3,$4,$5) ON CONFLICT (tenant_id, name) DO UPDATE SET content=$3, updated_by=$4, updated_at=$5
         RETURNING name, content, updated_by, updated_at",
    )
    .bind(tenant)
    .bind(name)
    .bind(json!(s.content))
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    audit(&mut tx, now, tenant, actor, "quick_reply.save", name, json!({})).await?;
    tx.commit().await?;
    Ok(saved)
}

pub async fn delete(pool: &PgPool, tenant: Uuid, name: &str, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let gone = sqlx::query("DELETE FROM quick_replies WHERE tenant_id=$1 AND name=$2")
        .bind(tenant)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    if gone.rows_affected() == 0 {
        return Err(Error::NotFound("quick reply"));
    }
    audit(&mut tx, now, tenant, actor, "quick_reply.delete", name, json!({})).await?;
    tx.commit().await?;
    Ok(())
}
