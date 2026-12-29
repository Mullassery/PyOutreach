//! A tenant's WhatsApp number at Meta. The access token, the app secret and
//! the webhook's verify token stay in the environment (see `secrets`); here
//! are only the names of the variables that hold them.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Failure, Provider, Standing};
use crate::{audit, secrets, Error, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Environment variables, assigned to the tenant.
    pub token_env: String,
    pub app_secret_env: String,
    pub verify_token_env: String,
    /// Where the phone number is in the profile.
    #[serde(default = "contact_phone")]
    pub phone_path: Vec<String>,
    /// Completes numbers written without a country code, such as `49`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country_code: Option<String>,
    /// Meta allows 80 a second to begin with.
    #[serde(default = "per_minute")]
    pub messages_per_minute: i32,
    /// A message with only one of these words means no more marketing.
    #[serde(default = "stop_words")]
    pub stop_words: Vec<String>,
    /// Tell people their message was read, once somebody opens it.
    #[serde(default)]
    pub read_receipts: bool,
    /// Messages older than this are deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_days: Option<u32>,
    /// Without it, nothing is ever sent to an AI provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<Assistant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assistant {
    /// Environment variable with the Claude API key, assigned to the tenant.
    pub key_env: String,
    #[serde(default = "model")]
    pub model: String,
    /// What it should know about the business, and how to write.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instructions: String,
}

fn contact_phone() -> Vec<String> {
    vec!["core/contact@1.0".into(), "phone".into()]
}
fn per_minute() -> i32 {
    600
}
fn stop_words() -> Vec<String> {
    ["stop", "unsubscribe"].map(String::from).to_vec()
}
fn model() -> String {
    "claude-opus-5-6".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Save {
    pub phone_number_id: String,
    pub waba_id: String,
    #[serde(flatten)]
    pub config: Config,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Account {
    #[serde(skip)]
    pub tenant_id: Uuid,
    pub phone_number_id: String,
    pub waba_id: String,
    #[sqlx(json)]
    pub config: Config,
    pub status: String,
    pub issue: Option<String>,
    pub held_until: Option<DateTime<Utc>>,
    pub display_phone: Option<String>,
    pub verified_name: Option<String>,
    pub quality: Option<String>,
    pub daily_limit: Option<i32>,
    pub checked_at: Option<DateTime<Utc>>,
    pub templates_synced_at: Option<DateTime<Utc>>,
    pub last_webhook_at: Option<DateTime<Utc>>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

const COLS: &str =
    "tenant_id, phone_number_id, waba_id, config, status, issue, held_until, display_phone, verified_name,
    quality, daily_limit, checked_at, templates_synced_at, last_webhook_at, updated_by, updated_at";

fn named(tenant: Uuid, setting: &str, name: &str) -> Result<String, String> {
    let name = name
        .strip_prefix(secrets::PREFIX)
        .ok_or_else(|| format!("{setting} must start with {}", secrets::PREFIX))?;
    secrets::read(tenant, name)
}

impl Config {
    fn check(&self, tenant: Uuid) -> Result<(), String> {
        named(tenant, "token_env", &self.token_env)?;
        named(tenant, "app_secret_env", &self.app_secret_env)?;
        named(tenant, "verify_token_env", &self.verify_token_env)?;
        if self.phone_path.is_empty() {
            return Err("phone_path is empty".into());
        }
        if self.country_code.as_ref().is_some_and(|c| {
            !(1..=3).contains(&c.len()) || !c.chars().all(|c| c.is_ascii_digit()) || c.starts_with('0')
        }) {
            return Err("country_code is one to three digits, such as 49".into());
        }
        if !(1..=60_000).contains(&self.messages_per_minute) {
            return Err("messages_per_minute must be between 1 and 60000".into());
        }
        if self.stop_words.len() > 50 || self.stop_words.iter().any(|w| w.trim().is_empty() || w.len() > 50) {
            return Err("stop_words are at most 50 words of at most 50 characters".into());
        }
        if self.keep_days == Some(0) {
            return Err("keep_days must be at least 1".into());
        }
        if let Some(a) = &self.assistant {
            named(tenant, "assistant.key_env", &a.key_env)?;
            if a.model.trim().is_empty() || a.instructions.len() > 10_000 {
                return Err("the assistant needs a model, and instructions of at most 10000 characters".into());
            }
        }
        Ok(())
    }
}

impl Account {
    pub fn token(&self) -> Result<String, String> {
        named(self.tenant_id, "token_env", &self.config.token_env)
    }
    pub fn app_secret(&self) -> Result<String, String> {
        named(self.tenant_id, "app_secret_env", &self.config.app_secret_env)
    }
    pub fn verify_token(&self) -> Result<String, String> {
        named(self.tenant_id, "verify_token_env", &self.config.verify_token_env)
    }
    pub fn assistant_key(&self) -> Result<String, String> {
        let a = self.config.assistant.as_ref().ok_or("the assistant is not set up")?;
        named(self.tenant_id, "assistant.key_env", &a.key_env)
    }

    /// The customer's number in digits, where the settings say it is.
    pub fn phone_of(&self, profile: &Value) -> Option<String> {
        let path = &self.config.phone_path;
        path.iter()
            .try_fold(profile, |v, k| v.get(k))
            .or_else(|| profile.get("phone").filter(|_| *path == contact_phone()))
            .and_then(Value::as_str)
            .and_then(|p| super::phone(p, self.config.country_code.as_deref()))
    }
}

pub async fn get(pool: &PgPool, tenant: Uuid) -> Result<Option<Account>> {
    Ok(
        sqlx::query_as(&format!("SELECT {COLS} FROM whatsapp_accounts WHERE tenant_id=$1"))
            .bind(tenant)
            .fetch_optional(pool)
            .await?,
    )
}

/// For what cannot work without a number.
pub async fn need(pool: &PgPool, tenant: Uuid) -> Result<Account> {
    get(pool, tenant)
        .await?
        .ok_or_else(|| Error::Conflict("WhatsApp is not set up here: PUT /v1/channels/whatsapp".into()))
}

pub async fn exists(pool: &PgPool, tenant: Uuid) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM whatsapp_accounts WHERE tenant_id=$1)")
            .bind(tenant)
            .fetch_one(pool)
            .await?,
    )
}

pub async fn save(pool: &PgPool, tenant: Uuid, s: &Save, actor: &str, now: DateTime<Utc>) -> Result<Account> {
    // Both become part of an address at Meta.
    for (name, id) in [("phone_number_id", &s.phone_number_id), ("waba_id", &s.waba_id)] {
        if id.is_empty() || id.len() > 32 || !id.chars().all(|c| c.is_ascii_digit()) {
            return Err(Error::Invalid(format!(
                "{name} is a number, copied from Meta's app dashboard"
            )));
        }
    }
    s.config.check(tenant).map_err(Error::Invalid)?;
    let mut tx = pool.begin().await?;
    let saved = sqlx::query_as(&format!(
        "INSERT INTO whatsapp_accounts AS a (tenant_id, phone_number_id, waba_id, config, updated_by, updated_at)
         VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (tenant_id) DO UPDATE SET phone_number_id=$2, waba_id=$3, config=$4,
            status='unchecked', issue=NULL, held_until=NULL, updated_by=$5, updated_at=$6
         RETURNING {COLS}"
    ))
    .bind(tenant)
    .bind(&s.phone_number_id)
    .bind(&s.waba_id)
    .bind(json!(s.config))
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            Error::Conflict("this phone number is already set up for another tenant".into())
        }
        _ => e.into(),
    })?;
    let detail = json!({"phone_number_id": s.phone_number_id, "waba_id": s.waba_id, "config": s.config});
    audit(&mut tx, now, tenant, actor, "whatsapp.save", "whatsapp", detail).await?;
    tx.commit().await?;
    Ok(saved)
}

/// Conversations stay; nothing more is sent or received.
pub async fn remove(pool: &PgPool, tenant: Uuid, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    for table in ["whatsapp_accounts", "whatsapp_templates"] {
        sqlx::query(&format!("DELETE FROM {table} WHERE tenant_id=$1"))
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
    }
    audit(&mut tx, now, tenant, actor, "whatsapp.remove", "whatsapp", json!({})).await?;
    tx.commit().await?;
    Ok(())
}

/// Asks Meta about the number and notes the answer.
pub async fn check(pool: &PgPool, provider: &dyn Provider, tenant: Uuid, now: DateTime<Utc>) -> Result<Account> {
    let account = need(pool, tenant).await?;
    match provider.check(&account).await {
        Ok(standing) => connected(pool, tenant, &standing, now).await?,
        Err(f) => {
            sqlx::query("UPDATE whatsapp_accounts SET status='error', issue=$2, checked_at=$3 WHERE tenant_id=$1")
                .bind(tenant)
                .bind(f.to_string())
                .bind(now)
                .execute(pool)
                .await?;
        }
    }
    need(pool, tenant).await
}

async fn connected(pool: &PgPool, tenant: Uuid, s: &Standing, now: DateTime<Utc>) -> Result<()> {
    sqlx::query(
        "UPDATE whatsapp_accounts SET status='connected', issue=NULL,
            held_until=CASE WHEN status='error' THEN NULL ELSE held_until END, display_phone=$2, verified_name=$3,
            quality=$4, daily_limit=$5, checked_at=$6 WHERE tenant_id=$1",
    )
    .bind(tenant)
    .bind(&s.display_phone)
    .bind(&s.verified_name)
    .bind(&s.quality)
    .bind(s.daily_limit)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// What a failed call means for everything else this number sends.
pub async fn note(pool: &PgPool, tenant: Uuid, f: &Failure, now: DateTime<Utc>) -> Result<()> {
    if f.hold.is_none() && !f.issue {
        return Ok(());
    }
    sqlx::query(
        "UPDATE whatsapp_accounts SET held_until=GREATEST(held_until, $2),
            status=CASE WHEN $3 THEN 'error' ELSE status END, issue=CASE WHEN $3 THEN $4 ELSE issue END WHERE tenant_id=$1",
    )
    .bind(tenant)
    .bind(now + f.hold.unwrap_or(Duration::zero()))
    .bind(f.issue)
    .bind(f.to_string())
    .execute(pool)
    .await?;
    Ok(())
}

/// A send that worked shows that whatever was wrong is over.
pub async fn works(pool: &PgPool, account: &Account) -> Result<()> {
    if account.status == "error" {
        sqlx::query("UPDATE whatsapp_accounts SET status='connected', issue=NULL WHERE tenant_id=$1")
            .bind(account.tenant_id)
            .execute(pool)
            .await?;
    }
    Ok(())
}
