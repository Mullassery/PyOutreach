//! Messages written by people, and drafts of agents that a person approved.
//! They have no journey behind them, so they get a queue of their own with
//! the outbox's rules: marked before the network call, repeated only when the
//! provider certainly did not take them, and otherwise `unknown`.

use chrono::{DateTime, Duration, Utc};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::accounts;
use super::conversations::{self, Conversation, Entry, ENTRY, MAX_TEXT};
use super::{gate, wa_templates, Media, MediaKind, Outgoing, Parcel, WhatsApp};
use crate::consent::{self, Local};
use crate::outbox::SendError;
use crate::{audit, privacy, Error, Result, Tx};

const LEASE_SECONDS: i64 = 60;
/// Someone waiting for an answer is not served by one hours later.
const GIVE_UP_HOURS: i64 = 2;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewReply {
    pub content: Outgoing,
    /// One of the messages in the conversation.
    #[serde(default)]
    pub reply_to: Option<Uuid>,
}

fn length(what: &str, s: &str, max: usize) -> Result<(), String> {
    match s.trim().is_empty() || s.chars().count() > max {
        true => Err(format!("{what} has 1 to {max} characters")),
        false => Ok(()),
    }
}

/// Meta's limits, checked here so that the sender hears of it at once.
pub(crate) fn check(o: &Outgoing) -> Result<String, String> {
    let foot = |f: &Option<String>| f.as_ref().map_or(Ok(()), |f| length("the footer", f, 60));
    match o {
        Outgoing::Text { body } => {
            length("a message", body, MAX_TEXT)?;
            Ok(body.clone())
        }
        Outgoing::Template { .. } => Ok(String::new()),
        Outgoing::Media {
            media_id,
            link,
            caption,
            ..
        } => {
            match (media_id, link) {
                (Some(id), None) if !id.is_empty() && id.len() < 200 => {}
                (None, Some(l)) if l.starts_with("https://") && l.len() < 2000 => {}
                _ => return Err("a file needs either 'media_id' from an upload or an https 'link'".into()),
            }
            if let Some(c) = caption {
                length("the caption", c, 1024)?;
            }
            Ok(caption.clone().unwrap_or_default())
        }
        Outgoing::Buttons { body, buttons, footer } => {
            length("a message with buttons", body, 1024)?;
            foot(footer)?;
            if !(1..=3).contains(&buttons.len()) {
                return Err("there can be one to three buttons".into());
            }
            for b in buttons {
                length("a button", &b.title, 20)?;
                length("a button's id", &b.id, 256)?;
            }
            Ok(body.clone())
        }
        Outgoing::List {
            body,
            button,
            rows,
            footer,
        } => {
            length("a message with a list", body, 4096)?;
            foot(footer)?;
            length("the button that opens the list", button, 20)?;
            if !(1..=10).contains(&rows.len()) {
                return Err("a list has one to ten rows".into());
            }
            for r in rows {
                length("a row", &r.title, 24)?;
                length("a row's id", &r.id, 200)?;
                if let Some(d) = &r.description {
                    length("a row's description", d, 72)?;
                }
            }
            Ok(body.clone())
        }
        Outgoing::Reaction { emoji, .. } if emoji.chars().count() > 10 => Err("a reaction is one emoji".into()),
        Outgoing::Reaction { emoji, .. } => Ok(emoji.clone()),
    }
}

/// Whether this may go to this person now. Asked when it is written and
/// again when it is sent, since either can change in between.
async fn allowed(pool: &PgPool, tenant: Uuid, c: &Conversation, o: &Outgoing, now: DateTime<Utc>) -> Result<()> {
    let mut marketing = false;
    if let Outgoing::Template { filled } = o {
        let (t, ..) = wa_templates::check_filled(pool, tenant, filled).await?;
        marketing = t.category == "MARKETING";
    } else if !c.window_open(now) {
        return Err(Error::Conflict(
            "more than 24 hours have passed since they last wrote; only an approved template can be sent".into(),
        ));
    }
    if marketing && gate::stopped(pool, tenant, &c.who(), c.customer_id.as_deref()).await? {
        return Err(Error::Conflict("they asked for no more marketing".into()));
    }
    let Some(customer) = &c.customer_id else {
        // Nobody can say yes for somebody unknown.
        return match marketing {
            true => Err(Error::Conflict(
                "a marketing template needs consent; link the conversation to a customer first".into(),
            )),
            false => Ok(()),
        };
    };
    let mut db = pool.acquire().await?;
    let purpose = if marketing { "marketing" } else { "transactional" };
    match consent::check(&mut db, tenant, customer, "whatsapp", purpose, None, now).await? {
        Local::Allowed => Ok(()),
        Local::Blocked(why) => Err(Error::Conflict(format!("this customer may not be written to: {why}"))),
        Local::NoOpinion | Local::Hold(_) => Err(Error::Conflict(
            "no marketing permission for WhatsApp is recorded here for this customer".into(),
        )),
    }
}

impl WhatsApp {
    pub async fn reply(
        &self,
        tenant: Uuid,
        conversation: Uuid,
        r: &NewReply,
        request_key: Option<&str>,
        actor: &str,
    ) -> Result<Entry> {
        let mut tx = self.pool().begin().await?;
        let e = self
            .reply_in(&mut tx, tenant, conversation, r, request_key, actor)
            .await?;
        tx.commit().await?;
        Ok(e)
    }

    pub(crate) async fn reply_in(
        &self,
        tx: &mut Tx<'_>,
        tenant: Uuid,
        conversation: Uuid,
        r: &NewReply,
        request_key: Option<&str>,
        actor: &str,
    ) -> Result<Entry> {
        let (pool, now) = (self.pool(), self.now());
        if request_key.is_some_and(|k| k.is_empty() || k.len() > 200) {
            return Err(Error::Invalid("Idempotency-Key has 1 to 200 characters".into()));
        }
        // The same request again gets the same answer, whatever changed since.
        let again: Option<Entry> = sqlx::query_as(&format!(
            "SELECT {ENTRY} FROM conversation_messages WHERE tenant_id=$1 AND conversation_id=$2 AND request_key=$3"
        ))
        .bind(tenant)
        .bind(conversation)
        .bind(request_key)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(e) = again {
            return Ok(e);
        }
        let c = conversations::get(pool, tenant, conversation).await?;
        accounts::need(pool, tenant).await?;
        let mut content = r.content.clone();
        let mut body = check(&content).map_err(Error::Invalid)?;
        allowed(pool, tenant, &c, &content, now).await?;
        if let Outgoing::Template { filled } = &mut content {
            let (_, tidied, text) = wa_templates::check_filled(pool, tenant, filled).await?;
            (*filled, body) = (tidied, text);
        }
        let about = match &content {
            Outgoing::Reaction { message_id, .. } => Some(*message_id),
            _ => r.reply_to,
        };
        if let Some(about) = about {
            let known: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM conversation_messages WHERE id=$1 AND conversation_id=$2 AND provider_id IS NOT NULL)",
            )
            .bind(about)
            .bind(conversation)
            .fetch_one(&mut **tx)
            .await?;
            if !known {
                return Err(Error::Invalid(
                    "there is no such message in this conversation to answer".into(),
                ));
            }
        }
        let mut stored = json!(content);
        if let Some(about) = about {
            stored["reply_to"] = json!(about);
        }
        let entry: Option<Entry> = sqlx::query_as(&format!(
            "INSERT INTO conversation_messages (id, tenant_id, conversation_id, direction, kind, body, content, author, request_key,
                status, next_attempt_at, created_at) VALUES ($1,$2,$3,'out',$4,$5,$6,$7,$8,'queued',$9,$9)
             ON CONFLICT DO NOTHING RETURNING {ENTRY}"
        ))
        .bind(Uuid::new_v4())
        .bind(tenant)
        .bind(conversation)
        .bind(conversations::kind_of(&content))
        .bind(body)
        .bind(stored)
        .bind(actor)
        .bind(request_key)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(entry) = entry else {
            return Err(Error::Conflict("the same request is being handled; try again".into()));
        };
        // Someone has taken care of it.
        sqlx::query(
            "UPDATE conversations SET last_message_at=GREATEST(last_message_at, $2), unread=0, handover_reason=NULL,
                status=CASE WHEN status='closed' THEN 'open' ELSE status END WHERE id=$1",
        )
        .bind(conversation)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        let detail = json!({"message_id": entry.id, "kind": entry.kind});
        audit(
            tx,
            now,
            tenant,
            actor,
            "conversation.reply",
            &conversation.to_string(),
            detail,
        )
        .await?;
        Ok(entry)
    }

    pub async fn upload(&self, tenant: Uuid, mime: &str, filename: &str, bytes: axum::body::Bytes) -> Result<Value> {
        let account = accounts::need(self.pool(), tenant).await?;
        let kind = MediaKind::of(mime);
        if bytes.is_empty() || bytes.len() > kind.max_bytes() {
            return Err(Error::Invalid(format!(
                "a {} has at most {} KB",
                kind.as_str(),
                kind.max_bytes() / 1024
            )));
        }
        let media = Media {
            bytes,
            mime: mime.into(),
        };
        match self.provider.upload(&account, media, filename).await {
            Ok(id) => Ok(json!({"media_id": id, "media": kind})),
            Err(f) => {
                accounts::note(self.pool(), tenant, &f, self.now()).await?;
                Err(Error::Conflict(format!("Meta did not take the file: {f}")))
            }
        }
    }

    /// The file of a message, fetched from Meta when somebody opens it. No
    /// copy is kept here, and Meta deletes its own after a while.
    pub async fn file(&self, tenant: Uuid, conversation: Uuid, message: Uuid) -> Result<(Media, String)> {
        let account = accounts::need(self.pool(), tenant).await?;
        let content: Value = sqlx::query_scalar(
            "SELECT content FROM conversation_messages WHERE tenant_id=$1 AND conversation_id=$2 AND id=$3",
        )
        .bind(tenant)
        .bind(conversation)
        .bind(message)
        .fetch_optional(self.pool())
        .await?
        .ok_or(Error::NotFound("message"))?;
        let id = content["data"]["id"].as_str().or_else(|| content["media_id"].as_str());
        let id = id.ok_or(Error::NotFound("file"))?;
        let name = content["data"]["filename"]
            .as_str()
            .or_else(|| content["filename"].as_str());
        let media = self
            .provider
            .download(&account, id)
            .await
            .map_err(|f| Error::Conflict(format!("the file could not be fetched: {f}")))?;
        Ok((media, name.unwrap_or("file").to_string()))
    }

    pub async fn send_due(&self, limit: i64) -> Result<usize> {
        let now = self.now();
        // Whoever was sending these is gone; nobody knows whether they went.
        sqlx::query(
            "UPDATE conversation_messages SET status='unknown', error='interrupted while sending', lease_until=NULL
             WHERE status='sending' AND lease_until < $1",
        )
        .bind(now)
        .execute(self.pool())
        .await?;
        let due: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE conversation_messages SET lease_until=$2 WHERE id IN (
                SELECT id FROM conversation_messages m WHERE status='queued' AND next_attempt_at <= $1
                    AND (lease_until IS NULL OR lease_until < $1)
                    -- In the order they were written.
                    AND NOT EXISTS (SELECT 1 FROM conversation_messages e WHERE e.conversation_id=m.conversation_id
                        AND e.status IN ('queued','sending') AND e.seq < m.seq)
                ORDER BY next_attempt_at LIMIT $3 FOR UPDATE SKIP LOCKED) RETURNING id",
        )
        .bind(now)
        .bind(now + Duration::seconds(LEASE_SECONDS))
        .bind(limit)
        .fetch_all(self.pool())
        .await?;
        let n = due.len();
        futures::stream::iter(due)
            .for_each_concurrent(8, |id| async move {
                if let Err(e) = self.send_one(id).await {
                    tracing::error!(message = %id, error = %e, "could not send a reply");
                }
            })
            .await;
        Ok(n)
    }

    async fn send_one(&self, id: Uuid) -> Result<()> {
        let (pool, now) = (self.pool(), self.now());
        let row: Option<(Uuid, Uuid, Value, DateTime<Utc>, i32)> = sqlx::query_as(
            "SELECT tenant_id, conversation_id, content, created_at, attempts FROM conversation_messages WHERE id=$1 AND status='queued'",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        let Some((tenant, conversation, content, written, attempts)) = row else {
            return Ok(());
        };
        let Some(account) = accounts::get(pool, tenant).await? else {
            return self.failed(id, "WhatsApp is no longer set up").await;
        };
        if now - written > Duration::hours(GIVE_UP_HOURS) {
            let why = account.issue.unwrap_or_else(|| "Meta did not take it".into());
            return self.failed(id, &format!("too old to send: {why}")).await;
        }
        if let Some(until) = account.held_until.filter(|t| *t > now) {
            return self.again(id, "queued", account.issue.as_deref(), until - now).await;
        }
        let c = conversations::get(pool, tenant, conversation).await?;
        let about = content["reply_to"].as_str().and_then(|s| Uuid::parse_str(s).ok());
        let Ok(content) = serde_json::from_value::<Outgoing>(content) else {
            return self.failed(id, "the stored message is unreadable").await;
        };
        match allowed(pool, tenant, &c, &content, now).await {
            Err(Error::Db(e)) => return Err(e.into()),
            Err(e) => return self.failed(id, &e.to_string()).await,
            Ok(()) => {}
        }
        let about: Option<String> = match about {
            Some(a) => {
                sqlx::query_scalar("SELECT provider_id FROM conversation_messages WHERE id=$1 AND conversation_id=$2")
                    .bind(a)
                    .bind(conversation)
                    .fetch_optional(pool)
                    .await?
                    .flatten()
            }
            None => None,
        };
        if let Some(wait) = gate::pace(pool, &account, now).await? {
            return self.again(id, "queued", None, wait).await;
        }
        // A restriction set while this was prepared still stops it: both take
        // the customer's lock.
        if !self.reserve(id, tenant, c.customer_id.as_deref()).await? {
            return Ok(());
        }
        let who = c.who();
        let parcel = Parcel {
            to: &who,
            content: &content,
            about: about.as_deref(),
            reference: id,
        };
        let failure = match self.provider.send(&account, parcel).await {
            Ok(a) => {
                self.sent(id, &a.provider_id).await?;
                return accounts::works(pool, &account).await;
            }
            Err(f) => f,
        };
        self.learn(&account, &who, &failure).await?;
        let text = failure.to_string();
        match failure.kind {
            SendError::Rejected(_) => self.failed(id, &text).await,
            SendError::NoAnswer(_) => {
                sqlx::query("UPDATE conversation_messages SET status='unknown', error=$2, lease_until=NULL WHERE id=$1 AND status='sending'")
                    .bind(id)
                    .bind(&text)
                    .execute(pool)
                    .await?;
                Ok(())
            }
            SendError::NotAccepted(_) => {
                let wait = Duration::seconds((10 * (1 << attempts.clamp(0, 6))).min(600));
                self.again(id, "sending", Some(&text), wait).await
            }
        }
    }

    async fn reserve(&self, id: Uuid, tenant: Uuid, customer: Option<&str>) -> Result<bool> {
        let mut tx = match customer {
            Some(c) => {
                let (mut tx, c) = crate::intake::lock_customer(self.pool(), tenant, c).await?;
                let restricted = privacy::restrictions(&mut tx, tenant, &c).await?;
                if restricted.iter().any(|s| privacy::stops_everything(s)) {
                    return Ok(false); // Looked at again when the lease runs out.
                }
                tx
            }
            None => self.pool().begin().await?,
        };
        let ours = sqlx::query(
            "UPDATE conversation_messages SET status='sending', attempts=attempts+1, lease_until=$2 WHERE id=$1 AND status='queued'",
        )
        .bind(id)
        .bind(self.now() + Duration::seconds(LEASE_SECONDS))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ours.rows_affected() == 1)
    }

    async fn sent(&self, id: Uuid, provider_id: &str) -> Result<()> {
        // Its delivery may have been reported already.
        sqlx::query(
            "UPDATE conversation_messages SET status=CASE WHEN status IN ('sending','unknown') THEN 'sent' ELSE status END,
                provider_id=$2, sent_at=COALESCE(sent_at, $3), error=NULL, lease_until=NULL WHERE id=$1",
        )
        .bind(id)
        .bind(provider_id)
        .bind(self.now())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn failed(&self, id: Uuid, why: &str) -> Result<()> {
        sqlx::query(
            "UPDATE conversation_messages SET status='failed', error=$2, failed_at=$3, lease_until=NULL
             WHERE id=$1 AND status IN ('queued','sending')",
        )
        .bind(id)
        .bind(why)
        .bind(self.now())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn again(&self, id: Uuid, from: &str, why: Option<&str>, wait: Duration) -> Result<()> {
        sqlx::query(
            "UPDATE conversation_messages SET status='queued', error=$3, next_attempt_at=$4, lease_until=NULL WHERE id=$1 AND status=$2",
        )
        .bind(id)
        .bind(from)
        .bind(why)
        .bind(self.now() + wait)
        .execute(self.pool())
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metas_limits() {
        let c = |v: Value| check(&serde_json::from_value(v).unwrap());
        assert!(c(json!({"type": "text", "body": "hi"})).is_ok());
        assert!(c(json!({"type": "text", "body": " "})).is_err());
        assert!(c(json!({"type": "text", "body": "x".repeat(4097)})).is_err());
        assert!(c(json!({"type": "media", "media": "image", "link": "http://x.example/a"})).is_err());
        assert!(c(json!({"type": "media", "media": "image"})).is_err());
        assert!(c(json!({"type": "buttons", "body": "?", "buttons": [{"id": "y", "title": "Yes"}]})).is_ok());
        assert!(c(json!({"type": "buttons", "body": "?", "buttons": []})).is_err());
        assert!(c(
            json!({"type": "list", "body": "?", "button": "Open", "rows": [{"id": "1", "title": "x".repeat(25)}]})
        )
        .is_err());
    }
}
