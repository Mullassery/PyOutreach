//! Accounts on other channels, what comes in there, and what goes out. The
//! conversations are the same as WhatsApp's: same inbox, queue and rules.

use axum::http::HeaderMap;
use chrono::{DateTime, Duration, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::adapters::{self, Adapter, Cx, Heard, Hook, News};
use super::people;
use crate::channels::accounts::Assistant;
use crate::channels::conversations::Conversation;
use crate::channels::{accounts, Failure, Outgoing, WhatsApp};
use crate::intake::lock_known;
use crate::outbox::SendError;
use crate::{audit, limits, secrets, Error, Result};

fn per_minute() -> i32 {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Environment variables assigned to the tenant, by name. `token_env`:
    /// Slack's bot token, Instagram's access token, TikTok's refresh token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    /// What reports are signed with; for Teams the app's client secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    /// Instagram only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_token_env: Option<String>,
    /// TikTok only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    /// Teams only: the id of the company's own Microsoft tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microsoft_tenant: Option<String>,
    /// Web chat only: visitors nobody knows may write.
    #[serde(default)]
    pub anonymous: bool,
    #[serde(default = "per_minute")]
    pub messages_per_minute: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_days: Option<u32>,
    /// Whoever answers there without a person: Claude, or a registered agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<Assistant>,
}

#[derive(Debug, Deserialize)]
pub struct Save {
    pub channel: String,
    pub name: String,
    /// The account's id there: Slack's workspace, the Teams app, the Instagram
    /// or TikTok account. A name of one's own for web chat.
    pub address: String,
    #[serde(flatten)]
    pub config: Config,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Account {
    pub id: Uuid,
    #[serde(skip)]
    pub tenant_id: Uuid,
    pub channel: String,
    pub name: String,
    pub address: String,
    #[sqlx(json)]
    pub config: Config,
    pub status: String,
    pub issue: Option<String>,
    pub held_until: Option<DateTime<Utc>>,
    pub last_webhook_at: Option<DateTime<Utc>>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}
const COLS: &str =
    "id, tenant_id, channel, name, address, config, status, issue, held_until, last_webhook_at, updated_by, updated_at";

impl Account {
    /// Slack and Teams are where people work; the rest is where customers are.
    pub fn for_employees(&self) -> bool {
        matches!(self.channel.as_str(), "slack" | "teams")
    }
    fn named(&self, setting: &str, name: &Option<String>) -> Result<String, String> {
        let name = name.as_deref().ok_or_else(|| format!("{setting} is missing"))?;
        let name = name
            .strip_prefix(secrets::PREFIX)
            .ok_or_else(|| format!("{setting} must start with {}", secrets::PREFIX))?;
        secrets::read(self.tenant_id, name)
    }
    pub fn token(&self) -> Result<String, String> {
        self.named("token_env", &self.config.token_env)
    }
    pub fn secret(&self) -> Result<String, String> {
        self.named("secret_env", &self.config.secret_env)
    }
    pub fn verify_token(&self) -> Result<String, String> {
        self.named("verify_token_env", &self.config.verify_token_env)
    }
    fn adapter(&self) -> &'static dyn Adapter {
        adapters::of(&self.channel).expect("the database knows only these channels")
    }
    /// For the assistant, which was made for a WhatsApp number.
    pub(crate) fn like_whatsapp(&self) -> accounts::Account {
        let config = accounts::Config {
            assistant: self.config.assistant.clone(),
            ..Default::default()
        };
        accounts::Account::new(self.tenant_id, &self.id.to_string(), "", config, None)
    }

    fn check(&self) -> Result<(), String> {
        let c = &self.config;
        let there = json!(c);
        let adapter = adapters::of(&self.channel)
            .ok_or("channel is web_chat, instagram, tiktok, slack or teams; WhatsApp has its own settings")?;
        let needed = adapter.needs();
        for n in needed {
            let given = there[n].as_str().filter(|v| !v.is_empty());
            let given = given.ok_or_else(|| format!("{} needs {n}", self.channel))?;
            if n.ends_with("_env") {
                self.named(n, &Some(given.to_string()))?;
            }
        }
        for n in [
            "token_env",
            "secret_env",
            "verify_token_env",
            "app_id",
            "microsoft_tenant",
        ] {
            if !there[n].is_null() && !needed.contains(&n) {
                return Err(format!("{} has no {n}", self.channel));
            }
        }
        if c.anonymous && self.channel != "web_chat" {
            return Err("anonymous is for web chat".into());
        }
        if c.microsoft_tenant.as_ref().is_some_and(|t| Uuid::parse_str(t).is_err()) {
            return Err("microsoft_tenant is the tenant's id, such as 72f988bf-86f1-41af-91ab-2d7cd011db47".into());
        }
        let short = |s: &str| (1..=200).contains(&s.trim().len()) && !s.contains(char::is_control);
        if !short(&self.name) || !short(&self.address) || self.address.contains(['/', '?', '#', ' ']) {
            return Err("name and address have 1 to 200 characters, and an address no spaces or slashes".into());
        }
        if !(1..=6000).contains(&c.messages_per_minute) || c.keep_days == Some(0) {
            return Err("messages_per_minute is 1 to 6000, and keep_days at least 1".into());
        }
        // The same rules as for WhatsApp's.
        let like = self.like_whatsapp();
        like.config.check(self.tenant_id)
    }
}

pub async fn list(pool: &PgPool, tenant: Uuid) -> Result<Vec<Account>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM channel_accounts WHERE tenant_id=$1 ORDER BY channel, name, id"
    ))
    .bind(tenant)
    .fetch_all(pool)
    .await?)
}

pub async fn get(pool: &PgPool, tenant: Uuid, id: Uuid) -> Result<Account> {
    sqlx::query_as(&format!(
        "SELECT {COLS} FROM channel_accounts WHERE tenant_id=$1 AND id=$2"
    ))
    .bind(tenant)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::NotFound("channel account"))
}

/// The account a conversation is with, or `None` if it was removed.
pub(crate) async fn of(pool: &PgPool, c: &Conversation, tenant: Uuid) -> Result<Option<Account>> {
    let Ok(id) = c.phone_number_id.parse() else {
        return Ok(None);
    };
    match get(pool, tenant, id).await {
        Ok(a) => Ok(Some(a)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// With an id, changes that one. Its channel and address stay: another
/// address is another account.
pub async fn save(
    pool: &PgPool,
    tenant: Uuid,
    id: Option<Uuid>,
    s: Save,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Account> {
    let a = Account {
        id: id.unwrap_or_else(Uuid::new_v4),
        tenant_id: tenant,
        channel: s.channel,
        name: s.name.trim().into(),
        address: s.address.trim().into(),
        config: s.config,
        status: "unchecked".into(),
        issue: None,
        held_until: None,
        last_webhook_at: None,
        updated_by: actor.into(),
        updated_at: now,
    };
    a.check().map_err(Error::Invalid)?;
    if let Some(agent) = a
        .config
        .assistant
        .as_ref()
        .and_then(|x| x.auto.as_ref()?.agent.as_deref())
    {
        super::agents::get(pool, tenant, agent).await?;
    }
    if let Some(id) = id {
        let old = get(pool, tenant, id).await?;
        if (&old.channel, &old.address) != (&a.channel, &a.address) {
            return Err(Error::Conflict(
                "an account keeps its channel and address; add the other one as new".into(),
            ));
        }
    }
    let mut tx = pool.begin().await?;
    let saved = sqlx::query_as(&format!(
        "INSERT INTO channel_accounts (id, tenant_id, channel, name, address, config, updated_by, updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
         ON CONFLICT (id) DO UPDATE SET name=$4, config=$6, updated_by=$7, updated_at=$8, status='unchecked', issue=NULL, held_until=NULL,
            token_sealed=CASE WHEN channel_accounts.config->>'token_env' IS NOT DISTINCT FROM $6->>'token_env' THEN channel_accounts.token_sealed END
         RETURNING {COLS}"
    ))
    .bind(a.id)
    .bind(tenant)
    .bind(&a.channel)
    .bind(&a.name)
    .bind(&a.address)
    .bind(json!(a.config))
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match e.as_database_error().is_some_and(|d| d.is_unique_violation()) {
        true => Error::Conflict("this account is already connected".into()),
        false => e.into(),
    })?;
    let detail = json!({"channel": a.channel, "name": a.name});
    audit(&mut tx, now, tenant, actor, "channel.save", &a.id.to_string(), detail).await?;
    tx.commit().await?;
    Ok(saved)
}

/// Its conversations stay, until they are too old or somebody is erased.
pub async fn remove(pool: &PgPool, tenant: Uuid, id: Uuid, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let gone = sqlx::query("DELETE FROM channel_accounts WHERE tenant_id=$1 AND id=$2")
        .bind(tenant)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if gone.rows_affected() == 0 {
        return Err(Error::NotFound("channel account"));
    }
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "channel.remove",
        &id.to_string(),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Whether the channel takes this at all.
pub(crate) fn fits(channel: &str, o: &Outgoing) -> Result<()> {
    let Some(a) = adapters::of(channel) else { return Ok(()) };
    match o {
        Outgoing::Text { body } if body.chars().count() <= a.longest() => Ok(()),
        Outgoing::Text { .. } => Err(Error::Invalid(format!(
            "a message there has at most {} characters",
            a.longest()
        ))),
        o if a.takes(o) => Ok(()),
        _ => Err(Error::Invalid(format!("{channel} does not take this kind of message"))),
    }
}
/// Longer texts are sent in parts.
pub(crate) fn longest(channel: &str) -> Option<usize> {
    adapters::of(channel).map(|a| a.longest())
}

fn far() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(9999, 1, 1, 0, 0, 0).single().expect("a date")
}

impl WhatsApp {
    fn cx(&self) -> Cx<'_> {
        Cx {
            connect: &self.connect,
            pool: self.pool(),
            now: self.now(),
        }
    }

    pub async fn check_channel(&self, tenant: Uuid, id: Uuid) -> Result<Account> {
        let a = get(self.pool(), tenant, id).await?;
        match a.adapter().check(&self.cx(), &a).await {
            Ok(name) => {
                sqlx::query("UPDATE channel_accounts SET status='connected', issue=NULL, held_until=NULL, name=CASE WHEN name='' THEN COALESCE($2, name) ELSE name END WHERE id=$1")
                    .bind(id)
                    .bind(name)
                    .execute(self.pool())
                    .await?;
            }
            Err(f) => {
                sqlx::query("UPDATE channel_accounts SET status='error', issue=$2 WHERE id=$1")
                    .bind(id)
                    .bind(f.to_string())
                    .execute(self.pool())
                    .await?;
            }
        }
        get(self.pool(), tenant, id).await
    }

    /// A report of a channel. Everything is written down before it is
    /// answered; if anything fails the channel sends it again, and what was
    /// already done is not done twice. `None`: not genuine.
    pub async fn channel_hook(&self, id: Uuid, headers: &HeaderMap, body: &[u8]) -> Result<Option<Value>> {
        let a: Option<Account> = sqlx::query_as(&format!("SELECT {COLS} FROM channel_accounts WHERE id=$1"))
            .bind(id)
            .fetch_optional(self.pool())
            .await?;
        // Strangers do not learn which accounts there are.
        let Some(a) = a else { return Ok(None) };
        let hook = a.adapter().hook(&self.cx(), &a, headers, body).await;
        let news = match hook {
            Ok(Hook::Refused) => return Ok(None),
            Ok(Hook::Answer(v)) => return Ok(Some(v)),
            Ok(Hook::News(n)) => n,
            Err(e) => {
                tracing::error!(account = %id, error = %e, "cannot read a channel's report");
                return Err(Error::Conflict("this report cannot be checked right now".into()));
            }
        };
        sqlx::query("UPDATE channel_accounts SET last_webhook_at=$2 WHERE id=$1")
            .bind(id)
            .bind(self.now())
            .execute(self.pool())
            .await?;
        for n in news {
            match n {
                News::Heard(h) => {
                    self.heard(&a, h, None).await?;
                }
                News::Said(h) => self.said(&a, h).await?,
                News::Read(m, at) => {
                    sqlx::query(
                        "UPDATE conversation_messages SET status='read', read_at=COALESCE(read_at, $3), delivered_at=COALESCE(delivered_at, $3)
                         WHERE tenant_id=$1 AND provider_id=$2 AND direction='out' AND status IN ('sent','delivered')",
                    )
                    .bind(a.tenant_id)
                    .bind(ours(&a, &m))
                    .bind(at)
                    .execute(self.pool())
                    .await?;
                }
                News::Gone(m) => {
                    sqlx::query("UPDATE conversation_messages SET body='', content='{}', deleted_at=COALESCE(deleted_at, $3) WHERE tenant_id=$1 AND provider_id=$2")
                        .bind(a.tenant_id)
                        .bind(ours(&a, &m))
                        .bind(self.now())
                        .execute(self.pool())
                        .await?;
                }
            }
        }
        Ok(Some(json!({})))
    }

    /// Keeps a message somebody wrote, and tells who has to know. `customer`
    /// is given only when the channel is certain who it is.
    pub(crate) async fn heard(&self, a: &Account, mut h: Heard, customer: Option<&str>) -> Result<(Uuid, Uuid)> {
        let now = self.now();
        let window = a.adapter().window().map_or_else(far, |w| h.at + w);
        let person = h.thread["person"].as_str().unwrap_or_default().to_string();
        let employee = match a.for_employees() {
            true => people::who(self.pool(), a.id, &person).await?.map(|e| e.employee_id),
            false => None,
        };
        let (mut tx, customer) = match customer {
            Some(c) => {
                let (tx, c) = lock_known(self.pool(), a.tenant_id, c).await?;
                (tx, Some(c))
            }
            None => (self.pool().begin().await?, None),
        };
        h.body = storable_text(&h.body, 20_000);
        let (id, customer): (Uuid, Option<String>) = sqlx::query_as(
            "INSERT INTO conversations (id, tenant_id, channel, phone_number_id, contact_user_id, contact_name, customer_id, party, employee_id,
                thread, created_at, last_message_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$11)
             ON CONFLICT (tenant_id, phone_number_id, contact_user_id) WHERE contact_user_id IS NOT NULL
             DO UPDATE SET contact_name=COALESCE($6, conversations.contact_name), customer_id=COALESCE(conversations.customer_id, $7),
                employee_id=$9, thread=$10 RETURNING id, customer_id",
        )
        .bind(Uuid::new_v4())
        .bind(a.tenant_id)
        .bind(&a.channel)
        .bind(a.id.to_string())
        .bind(&h.key)
        .bind(h.name.as_deref().map(|n| storable_text(n, 200)))
        .bind(&customer)
        .bind(if a.for_employees() { "employee" } else { "customer" })
        .bind(&employee)
        .bind(&h.thread)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        let provider_id = ours(a, &h.id);
        let mut content = json!({"data": h.data});
        if let Some(about) = &h.about {
            let known: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM conversation_messages WHERE tenant_id=$1 AND provider_id=$2 AND conversation_id=$3",
            )
            .bind(a.tenant_id)
            .bind(ours(a, about))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(k) = known {
                content["reply_to"] = json!(k);
            }
        }
        let new: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO conversation_messages (id, tenant_id, conversation_id, direction, kind, body, content, provider_id, status, created_at)
             VALUES ($1,$2,$3,'in',$4,$5,$6,$7,'received',$8) ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(Uuid::new_v4())
        .bind(a.tenant_id)
        .bind(id)
        .bind(&h.kind)
        .bind(&h.body)
        .bind(&content)
        .bind(&provider_id)
        .bind(h.at)
        .fetch_optional(&mut *tx)
        .await?;
        let message = match new {
            Some(m) => {
                sqlx::query(
                    "UPDATE conversations SET unread=unread+1, status='open', last_message_at=GREATEST(last_message_at, $2),
                        window_until=CASE WHEN $4 THEN window_until ELSE GREATEST(window_until, $3) END WHERE id=$1",
                )
                .bind(id)
                .bind(h.at)
                .bind(window)
                .bind(h.silent)
                .execute(&mut *tx)
                .await?;
                m
            }
            None => {
                sqlx::query_scalar("SELECT id FROM conversation_messages WHERE tenant_id=$1 AND provider_id=$2")
                    .bind(a.tenant_id)
                    .bind(&provider_id)
                    .fetch_one(&mut *tx)
                    .await?
            }
        };
        tx.commit().await?;
        // The same again is told again under the same key, in case we stopped
        // just here the first time.
        if new.is_some() && !h.silent && h.kind != "reaction" {
            self.wake(&a.like_whatsapp(), id, now).await?;
        }
        if let Some(customer) = customer {
            let data = json!({"conversation_id": id, "channel": a.channel, "kind": h.kind, "text": h.body});
            self.raise(
                a.tenant_id,
                &customer,
                "conversation.received",
                &provider_id,
                h.at,
                data,
            )
            .await?;
        }
        Ok((id, message))
    }

    /// Ours coming back, or written in the channel's own app.
    async fn said(&self, a: &Account, h: Heard) -> Result<()> {
        let provider_id = ours(a, &h.id);
        let mut tx = self.pool().begin().await?;
        // It can be told before our own request has its answer.
        let sending: Option<Uuid> = sqlx::query_scalar(
            "UPDATE conversation_messages SET provider_id=$3, status='sent', error=NULL, lease_until=NULL, sent_at=COALESCE(sent_at, $4) WHERE id=(
                SELECT m.id FROM conversation_messages m JOIN conversations c ON c.id=m.conversation_id
                WHERE c.tenant_id=$1 AND c.phone_number_id=$2 AND c.contact_user_id=$5 AND m.direction='out' AND m.provider_id IS NULL
                    AND m.status IN ('sending','unknown') AND m.body=$6 ORDER BY m.seq LIMIT 1)
                AND NOT EXISTS (SELECT 1 FROM conversation_messages WHERE tenant_id=$1 AND provider_id=$3) RETURNING id",
        )
        .bind(a.tenant_id)
        .bind(a.id.to_string())
        .bind(&provider_id)
        .bind(self.now())
        .bind(&h.key)
        .bind(&h.body)
        .fetch_optional(&mut *tx)
        .await?;
        if sending.is_none() {
            sqlx::query(
                "WITH c AS (UPDATE conversations SET last_message_at=GREATEST(last_message_at, $6) WHERE tenant_id=$2 AND phone_number_id=$3
                    AND contact_user_id=$4 RETURNING id)
                 INSERT INTO conversation_messages (id, tenant_id, conversation_id, direction, kind, body, content, provider_id, status, origin, created_at, sent_at)
                 SELECT $1,$2,id,'out',$7,$8,$9,$5,'sent','app',$6,$6 FROM c ON CONFLICT DO NOTHING",
            )
            .bind(Uuid::new_v4())
            .bind(a.tenant_id)
            .bind(a.id.to_string())
            .bind(&h.key)
            .bind(&provider_id)
            .bind(h.at)
            .bind(&h.kind)
            .bind(storable_text(&h.body, 20_000))
            .bind(json!({"data": h.data}))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Gives one message to the channel. The caller has checked that it may go
    /// and marked it. Returns the id to keep.
    pub(crate) async fn channel_send(
        &self,
        a: &Account,
        conversation: Uuid,
        o: &Outgoing,
        about: Option<&str>,
    ) -> Result<String, Failure> {
        let trouble = |e: sqlx::Error| Failure::from(SendError::NotAccepted(e.to_string()));
        let thread: Option<Value> = sqlx::query_scalar("SELECT thread FROM conversations WHERE id=$1")
            .bind(conversation)
            .fetch_one(self.pool())
            .await
            .map_err(trouble)?;
        let prefix = ours(a, "");
        let about = about.and_then(|m| m.strip_prefix(&prefix));
        let sent = a
            .adapter()
            .send(&self.cx(), a, &thread.unwrap_or_default(), o, about)
            .await;
        let noted = match &sent {
            Ok(id) => {
                // It came back as an echo first, and was taken for the app's.
                let echo = sqlx::query("DELETE FROM conversation_messages WHERE tenant_id=$1 AND provider_id=$2 AND origin='app'")
                    .bind(a.tenant_id)
                    .bind(ours(a, id))
                    .execute(self.pool())
                    .await;
                echo.and(
                    sqlx::query("UPDATE channel_accounts SET status='connected', issue=NULL, held_until=NULL WHERE id=$1 AND (status<>'connected' OR held_until IS NOT NULL)")
                        .bind(a.id)
                        .execute(self.pool())
                        .await,
                )
            }
            Err(f) if f.issue || f.hold.is_some() => {
                sqlx::query("UPDATE channel_accounts SET status=CASE WHEN $2 THEN 'error' ELSE status END, issue=$3, held_until=$4 WHERE id=$1")
                    .bind(a.id)
                    .bind(f.issue)
                    .bind(f.to_string())
                    .bind(f.hold.map(|h| self.now() + h))
                    .execute(self.pool())
                    .await
            }
            Err(_) => return sent,
        };
        if let Err(e) = noted {
            tracing::warn!(account = %a.id, error = %e, "could not note how a channel is doing");
        }
        sent.map(|id| ours(a, &id))
    }

    pub(crate) async fn channel_pace(&self, a: &Account) -> Result<Option<Duration>> {
        let key = format!("channel:{}", a.id);
        limits::take(self.pool(), &key, a.config.messages_per_minute, self.now()).await
    }

    /// Finds out who an employee is by the work address the channel has for
    /// them, unless they are linked already.
    pub(crate) async fn introduce(&self, a: &Account, c: &Conversation) -> Result<Option<String>> {
        if let Some(e) = &c.employee_id {
            // They may have left since.
            let person = c.thread.as_ref().and_then(|t| t["person"].as_str()).unwrap_or_default();
            return Ok(people::who(self.pool(), a.id, person).await?.map(|_| e.clone()));
        }
        let Some(thread) = &c.thread else { return Ok(None) };
        let person = thread["person"].as_str().unwrap_or_default();
        let found = match a.adapter().person(&self.cx(), a, thread).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(account = %a.id, error = %e, "cannot ask the channel who somebody is");
                return Ok(None);
            }
        };
        sqlx::query("UPDATE conversations SET contact_name=COALESCE($2, contact_name) WHERE id=$1")
            .bind(c.id)
            .bind(found.name)
            .execute(self.pool())
            .await?;
        let Some(email) = found.email else { return Ok(None) };
        let Some(employee) = people::with_email(self.pool(), a.tenant_id, &email).await? else {
            return Ok(None);
        };
        people::link(self.pool(), a, person, Some(&employee), "by work address", self.now()).await?;
        Ok(Some(employee))
    }
}

/// Channels' ids are only unique within the account.
fn ours(a: &Account, id: &str) -> String {
    format!("{}:{}:{id}", a.channel, a.id.simple())
}

/// Postgres keeps no NUL.
fn storable_text(s: &str, max: usize) -> String {
    s.chars().filter(|c| *c != '\0').take(max).collect()
}

/// See `conversations::purge`.
pub async fn purge(pool: &PgPool, now: DateTime<Utc>) -> Result<u64> {
    let old = "a.tenant_id=c.tenant_id AND a.id::text=c.phone_number_id";
    let mut n = sqlx::query(&format!(
        "DELETE FROM conversation_messages m USING channel_accounts a, conversations c WHERE {old} AND c.id=m.conversation_id
            AND m.created_at < $1 - make_interval(days => (a.config->>'keep_days')::int)"
    ))
    .bind(now)
    .execute(pool)
    .await?
    .rows_affected();
    n += sqlx::query(&format!(
        "DELETE FROM conversations c USING channel_accounts a WHERE {old}
            AND c.last_message_at < $1 - make_interval(days => (a.config->>'keep_days')::int)
            AND NOT EXISTS (SELECT 1 FROM conversation_messages m WHERE m.conversation_id=c.id)"
    ))
    .bind(now)
    .execute(pool)
    .await?
    .rows_affected();
    // Questions to agents that no conversation takes along when it goes.
    n += sqlx::query("DELETE FROM agent_tasks WHERE finished_at < $1 AND conversation_id IS NULL")
        .bind(now - Duration::days(90))
        .execute(pool)
        .await?
        .rows_affected();
    Ok(n)
}

/// What a page shows of a conversation.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Line {
    pub id: Uuid,
    /// `us` or `you`.
    pub from: String,
    pub text: String,
    /// Buttons or a link, as they were written.
    pub content: Value,
    pub at: DateTime<Utc>,
    #[serde(skip)]
    seq: i64,
}

/// Neither notes, nor names of staff, nor what has not gone yet.
pub async fn chat(pool: &PgPool, a: &Account, who: &str, after: i64) -> Result<(Vec<Line>, i64)> {
    // `seq` is given when a message is written and it can go later than the
    // next one, so the last few are looked at again; the page knows them by id.
    let lines: Vec<Line> = sqlx::query_as(
        "SELECT m.id, CASE m.direction WHEN 'out' THEN 'us' ELSE 'you' END AS from, m.body AS text,
            CASE WHEN m.direction='out' AND m.kind<>'text' THEN m.content ELSE '{}' END AS content, m.created_at AS at, m.seq
         FROM conversation_messages m JOIN conversations c ON c.id=m.conversation_id
         WHERE c.tenant_id=$1 AND c.phone_number_id=$2 AND c.contact_user_id=$3 AND m.deleted_at IS NULL
            AND (m.direction='in' OR (m.direction='out' AND m.status IN ('sent','delivered','read')))
            AND (m.seq > $4 OR m.sent_at > now() - interval '1 minute')
         ORDER BY m.seq DESC LIMIT 100",
    )
    .bind(a.tenant_id)
    .bind(a.id.to_string())
    .bind(who)
    .bind(after)
    .fetch_all(pool)
    .await?;
    let next = lines.first().map_or(after, |l| l.seq.max(after));
    Ok((lines.into_iter().rev().collect(), next))
}

/// For pages, which know no tenant.
pub async fn web_chat(pool: &PgPool, id: Uuid) -> Result<Option<Account>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM channel_accounts WHERE id=$1 AND channel='web_chat'"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

pub async fn verify_token(pool: &PgPool, id: Uuid) -> Result<Option<String>> {
    let a: Option<Account> = sqlx::query_as(&format!("SELECT {COLS} FROM channel_accounts WHERE id=$1"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(a.and_then(|a| a.verify_token().ok()))
}
