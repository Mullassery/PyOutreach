//! A tenant's WhatsApp number at Meta. The access token, the app secret and
//! the webhook's verify token stay in the environment (see `secrets`); here
//! are only the names of the variables that hold them. A number connected on
//! a page (see `signup`) has its token here, encrypted, and uses the
//! operator's app.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::signup::Platform;
use super::{Failure, Provider, Standing};
use crate::{audit, secrets, Error, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Environment variables, assigned to the tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_secret_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_token_env: Option<String>,
    /// The Meta app's id, only needed to upload samples for templates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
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
    /// Keep the files people send, up to 16 MB each. Otherwise they stay at
    /// Meta, which deletes them after a while.
    #[serde(default)]
    pub keep_files: bool,
    /// Without it, nothing is ever sent to an AI provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<Assistant>,
}

impl Default for Config {
    fn default() -> Self {
        serde_json::from_value(json!({})).expect("every setting has a default")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assistant {
    /// Environment variable with the Claude API key, assigned to the tenant.
    /// Not needed when a registered agent answers instead of Claude.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key_env: String,
    #[serde(default = "model")]
    pub model: String,
    /// What it should know about the business, and how to write.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    /// It may also look at pictures and PDFs people send.
    #[serde(default)]
    pub reads_files: bool,
    /// What it may answer without a person. Nothing, if left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<super::auto::Auto>,
}

pub(crate) fn contact_phone() -> Vec<String> {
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
    /// Only from `signup`, never from a request.
    #[serde(skip)]
    pub sealed: Option<String>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Account {
    #[serde(skip)]
    pub tenant_id: Uuid,
    pub phone_number_id: String,
    /// What is sent from this one unless something says otherwise.
    pub main: bool,
    pub waba_id: String,
    #[sqlx(json)]
    pub config: Config,
    #[serde(skip)]
    pub token_sealed: Option<String>,
    pub status: String,
    pub issue: Option<String>,
    /// `token`, `payment`, `restricted`, `violation`, `banned`, `removed`,
    /// `deleted`, `offboarded` or `other`.
    pub issue_kind: Option<String>,
    /// Until then it may answer, but not write first.
    pub restricted_until: Option<DateTime<Utc>>,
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
    "tenant_id, phone_number_id, main, waba_id, config, token_sealed, status, issue, issue_kind, restricted_until, held_until, display_phone, verified_name,
    quality, daily_limit, checked_at, templates_synced_at, last_webhook_at, updated_by, updated_at";

fn named(tenant: Uuid, setting: &str, name: &str) -> Result<String, String> {
    let name = name
        .strip_prefix(secrets::PREFIX)
        .ok_or_else(|| format!("{setting} must start with {}", secrets::PREFIX))?;
    secrets::read(tenant, name)
}

impl Config {
    pub(crate) fn check(&self, tenant: Uuid) -> Result<(), String> {
        let names = [
            ("token_env", &self.token_env),
            ("app_secret_env", &self.app_secret_env),
            ("verify_token_env", &self.verify_token_env),
        ];
        // The operator's app and one's own cannot be mixed.
        if names.iter().any(|n| n.1.is_some()) {
            for (setting, name) in names {
                named(
                    tenant,
                    setting,
                    name.as_deref().ok_or_else(|| format!("{setting} is missing"))?,
                )?;
            }
        }
        if self
            .app_id
            .as_ref()
            .is_some_and(|a| a.is_empty() || a.len() > 32 || !a.chars().all(|c| c.is_ascii_digit()))
        {
            return Err("app_id is a number, copied from Meta's app dashboard".into());
        }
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
            let other = a.auto.as_ref().is_some_and(|x| x.agent.is_some());
            if !other || !a.key_env.is_empty() {
                named(tenant, "assistant.key_env", &a.key_env)?;
            }
            if a.model.trim().is_empty() || a.instructions.len() > 10_000 {
                return Err("the assistant needs a model, and instructions of at most 10000 characters".into());
            }
            a.auto.as_ref().map_or(Ok(()), |x| x.check())?;
        }
        Ok(())
    }
}

impl Account {
    /// One that is not saved.
    pub(crate) fn new(tenant: Uuid, number: &str, waba: &str, config: Config, sealed: Option<String>) -> Account {
        Account {
            tenant_id: tenant,
            phone_number_id: number.into(),
            main: false,
            waba_id: waba.into(),
            config,
            token_sealed: sealed,
            status: "unchecked".into(),
            issue: None,
            issue_kind: None,
            restricted_until: None,
            held_until: None,
            display_phone: None,
            verified_name: None,
            quality: None,
            daily_limit: None,
            checked_at: None,
            templates_synced_at: None,
            last_webhook_at: None,
            updated_by: String::new(),
            updated_at: DateTime::UNIX_EPOCH,
        }
    }

    fn platform(&self) -> Result<Platform, String> {
        Platform::read()?.ok_or_else(|| "the server's Meta app is not set up any more".into())
    }
    pub fn token(&self) -> Result<String, String> {
        match (&self.config.token_env, &self.token_sealed) {
            (Some(name), _) => named(self.tenant_id, "token_env", name),
            (None, Some(sealed)) => super::signup::token(self, sealed),
            (None, None) => Err("this number has no token: set it up again".into()),
        }
    }
    pub fn app_secret(&self) -> Result<String, String> {
        match &self.config.app_secret_env {
            Some(name) => named(self.tenant_id, "app_secret_env", name),
            None => Ok(self.platform()?.app_secret),
        }
    }
    pub fn verify_token(&self) -> Result<String, String> {
        match &self.config.verify_token_env {
            Some(name) => named(self.tenant_id, "verify_token_env", name),
            None => Ok(self.platform()?.verify_token),
        }
    }
    /// The Meta app it is connected with.
    pub fn app_id(&self) -> Option<String> {
        match (&self.config.app_id, &self.config.token_env) {
            (None, None) => self.platform().ok().map(|p| p.app_id),
            (own, _) => own.clone(),
        }
    }
    pub fn assistant_key(&self) -> Result<String, String> {
        let a = self.config.assistant.as_ref().ok_or("the assistant is not set up")?;
        named(self.tenant_id, "assistant.key_env", &a.key_env)
    }

    /// Whether these words mean no more marketing.
    pub fn stops(&self, said: &str) -> bool {
        let said = said.trim().trim_end_matches(['.', '!']).to_lowercase();
        self.config.stop_words.iter().any(|w| w.trim().to_lowercase() == said)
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

/// The tenant's main number.
pub async fn get(pool: &PgPool, tenant: Uuid) -> Result<Option<Account>> {
    at(pool, tenant, None).await
}

/// That number, or the main one if none is named.
pub async fn at(pool: &PgPool, tenant: Uuid, number: Option<&str>) -> Result<Option<Account>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM whatsapp_accounts WHERE tenant_id=$1 AND CASE WHEN $2::text IS NULL THEN main ELSE phone_number_id=$2 END"
    ))
    .bind(tenant)
    .bind(number)
    .fetch_optional(pool)
    .await?)
}

/// The main one first.
pub async fn all(pool: &PgPool, tenant: Uuid) -> Result<Vec<Account>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM whatsapp_accounts WHERE tenant_id=$1 ORDER BY main DESC, phone_number_id"
    ))
    .bind(tenant)
    .fetch_all(pool)
    .await?)
}

/// For what cannot work without a number.
pub async fn need(pool: &PgPool, tenant: Uuid) -> Result<Account> {
    need_at(pool, tenant, None).await
}

pub async fn need_at(pool: &PgPool, tenant: Uuid, number: Option<&str>) -> Result<Account> {
    at(pool, tenant, number).await?.ok_or_else(|| {
        Error::Conflict(match number {
            Some(n) => format!("the number {n} is not set up here"),
            None => "WhatsApp is not set up here: PUT /v1/channels/whatsapp".into(),
        })
    })
}

pub async fn exists(pool: &PgPool, tenant: Uuid) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM whatsapp_accounts WHERE tenant_id=$1)")
            .bind(tenant)
            .fetch_one(pool)
            .await?,
    )
}

/// Which number `save` is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// The main one, whichever it was before.
    Main,
    /// One more, or a change to it.
    Another,
}

pub async fn save(
    pool: &PgPool,
    tenant: Uuid,
    s: &Save,
    place: Place,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Account> {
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
    let others: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT phone_number_id, waba_id, main FROM whatsapp_accounts WHERE tenant_id=$1 ORDER BY main DESC FOR UPDATE",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    let main = others.iter().find(|o| o.2);
    let known = others.iter().any(|o| o.0 == s.phone_number_id);
    let replaced = main
        .filter(|m| place == Place::Main && m.0 != s.phone_number_id)
        .map(|m| m.0.clone());
    if replaced.is_some() && known {
        return Err(Error::Conflict(
            "this number is one of yours already: make it the main one instead".into(),
        ));
    }
    if s.config.token_env.is_none() && s.sealed.is_none() {
        let has: Option<bool> = sqlx::query_scalar(
            "SELECT token_sealed IS NOT NULL FROM whatsapp_accounts WHERE tenant_id=$1 AND phone_number_id=$2",
        )
        .bind(tenant)
        .bind(&s.phone_number_id)
        .fetch_optional(&mut *tx)
        .await?;
        if has != Some(true) {
            return Err(Error::Invalid(
                "name the token with token_env, app_secret_env and verify_token_env, or connect the number with a link"
                    .into(),
            ));
        }
    }
    if place == Place::Another && main.is_none() {
        return Err(Error::Conflict("set up the main number first".into()));
    }
    // Templates belong to the business account, so every number needs the same.
    let staying = |o: &&(String, String, bool)| o.0 != s.phone_number_id && Some(&o.0) != replaced.as_ref();
    if others.iter().filter(staying).any(|o| o.1 != s.waba_id) {
        return Err(Error::Invalid(
            "all numbers of a tenant must be in the same WhatsApp Business Account, which has their templates; use another tenant for this one"
                .into(),
        ));
    }
    // Its place is taken over by the new one.
    sqlx::query("DELETE FROM whatsapp_accounts WHERE tenant_id=$1 AND phone_number_id=$2")
        .bind(tenant)
        .bind(&replaced)
        .execute(&mut *tx)
        .await?;
    let saved = sqlx::query_as(&format!(
        "INSERT INTO whatsapp_accounts AS a (tenant_id, phone_number_id, waba_id, config, updated_by, updated_at, main, token_sealed)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT (tenant_id, phone_number_id) DO UPDATE SET waba_id=$3, config=$4,
            token_sealed=CASE WHEN $4->>'token_env' IS NULL THEN COALESCE($8, a.token_sealed) END,
            status='unchecked', issue=NULL, issue_kind=NULL, held_until=NULL, updated_by=$5, updated_at=$6
         RETURNING {COLS}"
    ))
    .bind(tenant)
    .bind(&s.phone_number_id)
    .bind(&s.waba_id)
    .bind(json!(s.config))
    .bind(actor)
    .bind(now)
    .bind(place == Place::Main)
    .bind(&s.sealed)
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

/// Makes this number the one things are sent from.
pub async fn make_main(pool: &PgPool, tenant: Uuid, number: &str, actor: &str, now: DateTime<Utc>) -> Result<Account> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM whatsapp_accounts WHERE tenant_id=$1 FOR UPDATE")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE whatsapp_accounts SET main=false WHERE tenant_id=$1 AND main")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    let changed = sqlx::query("UPDATE whatsapp_accounts SET main=true WHERE tenant_id=$1 AND phone_number_id=$2")
        .bind(tenant)
        .bind(number)
        .execute(&mut *tx)
        .await?;
    if changed.rows_affected() == 0 {
        return Err(Error::NotFound("number"));
    }
    audit(&mut tx, now, tenant, actor, "whatsapp.main", number, json!({})).await?;
    tx.commit().await?;
    need(pool, tenant).await
}

/// One number that is not the main one.
pub async fn remove_one(pool: &PgPool, tenant: Uuid, number: &str, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let main: Option<bool> =
        sqlx::query_scalar("SELECT main FROM whatsapp_accounts WHERE tenant_id=$1 AND phone_number_id=$2 FOR UPDATE")
            .bind(tenant)
            .bind(number)
            .fetch_optional(&mut *tx)
            .await?;
    match main {
        None => return Err(Error::NotFound("number")),
        Some(true) => {
            return Err(Error::Conflict(
                "this is the main number: make another one the main one first".into(),
            ))
        }
        Some(false) => {}
    }
    sqlx::query("DELETE FROM whatsapp_accounts WHERE tenant_id=$1 AND phone_number_id=$2")
        .bind(tenant)
        .bind(number)
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, now, tenant, actor, "whatsapp.remove", number, json!({})).await?;
    tx.commit().await?;
    Ok(())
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

/// Trouble only Meta can end. That the number still answers questions about
/// itself says nothing about these.
const METAS: [&str; 5] = ["violation", "banned", "removed", "deleted", "offboarded"];

/// Asks Meta about the number and notes the answer.
pub async fn check(
    pool: &PgPool,
    provider: &dyn Provider,
    tenant: Uuid,
    number: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Account> {
    let account = need_at(pool, tenant, number).await?;
    match provider.check(&account).await {
        Ok(standing) => connected(pool, &account, &standing, now).await?,
        Err(f) => {
            sqlx::query(
                "UPDATE whatsapp_accounts SET status='error', checked_at=$3, issue=CASE WHEN issue_kind=ANY($6) THEN issue ELSE $4 END,
                    issue_kind=CASE WHEN issue_kind=ANY($6) THEN issue_kind ELSE $5 END WHERE tenant_id=$1 AND phone_number_id=$2",
            )
            .bind(tenant)
            .bind(&account.phone_number_id)
            .bind(now)
            .bind(f.to_string())
            .bind(kind_of(&f))
            .bind(METAS)
            .execute(pool)
            .await?;
        }
    }
    need_at(pool, tenant, Some(&account.phone_number_id)).await
}

async fn connected(pool: &PgPool, a: &Account, s: &Standing, now: DateTime<Utc>) -> Result<()> {
    sqlx::query(
        "UPDATE whatsapp_accounts SET display_phone=$3, verified_name=$4, quality=$5, daily_limit=$6, checked_at=$7,
            status=CASE WHEN issue_kind=ANY($8) THEN status ELSE 'connected' END,
            issue=CASE WHEN issue_kind=ANY($8) OR restricted_until > $7 THEN issue END,
            issue_kind=CASE WHEN issue_kind=ANY($8) OR restricted_until > $7 THEN issue_kind END,
            restricted_until=CASE WHEN restricted_until > $7 THEN restricted_until END,
            held_until=CASE WHEN status='error' AND NOT COALESCE(issue_kind=ANY($8), false) THEN NULL ELSE held_until END
         WHERE tenant_id=$1 AND phone_number_id=$2",
    )
    .bind(a.tenant_id)
    .bind(&a.phone_number_id)
    .bind(&s.display_phone)
    .bind(&s.verified_name)
    .bind(&s.quality)
    .bind(s.daily_limit)
    .bind(now)
    .bind(METAS)
    .execute(pool)
    .await?;
    Ok(())
}

/// Codes from the page `meta::classify` names.
fn kind_of(f: &Failure) -> &'static str {
    match f.code {
        None if f.issue => "token",
        Some(0 | 3 | 10 | 190 | 200..=299) => "token",
        Some(131042) => "payment",
        Some(368 | 131031) => "violation",
        _ => "other",
    }
}

/// What a failed call means for everything else this number sends.
pub async fn note(pool: &PgPool, a: &Account, f: &Failure, now: DateTime<Utc>) -> Result<()> {
    if f.hold.is_none() && !f.issue {
        return Ok(());
    }
    // A refusal for a violation may be over in a day, and Meta says so in a
    // report when it is more than that. So it is not one of `METAS` here.
    let kind = match kind_of(f) {
        "violation" => "other",
        k => k,
    };
    sqlx::query(
        "UPDATE whatsapp_accounts SET held_until=GREATEST(held_until, $3),
            status=CASE WHEN $4 THEN 'error' ELSE status END,
            issue=CASE WHEN $4 AND NOT COALESCE(issue_kind=ANY($7), false) THEN $5 ELSE issue END,
            issue_kind=CASE WHEN $4 AND NOT COALESCE(issue_kind=ANY($7), false) THEN $6 ELSE issue_kind END
         WHERE tenant_id=$1 AND phone_number_id=$2",
    )
    .bind(a.tenant_id)
    .bind(&a.phone_number_id)
    .bind(now + f.hold.unwrap_or(Duration::zero()))
    .bind(f.issue)
    .bind(f.to_string())
    .bind(kind)
    .bind(METAS)
    .execute(pool)
    .await?;
    Ok(())
}

/// A send that worked shows that whatever was wrong is over.
pub async fn works(pool: &PgPool, a: &Account) -> Result<()> {
    if a.status == "error" {
        sqlx::query(
            "UPDATE whatsapp_accounts SET status='connected', issue=NULL, issue_kind=NULL WHERE tenant_id=$1 AND phone_number_id=$2",
        )
        .bind(a.tenant_id)
        .bind(&a.phone_number_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// What Meta reported about the business account or one of its numbers.
#[derive(Debug, Clone, PartialEq)]
pub enum News {
    /// Nothing can be sent until Meta, or the operator, puts it right.
    Stopped(&'static str, String),
    /// It may answer, but not write first.
    Restricted(DateTime<Utc>, String),
    /// Whatever it was is over.
    Fine,
}

/// `account_update`, as Meta documents it. `None` for what changes nothing.
pub fn news(v: &Value, app_id: Option<&str>) -> Option<News> {
    let stopped = |kind, why: &str| Some(News::Stopped(kind, why.to_string()));
    let word = |v: &Value| v.as_str().unwrap_or("no reason given").replace('_', " ").to_lowercase();
    match v["event"].as_str().unwrap_or_default().to_uppercase().as_str() {
        "PARTNER_REMOVED" => stopped("removed", "the business took away the access of this app"),
        "PARTNER_APP_UNINSTALLED" => {
            let other = v["waba_info"]["partner_app_id"].as_str();
            match (other, app_id) {
                (Some(other), Some(ours)) if other != ours => None,
                _ => stopped("removed", "the business removed this app"),
            }
        }
        "ACCOUNT_DELETED" => stopped("deleted", "the WhatsApp Business Account was deleted"),
        "PHONE_NUMBER_REMOVED" => stopped("deleted", "the number was removed from the WhatsApp Business Account"),
        "ACCOUNT_OFFBOARDED" => stopped("offboarded", "the number was signed off from Meta's API"),
        "ACCOUNT_VIOLATION" => Some(News::Stopped(
            "violation",
            format!(
                "Meta reported a violation of its rules: {}",
                word(&v["violation_info"]["violation_type"])
            ),
        )),
        "DISABLED_UPDATE" => match v["ban_info"]["waba_ban_state"].as_str() {
            Some("REINSTATE") => Some(News::Fine),
            // Only announced: Meta may still change its mind.
            Some("SCHEDULE_FOR_DISABLE") => None,
            _ => stopped("banned", "Meta disabled the WhatsApp Business Account"),
        },
        "ACCOUNT_RECONNECTED" => Some(News::Fine),
        "ACCOUNT_RESTRICTION" => {
            let all = v["restriction_info"].as_array().cloned().unwrap_or_default();
            let until = all.iter().filter_map(|r| r["expiration"].as_i64()).max();
            let until = until.and_then(|t| DateTime::from_timestamp(t, 0));
            match until {
                Some(t) => {
                    let what: Vec<String> = all.iter().map(|r| word(&r["restriction_type"])).collect();
                    Some(News::Restricted(
                        t,
                        format!("Meta limits this account: {}", what.join(", ")),
                    ))
                }
                None if all.is_empty() => Some(News::Fine),
                None => stopped("violation", "Meta limits this account without saying until when"),
            }
        }
        _ => None,
    }
}

/// Applies it to every number of the tenant, or to the one it names.
pub async fn heard(pool: &PgPool, tenant: Uuid, number: Option<&str>, n: &News, now: DateTime<Utc>) -> Result<()> {
    let (status, kind, issue, restricted, held) = match n {
        // Held until somebody lifts it.
        News::Stopped(kind, why) => (
            "error",
            Some(*kind),
            Some(why),
            None,
            Some(now + Duration::days(36_500)),
        ),
        News::Restricted(until, why) => ("connected", Some("restricted"), Some(why), Some(*until), None),
        News::Fine => ("connected", None, None, None, None),
    };
    sqlx::query(
        "UPDATE whatsapp_accounts SET status=$3, issue_kind=$4, issue=$5, restricted_until=$6, held_until=$7
         WHERE tenant_id=$1 AND ($2::text IS NULL OR regexp_replace(display_phone, '\\D', '', 'g')=$2)
            -- A restriction says less than what stopped the account.
            AND NOT ($4 IS NOT DISTINCT FROM 'restricted' AND COALESCE(issue_kind=ANY($8), false))",
    )
    .bind(tenant)
    .bind(number)
    .bind(status)
    .bind(kind)
    .bind(issue)
    .bind(restricted)
    .bind(held)
    .bind(METAS)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metas_news_is_understood() {
        let n = |v: Value| news(&v, Some("42"));
        let stopped = |v: Value| matches!(n(v), Some(News::Stopped(..)));
        assert!(stopped(
            json!({"event": "ACCOUNT_VIOLATION", "violation_info": {"violation_type": "SPAM"}})
        ));
        assert!(stopped(
            json!({"event": "DISABLED_UPDATE", "ban_info": {"waba_ban_state": "DISABLE"}})
        ));
        assert!(stopped(
            json!({"event": "PARTNER_APP_UNINSTALLED", "waba_info": {"partner_app_id": "42"}})
        ));
        assert_eq!(
            n(json!({"event": "PARTNER_APP_UNINSTALLED", "waba_info": {"partner_app_id": "7"}})),
            None
        );
        assert_eq!(
            n(json!({"event": "DISABLED_UPDATE", "ban_info": {"waba_ban_state": "SCHEDULE_FOR_DISABLE"}})),
            None
        );
        assert_eq!(
            n(json!({"event": "DISABLED_UPDATE", "ban_info": {"waba_ban_state": "REINSTATE"}})),
            Some(News::Fine)
        );
        assert_eq!(
            n(json!({"event": "ACCOUNT_RESTRICTION", "restriction_info": []})),
            Some(News::Fine)
        );
        assert!(matches!(
            n(json!({"event": "ACCOUNT_RESTRICTION", "restriction_info": [
                {"restriction_type": "RESTRICTED_BIZ_INITIATED_MESSAGING", "expiration": 1_900_000_000}]})),
            Some(News::Restricted(t, _)) if t.timestamp() == 1_900_000_000
        ));
        assert_eq!(n(json!({"event": "SOMETHING_NEW"})), None);
    }
}
