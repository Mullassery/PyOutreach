//! The inbox: one conversation per contact and number, with everything sent
//! and received, by journeys as well as by people.

use chrono::{DateTime, Duration, DurationRound, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::accounts::Account;
use super::{Contact, Outgoing, WhatsApp};
use crate::intake::{check_id, lock_customer, lock_known, Event};
use crate::templates::Rendered;
use crate::{audit, privacy, Error, Result, Tx};

pub const MAX_TEXT: usize = 4096;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Conversation {
    pub id: Uuid,
    pub channel: String,
    pub contact: Option<String>,
    pub contact_user_id: Option<String>,
    pub contact_name: Option<String>,
    pub customer_id: Option<String>,
    pub status: String,
    pub assigned_to: Option<String>,
    /// Set while an agent asks for a person.
    pub handover_reason: Option<String>,
    pub unread: i32,
    /// Free text may be sent until then.
    pub window_until: Option<DateTime<Utc>>,
    pub marketing_stopped_at: Option<DateTime<Utc>>,
    pub summary: Option<String>,
    pub intent: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_message_at: DateTime<Utc>,
}

const COLS: &str =
    "id, channel, contact, contact_user_id, contact_name, customer_id, status, assigned_to, handover_reason,
    unread, window_until, marketing_stopped_at, summary, intent, created_at, last_message_at";

impl Conversation {
    pub fn who(&self) -> Contact {
        Contact {
            phone: self.contact.clone(),
            user_id: self.contact_user_id.clone(),
        }
    }
    pub fn window_open(&self, now: DateTime<Utc>) -> bool {
        self.window_until.is_some_and(|t| t > now)
    }
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Entry {
    pub id: Uuid,
    /// `in`, `out` or `note`.
    pub direction: String,
    pub kind: String,
    pub body: String,
    pub content: Value,
    /// Set for a journey's message.
    pub outbox_message_id: Option<Uuid>,
    pub author: Option<String>,
    pub status: String,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub sent_at: Option<DateTime<Utc>>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub read_at: Option<DateTime<Utc>>,
}

pub const ENTRY: &str =
    "id, direction, kind, body, content, outbox_message_id, author, status, error, created_at, sent_at,
    delivered_at, read_at";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Search {
    pub status: Option<String>,
    /// A key's name, or `none`.
    pub assigned_to: Option<String>,
    pub customer_id: Option<String>,
    /// Words in the messages, or part of the name or number.
    pub q: Option<String>,
    #[serde(default)]
    pub unread: bool,
    /// Only those an agent handed over.
    #[serde(default)]
    pub handover: bool,
    /// Where the last page ended.
    pub before: Option<DateTime<Utc>>,
    pub limit: Option<i64>,
    /// So that a sandbox can be named here, as everywhere.
    #[serde(rename = "sandbox")]
    _sandbox: Option<Uuid>,
}

pub async fn list(pool: &PgPool, tenant: Uuid, s: &Search) -> Result<Vec<Conversation>> {
    let q = s.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let digits: String = q.unwrap_or_default().chars().filter(char::is_ascii_digit).collect();
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM conversations WHERE tenant_id=$1 AND ($2::text IS NULL OR status=$2)
            AND ($3::text IS NULL OR (CASE WHEN $3='none' THEN assigned_to IS NULL ELSE assigned_to=$3 END))
            AND ($4::text IS NULL OR customer_id=$4) AND (NOT $5 OR unread > 0) AND (NOT $6 OR handover_reason IS NOT NULL)
            AND ($7::timestamptz IS NULL OR last_message_at < $7)
            AND ($8::text IS NULL OR position(lower($8) in lower(contact_name)) > 0
                OR (length($9) >= 4 AND position($9 in contact) > 0)
                OR id IN (SELECT conversation_id FROM conversation_messages
                    WHERE tenant_id=$1 AND to_tsvector('simple', body) @@ websearch_to_tsquery('simple', $8)))
         ORDER BY last_message_at DESC, id LIMIT $10"
    ))
    .bind(tenant)
    .bind(&s.status)
    .bind(&s.assigned_to)
    .bind(&s.customer_id)
    .bind(s.unread)
    .bind(s.handover)
    .bind(s.before)
    .bind(q)
    .bind(digits)
    .bind(s.limit.unwrap_or(50).clamp(1, 200))
    .fetch_all(pool)
    .await?)
}

pub async fn get(pool: &PgPool, tenant: Uuid, id: Uuid) -> Result<Conversation> {
    sqlx::query_as(&format!(
        "SELECT {COLS} FROM conversations WHERE tenant_id=$1 AND id=$2"
    ))
    .bind(tenant)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::NotFound("conversation"))
}

/// The latest messages first.
pub async fn messages(pool: &PgPool, tenant: Uuid, id: Uuid, before: Option<Uuid>, limit: i64) -> Result<Vec<Entry>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {ENTRY} FROM conversation_messages WHERE tenant_id=$1 AND conversation_id=$2
            AND ($3::uuid IS NULL OR (created_at, seq) < (SELECT created_at, seq FROM conversation_messages WHERE id=$3 AND conversation_id=$2))
            ORDER BY created_at DESC, seq DESC LIMIT $4"
    ))
    .bind(tenant)
    .bind(id)
    .bind(before)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await?)
}

/// Tells "not mentioned" from "set to nothing".
fn given<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::deserialize(d).map(Some)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub status: Option<String>,
    #[serde(default, deserialize_with = "given")]
    pub assigned_to: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    pub customer_id: Option<Option<String>>,
}

pub async fn change(
    pool: &PgPool,
    tenant: Uuid,
    id: Uuid,
    c: &Change,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Conversation> {
    get(pool, tenant, id).await?;
    if c.status
        .as_deref()
        .is_some_and(|s| !["open", "pending", "closed"].contains(&s))
    {
        return Err(Error::Invalid("status is open, pending or closed".into()));
    }
    // Under the customer's lock, so nobody is linked while being erased.
    let mut linked = None;
    let mut tx = match &c.customer_id {
        Some(Some(customer)) => {
            check_id("customer_id", customer)?;
            let (tx, customer) = lock_known(pool, tenant, customer).await?;
            linked = Some(customer);
            tx
        }
        _ => pool.begin().await?,
    };
    let taken = c.assigned_to.as_ref().is_some_and(Option::is_some) || c.status.as_deref() == Some("closed");
    let changed = sqlx::query_as(&format!(
        "UPDATE conversations SET status=COALESCE($3, status), assigned_to=CASE WHEN $4 THEN $5 ELSE assigned_to END,
            customer_id=CASE WHEN $6 THEN $7 ELSE customer_id END,
            handover_reason=CASE WHEN $8 THEN NULL ELSE handover_reason END WHERE tenant_id=$1 AND id=$2 RETURNING {COLS}"
    ))
    .bind(tenant)
    .bind(id)
    .bind(&c.status)
    .bind(c.assigned_to.is_some())
    .bind(c.assigned_to.clone().flatten())
    .bind(c.customer_id.is_some())
    .bind(&linked)
    .bind(taken)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound("conversation"))?;
    let mut detail = json!({});
    if let Some(s) = &c.status {
        detail["status"] = json!(s);
    }
    if let Some(a) = &c.assigned_to {
        detail["assigned_to"] = json!(a);
    }
    if c.customer_id.is_some() {
        detail["linked"] = json!(linked.is_some());
    }
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "conversation.change",
        &id.to_string(),
        detail,
    )
    .await?;
    tx.commit().await?;
    Ok(changed)
}

/// For colleagues only; never sent.
pub async fn note(pool: &PgPool, tenant: Uuid, id: Uuid, body: &str, actor: &str, now: DateTime<Utc>) -> Result<Entry> {
    get(pool, tenant, id).await?;
    let body = body.trim();
    if body.is_empty() || body.chars().count() > MAX_TEXT {
        return Err(Error::Invalid(format!("a note has 1 to {MAX_TEXT} characters")));
    }
    Ok(sqlx::query_as(&format!(
        "INSERT INTO conversation_messages (id, tenant_id, conversation_id, direction, kind, body, author, status, created_at)
         VALUES ($1,$2,$3,'note','note',$4,$5,'note',$6) RETURNING {ENTRY}"
    ))
    .bind(Uuid::new_v4())
    .bind(tenant)
    .bind(id)
    .bind(body)
    .bind(actor)
    .bind(now)
    .fetch_one(pool)
    .await?)
}

/// An agent asks for a person.
pub async fn hand_over(
    pool: &PgPool,
    tenant: Uuid,
    id: Uuid,
    reason: &str,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let reason: String = reason.trim().chars().take(500).collect();
    if reason.is_empty() {
        return Err(Error::Invalid("say why a person is needed".into()));
    }
    let mut tx = pool.begin().await?;
    let found = sqlx::query(
        "UPDATE conversations SET handover_reason=$3, status=CASE WHEN status='closed' THEN 'open' ELSE status END
         WHERE tenant_id=$1 AND id=$2",
    )
    .bind(tenant)
    .bind(id)
    .bind(&reason)
    .execute(&mut *tx)
    .await?;
    if found.rows_affected() == 0 {
        return Err(Error::NotFound("conversation"));
    }
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "conversation.hand_over",
        &id.to_string(),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// What an assistant found out, for the list.
pub async fn describe(
    pool: &PgPool,
    tenant: Uuid,
    id: Uuid,
    summary: Option<&str>,
    intent: Option<&str>,
) -> Result<()> {
    let cut = |s: Option<&str>, n: usize| s.map(|s| s.trim().chars().take(n).collect::<String>());
    let found = sqlx::query(
        "UPDATE conversations SET summary=COALESCE($3, summary), intent=COALESCE($4, intent) WHERE tenant_id=$1 AND id=$2",
    )
    .bind(tenant)
    .bind(id)
    .bind(cut(summary, 2000))
    .bind(cut(intent, 100))
    .execute(pool)
    .await?;
    match found.rows_affected() {
        0 => Err(Error::NotFound("conversation")),
        _ => Ok(()),
    }
}

/// Whether this person's messages may go to somebody else's software, such as
/// an AI provider or an agent.
pub async fn may_share(pool: &PgPool, tenant: Uuid, c: &Conversation) -> Result<()> {
    let Some(customer) = &c.customer_id else { return Ok(()) };
    let scopes = privacy::restrictions(&mut *pool.acquire().await?, tenant, customer).await?;
    match scopes
        .iter()
        .find(|s| privacy::stops_everything(s) || ["third_party_sharing", "profiling"].contains(&s.as_str()))
    {
        Some(s) => Err(Error::Conflict(format!("this customer's data may not be shared: {s}"))),
        None => Ok(()),
    }
}

/// Finds or makes the conversation, and joins two that turn out to be with
/// the same person. Returns its id and its customer.
pub(crate) async fn open(
    tx: &mut Tx<'_>,
    account: &Account,
    who: &Contact,
    name: Option<&str>,
    customer: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(Uuid, Option<String>)> {
    // Two first messages at once must not make two conversations.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 5))")
        .bind(format!(
            "{}:{}",
            account.phone_number_id,
            who.phone
                .as_ref()
                .or(who.user_id.as_ref())
                .map(String::as_str)
                .unwrap_or_default()
        ))
        .execute(&mut **tx)
        .await?;
    let found: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM conversations WHERE tenant_id=$1 AND phone_number_id=$2 AND (contact=$3 OR contact_user_id=$4)
         ORDER BY contact IS NOT DISTINCT FROM $3 DESC, id FOR UPDATE",
    )
    .bind(account.tenant_id)
    .bind(&account.phone_number_id)
    .bind(&who.phone)
    .bind(&who.user_id)
    .fetch_all(&mut **tx)
    .await?;
    let Some((id,)) = found.first().copied() else {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO conversations (id, tenant_id, channel, phone_number_id, contact, contact_user_id, contact_name,
                customer_id, created_at, last_message_at) VALUES ($1,$2,'whatsapp',$3,$4,$5,$6,$7,$8,$8)",
        )
        .bind(id)
        .bind(account.tenant_id)
        .bind(&account.phone_number_id)
        .bind(&who.phone)
        .bind(&who.user_id)
        .bind(name)
        .bind(customer)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        return Ok((id, customer.map(String::from)));
    };
    for (other,) in &found[1..] {
        sqlx::query("UPDATE conversation_messages SET conversation_id=$1, request_key=NULL WHERE conversation_id=$2")
            .bind(id)
            .bind(other)
            .execute(&mut **tx)
            .await?;
        sqlx::query("UPDATE agent_proposals SET conversation_id=$1 WHERE conversation_id=$2")
            .bind(id)
            .bind(other)
            .execute(&mut **tx)
            .await?;
        // A "no" to marketing in either one stands.
        sqlx::query(
            "UPDATE conversations c SET marketing_stopped_at=GREATEST(c.marketing_stopped_at, o.marketing_stopped_at),
                window_until=GREATEST(c.window_until, o.window_until), unread=c.unread + o.unread,
                customer_id=COALESCE(c.customer_id, o.customer_id)
             FROM conversations o WHERE c.id=$1 AND o.id=$2",
        )
        .bind(id)
        .bind(other)
        .execute(&mut **tx)
        .await?;
        sqlx::query("DELETE FROM conversations WHERE id=$1")
            .bind(other)
            .execute(&mut **tx)
            .await?;
    }
    let customer: Option<String> = sqlx::query_scalar(
        "UPDATE conversations SET contact=COALESCE($2, contact), contact_user_id=COALESCE($3, contact_user_id),
            contact_name=COALESCE($4, contact_name), customer_id=COALESCE(customer_id, $5) WHERE id=$1 RETURNING customer_id",
    )
    .bind(id)
    .bind(&who.phone)
    .bind(&who.user_id)
    .bind(name)
    .bind(customer)
    .fetch_one(&mut **tx)
    .await?;
    Ok((id, customer))
}

/// A journey's message as the provider is given it.
pub fn outgoing(c: &Rendered) -> Outgoing {
    match &c.whatsapp {
        Some(filled) => Outgoing::Template { filled: filled.clone() },
        None => Outgoing::Text {
            body: match &c.link {
                Some(l) => format!("{}\n{l}", c.body),
                None => c.body.clone(),
            },
        },
    }
}

pub fn kind_of(o: &Outgoing) -> &'static str {
    match o {
        Outgoing::Text { .. } => "text",
        Outgoing::Template { .. } => "template",
        Outgoing::Media { media, .. } => media.as_str(),
        Outgoing::Buttons { .. } | Outgoing::List { .. } => "interactive",
        Outgoing::Reaction { .. } => "reaction",
    }
}

pub(crate) struct Journeyed<'a> {
    pub outbox_id: Uuid,
    pub customer: &'a str,
    pub content: &'a Rendered,
    pub provider_id: &'a str,
}

impl WhatsApp {
    /// Adds a message the outbox sent to its conversation. Doing it twice
    /// changes nothing.
    pub(crate) async fn record_sent(&self, account: &Account, who: &Contact, m: Journeyed<'_>) -> Result<()> {
        let now = self.now();
        let (mut tx, customer) = match lock_known(self.pool(), account.tenant_id, m.customer).await {
            Err(Error::Erased) => return Ok(()),
            other => other?,
        };
        let (id, _) = open(&mut tx, account, who, None, Some(&customer), now).await?;
        let out = outgoing(m.content);
        let new = sqlx::query(
            "INSERT INTO conversation_messages (id, tenant_id, conversation_id, direction, kind, body, content, provider_id,
                outbox_message_id, status, created_at, sent_at) VALUES ($1,$2,$3,'out',$4,$5,$6,$7,$8,'sent',$9,$9)
             ON CONFLICT DO NOTHING",
        )
        .bind(Uuid::new_v4())
        .bind(account.tenant_id)
        .bind(id)
        .bind(kind_of(&out))
        .bind(&m.content.body)
        .bind(json!(out))
        .bind(m.provider_id)
        .bind(m.outbox_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if new.rows_affected() > 0 {
            sqlx::query("UPDATE conversations SET last_message_at=GREATEST(last_message_at, $2) WHERE id=$1")
                .bind(id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// They want no more marketing. It is kept with the conversation, and for
    /// a known customer as a refusal of the channel.
    ///
    /// Meta's times are whole seconds. If the person also agreed within that
    /// second, the refusal counts.
    pub(crate) async fn stop_marketing(
        &self,
        tenant: Uuid,
        conversation: Uuid,
        source: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let at = at.duration_trunc(Duration::seconds(1)).unwrap_or(at) + Duration::microseconds(999_999);
        let customer: Option<Option<String>> = sqlx::query_scalar(
            "UPDATE conversations SET marketing_stopped_at=GREATEST(marketing_stopped_at, $3) WHERE tenant_id=$1 AND id=$2
             RETURNING customer_id",
        )
        .bind(tenant)
        .bind(conversation)
        .bind(at)
        .fetch_optional(self.pool())
        .await?;
        let Some(customer) = customer.flatten() else {
            return Ok(());
        };
        let (mut tx, customer) = lock_customer(self.pool(), tenant, &customer).await?;
        // An answer they gave later stands.
        sqlx::query(
            "INSERT INTO channel_permissions VALUES ($1,$2,'whatsapp',false,$4,$3) ON CONFLICT (tenant_id, customer_id, channel)
             DO UPDATE SET allowed=false, source=EXCLUDED.source, decided_at=$3 WHERE channel_permissions.decided_at <= $3",
        )
        .bind(tenant)
        .bind(&customer)
        .bind(at)
        .bind(source)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let key = format!("{conversation}:{}", at.timestamp());
        self.raise(
            tenant,
            &customer,
            "whatsapp.unsubscribed",
            &key,
            at,
            json!({"source": source}),
        )
        .await
    }

    /// Tells journeys and analytics. `key` is the same for every repeat.
    pub(crate) async fn raise(
        &self,
        tenant: Uuid,
        customer: &str,
        event_type: &str,
        key: &str,
        at: DateTime<Utc>,
        data: Value,
    ) -> Result<()> {
        let digest = Sha256::digest(format!("{event_type}:{key}"));
        let event = Event {
            event_id: uuid::Builder::from_custom_bytes(digest[..16].try_into().expect("16 bytes")).into_uuid(),
            event_type: event_type.into(),
            customer_id: customer.into(),
            occurred_at: at,
            data,
            batch_id: None,
        };
        match self.intake.event(tenant, event).await {
            Ok(_) | Err(Error::Erased) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Somebody has looked. With read receipts on, the person sees that too.
    pub async fn mark_read(&self, tenant: Uuid, id: Uuid) -> Result<()> {
        let seen = sqlx::query("UPDATE conversations SET unread=0 WHERE tenant_id=$1 AND id=$2 AND unread > 0")
            .bind(tenant)
            .bind(id)
            .execute(self.pool())
            .await?;
        if seen.rows_affected() == 0 {
            return get(self.pool(), tenant, id).await.map(|_| ());
        }
        let Some(account) = super::accounts::get(self.pool(), tenant).await? else {
            return Ok(());
        };
        if !account.config.read_receipts {
            return Ok(());
        }
        let last: Option<String> = sqlx::query_scalar(
            "SELECT m.provider_id FROM conversation_messages m JOIN conversations c ON c.id=m.conversation_id
             WHERE m.tenant_id=$1 AND m.conversation_id=$2 AND m.direction='in' AND m.provider_id IS NOT NULL
                AND c.phone_number_id=$3 ORDER BY m.created_at DESC LIMIT 1",
        )
        .bind(tenant)
        .bind(id)
        .bind(&account.phone_number_id)
        .fetch_optional(self.pool())
        .await?;
        if let Some(last) = last {
            // Only a courtesy: it is not worth an error or another try.
            if let Err(e) = self.provider.mark_read(&account, &last).await {
                tracing::info!(error = %e, "could not send a read receipt");
            }
        }
        Ok(())
    }
}

/// Deletes messages past each tenant's `keep_days`, empty conversations with
/// them, and webhook items nobody needs any more.
pub async fn purge(pool: &PgPool, now: DateTime<Utc>) -> Result<u64> {
    let mut n = sqlx::query(
        "DELETE FROM conversation_messages m USING whatsapp_accounts a WHERE a.tenant_id=m.tenant_id
            AND m.created_at < $1 - make_interval(days => (a.config->>'keep_days')::int)",
    )
    .bind(now)
    .execute(pool)
    .await?
    .rows_affected();
    // A refusal is kept, whatever else goes.
    n += sqlx::query(
        "DELETE FROM conversations c USING whatsapp_accounts a WHERE a.tenant_id=c.tenant_id AND c.marketing_stopped_at IS NULL
            AND c.last_message_at < $1 - make_interval(days => (a.config->>'keep_days')::int)
            AND NOT EXISTS (SELECT 1 FROM conversation_messages m WHERE m.conversation_id=c.id)",
    )
    .bind(now)
    .execute(pool)
    .await?
    .rows_affected();
    n += sqlx::query(
        "DELETE FROM channel_events WHERE (status IN ('done','ignored') AND received_at < $1) OR (status='dead' AND received_at < $2)",
    )
    .bind(now - Duration::days(30))
    .bind(now - Duration::days(90))
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n)
}
