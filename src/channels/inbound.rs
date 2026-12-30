//! What the provider reports: messages people write, and what became of
//! ours. An item is stored before the webhook is answered, then processed by
//! a worker that tries again when something is in the way and keeps what
//! never works for an operator to see. Reports come twice and out of order,
//! so processing one again must change nothing.

use axum::http::HeaderMap;
use chrono::{DateTime, Duration, TimeZone, Utc};
use futures::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::accounts::{self, Account, News};
use super::{campaigns, conversations, meta, wa_templates, Contact, WhatsApp};
use crate::hub::Told;
use crate::intake::lock_known;
use crate::templates::Rendered;
use crate::{audit, Error, Result};

const LEASE_SECONDS: i64 = 120;
/// Eight tries over about ten minutes.
const MAX_ATTEMPTS: i32 = 8;
const AT_ONCE: usize = 8;

#[derive(sqlx::FromRow)]
struct Item {
    id: Uuid,
    tenant_id: Uuid,
    kind: String,
    payload: Option<Value>,
    attempts: i32,
    received_at: DateTime<Utc>,
}

enum Outcome {
    Done,
    /// Not about anything we know, such as another system's message.
    Ignored(&'static str),
    /// Something it depends on is not there yet.
    Later(&'static str),
}

#[derive(Debug, PartialEq)]
pub enum Received {
    Stored(usize),
    /// Not signed with this tenant's app secret.
    Refused,
}

/// Postgres cannot store the character zero, which nobody types.
pub(crate) fn storable(body: &[u8]) -> Vec<u8> {
    match std::str::from_utf8(body) {
        Ok(s) if s.contains("\\u0000") => s.replace("\\u0000", "\\ufffd").into_bytes(),
        _ => body.to_vec(),
    }
}

impl WhatsApp {
    /// Checks and stores a webhook. Nothing in it is trusted before that.
    pub async fn receive(&self, tenant: Uuid, headers: &HeaderMap, body: &[u8]) -> Result<Received> {
        let accounts = accounts::all(self.pool(), tenant).await?;
        if accounts.is_empty() {
            return Err(Error::NotFound("page"));
        }
        // Refused like any other, so strangers learn nothing; the operator sees
        // it in the log and in the account's problems. Meta tries again later.
        // Numbers of one tenant may belong to different apps.
        let genuine = accounts.iter().any(|a| {
            self.provider.genuine(a, headers, body).unwrap_or_else(|e| {
                tracing::error!(%tenant, error = %e, "cannot check WhatsApp webhooks");
                false
            })
        });
        if !genuine {
            return Ok(Received::Refused);
        }
        let now = self.now();
        let items = self.provider.read(&accounts, &storable(body)).map_err(Error::Invalid)?;
        let mut tx = self.pool().begin().await?;
        let mut stored = 0;
        for i in &items {
            stored += sqlx::query(
                "INSERT INTO channel_events (id, tenant_id, channel, kind, event_key, payload, next_attempt_at, received_at)
                 VALUES ($1,$2,'whatsapp',$3,$4,$5,$6,$6) ON CONFLICT DO NOTHING",
            )
            .bind(Uuid::new_v4())
            .bind(tenant)
            .bind(i.kind)
            .bind(&i.key)
            .bind(&i.payload)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected() as usize;
        }
        sqlx::query("UPDATE whatsapp_accounts SET last_webhook_at=$2 WHERE tenant_id=$1")
            .bind(tenant)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Received::Stored(stored))
    }

    pub async fn process_due(&self, limit: i64) -> Result<usize> {
        let now = self.now();
        let items: Vec<Item> = sqlx::query_as(
            "UPDATE channel_events SET attempts=attempts+1, lease_until=$2 WHERE id IN (
                SELECT id FROM channel_events WHERE status='queued' AND next_attempt_at <= $1
                    AND (lease_until IS NULL OR lease_until < $1)
                ORDER BY next_attempt_at, received_at LIMIT $3 FOR UPDATE SKIP LOCKED)
             RETURNING id, tenant_id, kind, payload, attempts, received_at",
        )
        .bind(now)
        .bind(now + Duration::seconds(LEASE_SECONDS))
        .bind(limit)
        .fetch_all(self.pool())
        .await?;
        let n = items.len();
        futures::stream::iter(items)
            .for_each_concurrent(AT_ONCE, |i| async move {
                let id = i.id;
                if let Err(e) = self.process(i).await {
                    tracing::error!(item = %id, error = %e, "could not note what became of a webhook item");
                }
            })
            .await;
        Ok(n)
    }

    async fn process(&self, i: Item) -> Result<()> {
        let payload = i.payload.clone().unwrap_or_default();
        let outcome = match accounts::at(self.pool(), i.tenant_id, payload["number"].as_str()).await? {
            None => Ok(Outcome::Ignored("the number was removed")),
            Some(a) => match i.kind.as_str() {
                "message" => self.message(&a, &payload, i.received_at, i.attempts).await,
                "echo" => self.echo(&a, &payload["message"], i.received_at, i.attempts).await,
                "history" => self.history(&a, &payload["thread"], i.received_at).await,
                "contacts" => self.app_contacts(&a, &payload["contacts"]).await,
                "status" => self.status(&a, &payload, i.received_at, i.attempts).await,
                "preference" => self.preference(&a, &payload["value"], i.received_at).await,
                "template" => self.template(&a, &payload).await,
                "account" => self.account(&a, &payload).await,
                _ => Ok(Outcome::Ignored("unknown kind")),
            },
        };
        let (status, error, wait) = match outcome {
            Ok(Outcome::Done) => ("done", None, None),
            Ok(Outcome::Ignored(why)) => ("ignored", Some(why.to_string()), None),
            Ok(Outcome::Later(why)) => ("queued", Some(why.to_string()), Some(i.attempts)),
            Err(e) => {
                tracing::warn!(item = %i.id, error = %e, "could not process a webhook item");
                ("queued", Some(e.to_string()), Some(i.attempts))
            }
        };
        let status = if wait.is_some_and(|a| a >= MAX_ATTEMPTS) {
            "dead"
        } else {
            status
        };
        let now = self.now();
        let next = now + Duration::seconds(wait.map_or(0, |a| 5 * (1 << a.clamp(0, 6))));
        // Once it is done the conversation holds what matters.
        sqlx::query(
            "UPDATE channel_events SET status=$2, error=$3, next_attempt_at=$4, lease_until=NULL,
                payload=CASE WHEN $2 IN ('done','ignored') THEN NULL ELSE payload END,
                finished_at=CASE WHEN $2='queued' THEN NULL ELSE $5 END WHERE id=$1 AND status='queued'",
        )
        .bind(i.id)
        .bind(status)
        .bind(error)
        .bind(next)
        .bind(now)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn message(&self, account: &Account, p: &Value, received: DateTime<Utc>, attempts: i32) -> Result<Outcome> {
        let (m, tenant) = (&p["message"], account.tenant_id);
        if ["edit", "revoke"].contains(&m["type"].as_str().unwrap_or_default()) {
            return self.corrected(tenant, m, "in", received, attempts).await;
        }
        let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(String::from);
        let who = Contact {
            phone: text(&m["from"]).filter(|f| f.chars().all(|c| c.is_ascii_digit())),
            user_id: text(&m["from_user_id"]).or_else(|| text(&p["contact"]["user_id"])),
        };
        let Some(provider_id) = text(&m["id"]).filter(|_| who.phone.is_some() || who.user_id.is_some()) else {
            return Ok(Outcome::Ignored("no sender"));
        };
        let at = time(&m["timestamp"], received);
        let name = text(&p["contact"]["profile"]["name"]).map(|n| n.chars().take(200).collect::<String>());
        let (kind, body, content) = describe(m);
        // Which of our messages it answers.
        let answered: Option<(Uuid, Option<Uuid>)> = match text(&m["context"]["id"]) {
            Some(id) => {
                sqlx::query_as(
                    "SELECT id, outbox_message_id FROM conversation_messages WHERE tenant_id=$1 AND provider_id=$2",
                )
                .bind(tenant)
                .bind(id)
                .fetch_optional(self.pool())
                .await?
            }
            None => None,
        };
        let mut content = json!({ "data": content });
        if let Some((id, _)) = answered {
            content["reply_to"] = json!(id);
        }
        // Which advertisement they came from.
        let referral = referral(&m["referral"]);
        if let Some(r) = &referral {
            content["referral"] = r.clone();
        }
        let mut tx = self.pool().begin().await?;
        let (id, mut customer) = conversations::open(&mut tx, account, &who, name.as_deref(), None, received).await?;
        let message = Uuid::new_v4();
        let new = sqlx::query(
            "INSERT INTO conversation_messages (id, tenant_id, conversation_id, direction, kind, body, content, provider_id, status,
                created_at) VALUES ($1,$2,$3,'in',$4,$5,$6,$7,'received',$8) ON CONFLICT DO NOTHING",
        )
        .bind(message)
        .bind(tenant)
        .bind(id)
        .bind(&kind)
        .bind(&body)
        .bind(&content)
        .bind(&provider_id)
        .bind(at)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if new {
            sqlx::query(
                "UPDATE conversations SET unread=unread+1, status='open', last_message_at=GREATEST(last_message_at, $2),
                    window_until=GREATEST(window_until, $3) WHERE id=$1",
            )
            .bind(id)
            .bind(at)
            // Meta may deliver late, but the window runs from when they wrote.
            .bind(at + Duration::hours(24))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        if new {
            if account.config.keep_files && content["data"]["id"].is_string() {
                self.want_file(message, received).await?;
            }
            // A thumbs-up is no question.
            if kind != "reaction" {
                self.wake(account, id, self.now()).await?;
            }
        }
        let mut unknown = Ok(());
        if customer.is_none() {
            match self.recognise(account, id, who.phone.as_deref()).await {
                Ok(found) => customer = found,
                // A refusal counts even while nobody can say whose it is.
                Err(e) => unknown = Err(e),
            }
        }
        let quoted = answered.and_then(|a| a.1);
        let about = match (&answered, quoted) {
            (None, _) => self.last_sent(id, at).await?,
            _ => quoted,
        };
        let stop = ["text", "button"].contains(&kind.as_str()) && account.stops(&body);
        if stop {
            self.stop_marketing(tenant, id, "said so in WhatsApp", at, about)
                .await?;
        }
        unknown?;
        let Some(customer) = customer else {
            return Ok(Outcome::Done);
        };
        let journey = match quoted {
            Some(o) => self.journey_of(tenant, o).await?,
            None => None,
        };
        let mut data = json!({"conversation_id": id, "kind": kind, "text": body});
        if let Some(r) = referral {
            data["referral"] = r;
        }
        if kind == "order" {
            data["order"] = order(&m["order"]);
        }
        if let Some((message, _, about)) = &journey {
            data["in_reply_to"] =
                json!({"message_id": message, "journey_id": about["journey_id"], "node_id": about["node_id"]});
        }
        self.raise(tenant, &customer, "whatsapp.received", &provider_id, at, data)
            .await?;
        // Journeys and reports hear that a message was answered.
        let answered = match about {
            Some(o) if !stop && !["button", "interactive", "reaction"].contains(&kind.as_str()) => {
                self.journey_of(tenant, o).await?
            }
            _ => None,
        };
        if let Some((_, customer, mut data)) = answered {
            data["conversation_id"] = json!(id);
            data["quoted"] = json!(quoted.is_some());
            self.raise(tenant, &customer, "whatsapp.replied", &provider_id, at, data)
                .await?;
        }
        // Pressing a button of a journey's message is that message's click.
        if let Some((message, customer, mut data)) =
            journey.filter(|_| ["button", "interactive"].contains(&kind.as_str()))
        {
            data["button"] = json!(body);
            self.raise(tenant, &customer, "whatsapp.clicked", &message.to_string(), at, data)
                .await?;
        }
        Ok(Outcome::Done)
    }

    /// Links a conversation to the one customer with this number. Nobody is
    /// guessed: with two, a person has to choose.
    async fn recognise(&self, account: &Account, conversation: Uuid, phone: Option<&str>) -> Result<Option<String>> {
        let Some(phone) = phone else { return Ok(None) };
        let found = match &self.hub {
            Some(hub) => hub
                .with_phone(account.tenant_id, phone)
                .await
                .map_err(|e| Error::Conflict(format!("{e:#}")))?,
            None => self.with_phone(account, phone).await?,
        };
        let [customer] = found.as_slice() else { return Ok(None) };
        let (mut tx, customer) = match lock_known(self.pool(), account.tenant_id, customer).await {
            Err(Error::Erased) => return Ok(None),
            other => other?,
        };
        sqlx::query("UPDATE conversations SET customer_id=$2 WHERE id=$1 AND customer_id IS NULL")
            .bind(conversation)
            .bind(&customer)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(customer))
    }

    /// Our own customers with this number, however it was written.
    async fn with_phone(&self, account: &Account, phone: &str) -> Result<Vec<String>> {
        let mut written = vec![phone.to_string(), format!("00{phone}")];
        if let Some(rest) = account
            .config
            .country_code
            .as_ref()
            .and_then(|c| phone.strip_prefix(c.as_str()))
        {
            written.push(format!("0{rest}"));
        }
        let usual = account.config.phone_path == accounts::contact_phone();
        let number = match usual {
            true => "COALESCE(profile #>> '{core/contact@1.0,phone}', profile ->> 'phone')",
            false => "profile #>> $3",
        };
        // The first form has an index, whose expression must stay the same.
        let found: Vec<(String, Value)> = sqlx::query_as(&format!(
            "SELECT customer_id, profile FROM customers WHERE tenant_id=$1 AND NOT archived AND $3::text[] IS NOT NULL
                AND {number} IS NOT NULL AND regexp_replace({number}, '\\D', '', 'g') = ANY($2) LIMIT 20"
        ))
        .bind(account.tenant_id)
        .bind(&written)
        .bind(&account.config.phone_path)
        .fetch_all(self.pool())
        .await?;
        Ok(found
            .into_iter()
            .filter(|(_, profile)| account.phone_of(profile).as_deref() == Some(phone))
            .map(|(id, _)| id)
            .collect())
    }

    /// Whom a journey's message went to, and what its events say.
    pub(crate) async fn journey_of(&self, tenant: Uuid, message: Uuid) -> Result<Option<(Uuid, String, Value)>> {
        let found: Option<(String, Uuid, String)> =
            sqlx::query_as("SELECT customer_id, journey_id, node_id FROM all_messages WHERE id=$1 AND tenant_id=$2")
                .bind(message)
                .bind(tenant)
                .fetch_optional(self.pool())
                .await?;
        Ok(found.map(|(customer, journey, node)| {
            let data = json!({"message_id": message, "journey_id": journey, "node_id": node});
            (message, customer, data)
        }))
    }

    async fn status(&self, account: &Account, p: &Value, received: DateTime<Utc>, attempts: i32) -> Result<Outcome> {
        let tenant = account.tenant_id;
        let (Some(provider_id), Some(status)) = (p["id"].as_str(), p["status"].as_str()) else {
            return Ok(Outcome::Ignored("incomplete"));
        };
        if !["sent", "delivered", "read", "failed"].contains(&status) {
            return Ok(Outcome::Ignored("a status that means nothing here"));
        }
        let ours = p["biz_opaque_callback_data"]
            .as_str()
            .and_then(|r| Uuid::parse_str(r).ok());
        let at = time(&p["timestamp"], received);
        let found = self.reported(tenant, provider_id, ours).await?;
        // A late word about the first try of a message that goes again.
        if found.is_some_and(|f| f.3) {
            return Ok(Outcome::Ignored("about a try that Meta held back"));
        }
        let (id, conversation, outbox, _) = match (found, ours) {
            (Some(f), _) => f,
            // Its sender may be about to write it down, or never could.
            (None, Some(ours)) => match self.restore(account, p, provider_id, ours).await? {
                Some(Outcome::Done) => match self.reported(tenant, provider_id, Some(ours)).await? {
                    Some(f) => f,
                    None => return Ok(Outcome::Later("the message is being written down")),
                },
                Some(o) => return Ok(o),
                None => return Ok(Outcome::Ignored("not a message of ours")),
            },
            (None, None) if attempts < 3 => return Ok(Outcome::Later("no such message yet")),
            (None, None) => return Ok(Outcome::Ignored("not a message of ours")),
        };
        let failure = (status == "failed").then(|| meta::reported(&p["errors"][0]));
        if failure.as_ref().is_some_and(|f| f.code == Some(HELD_BACK)) {
            match self.once_more(tenant, id, outbox).await? {
                Again::Yes => return Ok(Outcome::Done),
                Again::NotYet => return Ok(Outcome::Later("the message is still being sent")),
                Again::No => {}
            }
        }
        // Only forward: `delivered` may come after `read`.
        sqlx::query(
            "UPDATE conversation_messages SET provider_id=COALESCE(provider_id, $2), sent_at=COALESCE(sent_at, $4), lease_until=NULL,
                delivered_at=CASE WHEN $3 IN ('delivered','read') THEN LEAST(delivered_at, $4) ELSE delivered_at END,
                read_at=CASE WHEN $3='read' THEN LEAST(read_at, $4) ELSE read_at END,
                failed_at=CASE WHEN $3='failed' THEN $4 ELSE failed_at END, error=CASE WHEN $3='failed' THEN $5 ELSE NULL END, status=$3
             WHERE id=$1 AND array_position(ARRAY['queued','sending','unknown','sent','failed','delivered','read'], status)
                < array_position(ARRAY['queued','sending','unknown','sent','failed','delivered','read'], $3)",
        )
        .bind(id)
        .bind(provider_id)
        .bind(status)
        .bind(at)
        .bind(failure.as_ref().map(|f| f.to_string()))
        .execute(self.pool())
        .await?;
        if let Some(f) = &failure {
            accounts::note(self.pool(), account, f, self.now()).await?;
            if f.stopped {
                self.stop_marketing(tenant, conversation, "stopped marketing in WhatsApp", at, outbox)
                    .await?;
            }
        }
        let Some(outbox) = outbox else { return Ok(Outcome::Done) };
        let Some((message, customer, mut data)) = self.journey_of(tenant, outbox).await? else {
            return Ok(Outcome::Done);
        };
        let event = match status {
            "delivered" => "whatsapp.delivered",
            "read" => "whatsapp.opened",
            "failed" => "whatsapp.failed",
            _ => return Ok(Outcome::Done),
        };
        if let Some(f) = &failure {
            data["error"] = json!(f.to_string());
            data["code"] = json!(f.code);
            // Accepted and then not delivered: the journey should know now.
            sqlx::query(
                "WITH m AS (UPDATE outbox_messages SET status='failed', detail=$3 WHERE id=$1 AND tenant_id=$4 AND status IN ('sent','unknown')
                    RETURNING execution_id)
                 UPDATE executions SET wake_at=$2 WHERE id IN (SELECT execution_id FROM m) AND status='waiting' AND wake_at > $2",
            )
            .bind(message)
            .bind(self.now())
            .bind(json!({"reason": "not_delivered", "error": f.to_string(), "code": f.code}))
            .bind(tenant)
            .execute(self.pool())
            .await?;
        }
        self.raise(tenant, &customer, event, &message.to_string(), at, data)
            .await?;
        Ok(Outcome::Done)
    }

    async fn reported(
        &self,
        tenant: Uuid,
        provider_id: &str,
        ours: Option<Uuid>,
    ) -> Result<Option<(Uuid, Uuid, Option<Uuid>, bool)>> {
        Ok(sqlx::query_as(
            "SELECT id, conversation_id, outbox_message_id, status='queued' AND held_back_at IS NOT NULL FROM conversation_messages WHERE tenant_id=$1 AND direction='out'
                AND (provider_id=$2 OR id=$3 OR outbox_message_id=$3) LIMIT 1",
        )
        .bind(tenant)
        .bind(provider_id)
        .bind(ours)
        .fetch_optional(self.pool())
        .await?)
    }

    /// A journey's message whose sending was not written down, because our
    /// request got no answer. The report shows that it did arrive at Meta.
    async fn restore(&self, account: &Account, p: &Value, provider_id: &str, ours: Uuid) -> Result<Option<Outcome>> {
        let found: Option<(String, String, Option<Value>, bool)> = sqlx::query_as(
            "SELECT status, customer_id, rendered, held_back_at IS NOT NULL FROM outbox_messages WHERE id=$1 AND tenant_id=$2 AND channel='whatsapp'",
        )
        .bind(ours)
        .bind(account.tenant_id)
        .fetch_optional(self.pool())
        .await?;
        let Some((status, customer, rendered, held_back)) = found else {
            return Ok(None);
        };
        if held_back && status == "queued" {
            return Ok(Some(Outcome::Ignored("about a try that Meta held back")));
        }
        if status == "sending" {
            return Ok(Some(Outcome::Later("the message is still being sent")));
        }
        let text = |k: &str| p[k].as_str().map(String::from);
        let who = Contact {
            phone: text("recipient_id"),
            user_id: text("recipient_user_id"),
        };
        if who.phone.is_none() && who.user_id.is_none() {
            return Ok(Some(Outcome::Ignored("no recipient")));
        }
        let content: Rendered = rendered
            .and_then(|r| serde_json::from_value(r).ok())
            .unwrap_or_default();
        self.record_sent(
            account,
            &who,
            conversations::Journeyed {
                outbox_id: ours,
                customer: &customer,
                content: &content,
                provider_id,
            },
        )
        .await?;
        sqlx::query(
            "UPDATE outbox_messages SET status='sent', detail='{}', provider_ref=$2 WHERE id=$1 AND status='unknown'",
        )
        .bind(ours)
        .bind(provider_id)
        .execute(self.pool())
        .await?;
        Ok(Some(Outcome::Done))
    }

    /// The marketing switch in the person's own WhatsApp. Turning it on again
    /// there is no consent to us, so only "stop" does anything.
    async fn preference(&self, account: &Account, value: &Value, received: DateTime<Utc>) -> Result<Outcome> {
        for u in value["user_preferences"].as_array().into_iter().flatten() {
            if u["value"] != "stop" || u["category"].as_str().is_some_and(|c| c != "marketing_messages") {
                continue;
            }
            let text = |k: &str| u[k].as_str().filter(|s| !s.is_empty()).map(String::from);
            let who = Contact {
                phone: text("wa_id"),
                user_id: text("user_id"),
            };
            if who.phone.is_none() && who.user_id.is_none() {
                continue;
            }
            let at = time(&u["timestamp"], received);
            let mut tx = self.pool().begin().await?;
            let (id, customer) = conversations::open(&mut tx, account, &who, None, None, at).await?;
            tx.commit().await?;
            if customer.is_none() {
                self.recognise(account, id, who.phone.as_deref()).await?;
            }
            self.stop_marketing(account.tenant_id, id, "stopped marketing in WhatsApp", at, None)
                .await?;
        }
        Ok(Outcome::Done)
    }

    async fn template(&self, account: &Account, p: &Value) -> Result<Outcome> {
        let v = &p["value"];
        let status = v["event"].as_str().map(str::to_uppercase);
        // At once, since a paused template must stop now; then the whole list
        // again, since reports can come in the wrong order.
        sqlx::query(
            "UPDATE whatsapp_templates SET status=COALESCE($4, status), quality=COALESCE($5, quality), category=COALESCE($6, category)
             WHERE tenant_id=$1 AND name=$2 AND language=$3",
        )
        .bind(account.tenant_id)
        .bind(v["message_template_name"].as_str())
        .bind(v["message_template_language"].as_str())
        .bind(status)
        .bind(v["new_quality_score"].as_str())
        .bind(v["new_category"].as_str().map(str::to_uppercase))
        .execute(self.pool())
        .await?;
        sqlx::query("UPDATE whatsapp_accounts SET templates_synced_at=NULL WHERE tenant_id=$1")
            .bind(account.tenant_id)
            .execute(self.pool())
            .await?;
        Ok(Outcome::Done)
    }

    async fn account(&self, account: &Account, p: &Value) -> Result<Outcome> {
        // The number is looked at again soon; the report itself is not proof.
        sqlx::query("UPDATE whatsapp_accounts SET checked_at=NULL WHERE tenant_id=$1")
            .bind(account.tenant_id)
            .execute(self.pool())
            .await?;
        let event = p["value"]["event"].as_str().unwrap_or_default().to_uppercase();
        let news = accounts::news(&p["value"], account.app_id().as_deref());
        if let Some(news) = &news {
            // Only this event is about one number.
            let number = p["value"]["phone_number"]
                .as_str()
                .filter(|_| event == "PHONE_NUMBER_REMOVED")
                .map(|n| n.chars().filter(char::is_ascii_digit).collect::<String>());
            accounts::heard(self.pool(), account.tenant_id, number.as_deref(), news, self.now()).await?;
        }
        let worse = matches!(news, Some(News::Stopped(..) | News::Restricted(..)));
        if worse || event == "FLAGGED" {
            let reason = format!("Meta reported {event} for this number");
            campaigns::pause_all(self.pool(), account.tenant_id, &reason, self.now()).await?;
        }
        Ok(Outcome::Done)
    }

    /// Meta held a marketing message back, to spare the person. It goes once
    /// more a day later, under every check it had before.
    async fn once_more(&self, tenant: Uuid, id: Uuid, outbox: Option<Uuid>) -> Result<Again> {
        let now = self.now();
        let next = now + Duration::hours(24);
        let Some(outbox) = outbox else {
            let again = sqlx::query(
                "UPDATE conversation_messages SET status='queued', held_back_at=$3, scheduled_for=$4, next_attempt_at=$4, provider_id=NULL,
                    sent_at=NULL, lease_until=NULL, attempts=0, error='Meta held it back; it goes once more a day later'
                 WHERE id=$1 AND tenant_id=$2 AND held_back_at IS NULL AND status IN ('sending','unknown','sent')",
            )
            .bind(id)
            .bind(tenant)
            .bind(now)
            .bind(next)
            .execute(self.pool())
            .await?;
            return Ok(if again.rows_affected() > 0 {
                Again::Yes
            } else {
                Again::No
            });
        };
        let mut tx = self.pool().begin().await?;
        let status: Option<(String, bool)> = sqlx::query_as(
            "SELECT status, held_back_at IS NOT NULL FROM outbox_messages WHERE id=$1 AND tenant_id=$2 FOR UPDATE",
        )
        .bind(outbox)
        .bind(tenant)
        .fetch_optional(&mut *tx)
        .await?;
        match status {
            Some((s, false)) if s == "sending" => return Ok(Again::NotYet),
            Some((s, false)) if ["sent", "unknown"].contains(&s.as_str()) => {}
            _ => return Ok(Again::No),
        }
        sqlx::query(
            "UPDATE outbox_messages SET status='queued', held_back_at=$2, next_attempt_at=$3, expires_at=GREATEST(expires_at, $4),
                provider_ref=NULL, finished_at=NULL, may_have_arrived=false, lease_token=NULL, lease_until=NULL,
                detail='{\"reason\":\"held_back_by_meta\"}' WHERE id=$1",
        )
        .bind(outbox)
        .bind(now)
        .bind(next)
        .bind(next + Duration::hours(24))
        .execute(&mut *tx)
        .await?;
        // It comes back with the next try.
        sqlx::query("DELETE FROM conversation_messages WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Again::Yes)
    }

    /// A message was changed or taken back by whoever wrote it.
    async fn corrected(
        &self,
        tenant: Uuid,
        m: &Value,
        direction: &str,
        received: DateTime<Utc>,
        attempts: i32,
    ) -> Result<Outcome> {
        let at = time(&m["timestamp"], received);
        let kind = m["type"].as_str().unwrap_or_default();
        let Some(original) = m[kind]["original_message_id"].as_str() else {
            return Ok(Outcome::Ignored("it does not say which message"));
        };
        let done = if kind == "revoke" {
            sqlx::query(
                "WITH m AS (UPDATE conversation_messages SET body='', content='{}', deleted_at=$4 WHERE tenant_id=$1 AND provider_id=$2 AND direction=$3
                    RETURNING id), f AS (DELETE FROM conversation_files WHERE message_id IN (SELECT id FROM m)) SELECT id FROM m",
            )
            .bind(tenant)
            .bind(original)
            .bind(direction)
            .bind(at)
            .execute(self.pool())
            .await?
        } else {
            let (_, body, data) = describe(&m["edit"]["message"]);
            sqlx::query(
                "UPDATE conversation_messages SET
                    body=CASE WHEN deleted_at IS NULL AND (edited_at IS NULL OR edited_at <= $4) THEN $5 ELSE body END,
                    content=CASE WHEN deleted_at IS NULL AND (edited_at IS NULL OR edited_at <= $4)
                        THEN content || jsonb_build_object('data', COALESCE(content->'data', '{}') || $6) ELSE content END,
                    edited_at=CASE WHEN deleted_at IS NULL THEN GREATEST(edited_at, $4) END
                 WHERE tenant_id=$1 AND provider_id=$2 AND direction=$3",
            )
            .bind(tenant)
            .bind(original)
            .bind(direction)
            .bind(at)
            .bind(body)
            .bind(if data.is_object() { data } else { json!({}) })
            .execute(self.pool())
            .await?
        };
        Ok(match done.rows_affected() {
            // The message itself may still be on its way.
            0 if attempts < 4 => Outcome::Later("no such message yet"),
            0 => Outcome::Ignored("not a message we have"),
            _ => Outcome::Done,
        })
    }

    /// Written in the phone app, to somebody. For everyone who looks at the
    /// conversation it is an answer like any other.
    async fn echo(&self, account: &Account, m: &Value, received: DateTime<Utc>, attempts: i32) -> Result<Outcome> {
        let tenant = account.tenant_id;
        if ["edit", "revoke"].contains(&m["type"].as_str().unwrap_or_default()) {
            return self.corrected(tenant, m, "out", received, attempts).await;
        }
        let text = |k: &str| m[k].as_str().filter(|s| !s.is_empty()).map(String::from);
        let who = Contact {
            phone: text("to").filter(|t| t.chars().all(|c| c.is_ascii_digit())),
            user_id: text("to_user_id"),
        };
        let Some(provider_id) = text("id").filter(|_| who.phone.is_some() || who.user_id.is_some()) else {
            return Ok(Outcome::Ignored("nobody it went to"));
        };
        let at = time(&m["timestamp"], received);
        let (kind, body, data) = describe(m);
        let mut tx = self.pool().begin().await?;
        let (id, customer) = conversations::open(&mut tx, account, &who, None, None, received).await?;
        let new = sqlx::query(
            "INSERT INTO conversation_messages (id, tenant_id, conversation_id, direction, kind, body, content, provider_id, status, origin,
                author, created_at, sent_at) VALUES ($1,$2,$3,'out',$4,$5,$6,$7,'sent','app','phone app',$8,$8) ON CONFLICT DO NOTHING",
        )
        .bind(Uuid::new_v4())
        .bind(tenant)
        .bind(id)
        .bind(kind)
        .bind(body)
        .bind(json!({ "data": data }))
        .bind(provider_id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        if new.rows_affected() > 0 {
            sqlx::query(
                "UPDATE conversations SET last_message_at=GREATEST(last_message_at, $2), unread=0, handover_reason=NULL WHERE id=$1",
            )
            .bind(id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        if customer.is_none() {
            self.recognise(account, id, who.phone.as_deref()).await?;
        }
        Ok(Outcome::Done)
    }

    /// A conversation from before the number was connected here. Journeys do
    /// not hear of it, and nothing in it counts as unread. A refusal in it
    /// counts, from when it was said.
    async fn history(&self, account: &Account, t: &Value, received: DateTime<Utc>) -> Result<Outcome> {
        let tenant = account.tenant_id;
        let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(String::from);
        let digits = |s: &String| s.chars().all(|c| c.is_ascii_digit());
        let who = Contact {
            phone: text(&t["context"]["wa_id"]).or_else(|| text(&t["id"])).filter(digits),
            user_id: text(&t["context"]["user_id"]),
        };
        let all = t["messages"].as_array().cloned().unwrap_or_default();
        if (who.phone.is_none() && who.user_id.is_none()) || all.iter().any(|m| m["group_id"].is_string()) {
            return Ok(Outcome::Ignored("a group, or nobody it was with"));
        }
        let mut stopped = None;
        let mut tx = self.pool().begin().await?;
        let times: Vec<DateTime<Utc>> = all.iter().map(|m| time(&m["timestamp"], received)).collect();
        let first = times.iter().min().copied().unwrap_or(received);
        let (id, customer) = conversations::open(&mut tx, account, &who, None, None, first).await?;
        for (m, at) in all.iter().zip(&times) {
            let kind = m["type"].as_str().unwrap_or_default();
            let Some(provider_id) = text(&m["id"]).filter(|_| !["errors", "edit", "revoke"].contains(&kind)) else {
                continue;
            };
            let from = text(&m["from"]);
            let theirs = m["from_user_id"].is_string() || (from.is_some() && from == who.phone);
            let (kind, body, data) = describe(m);
            let status = match m["history_context"]["status"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase()
                .as_str()
            {
                _ if theirs => "received",
                "read" | "played" => "read",
                "delivered" => "delivered",
                "error" | "failed" => "failed",
                _ => "sent",
            };
            if theirs && kind == "text" && account.stops(&body) {
                stopped = stopped.max(Some(*at));
            }
            sqlx::query(
                "INSERT INTO conversation_messages (id, tenant_id, conversation_id, direction, kind, body, content, provider_id, status,
                    origin, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'history',$10) ON CONFLICT DO NOTHING",
            )
            .bind(Uuid::new_v4())
            .bind(tenant)
            .bind(id)
            .bind(if theirs { "in" } else { "out" })
            .bind(kind)
            .bind(body)
            .bind(json!({ "data": data }))
            .bind(provider_id)
            .bind(status)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE conversations SET last_message_at=GREATEST(last_message_at, $2),
                    window_until=CASE WHEN $3 THEN GREATEST(window_until, $4) ELSE window_until END WHERE id=$1",
            )
            .bind(id)
            .bind(at)
            .bind(theirs)
            .bind(*at + Duration::hours(24))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        let known = match customer {
            Some(_) => Ok(None),
            None => self.recognise(account, id, who.phone.as_deref()).await,
        };
        if let Some(at) = stopped {
            self.stop_marketing(tenant, id, "said so in WhatsApp", at, None).await?;
        }
        known?;
        Ok(Outcome::Done)
    }

    /// Names from the phone's address book, for conversations there already
    /// are. Nobody is added: being in an address book is no agreement.
    async fn app_contacts(&self, account: &Account, all: &Value) -> Result<Outcome> {
        for c in all.as_array().into_iter().flatten() {
            let about = &c["contact"];
            let name = about["full_name"].as_str().or_else(|| about["first_name"].as_str());
            let (Some(name), false) = (name, c["action"] == "remove") else {
                continue;
            };
            let phone: String = about["phone_number"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .filter(char::is_ascii_digit)
                .collect();
            sqlx::query(
                "UPDATE conversations SET contact_name=$4 WHERE tenant_id=$1 AND phone_number_id=$2 AND contact_name IS NULL
                    AND (contact=$3 OR contact_user_id=$5)",
            )
            .bind(account.tenant_id)
            .bind(&account.phone_number_id)
            .bind(phone)
            .bind(name.chars().take(200).collect::<String>())
            .bind(about["user_id"].as_str())
            .execute(self.pool())
            .await?;
        }
        Ok(Outcome::Done)
    }

    /// Passes opt-outs on to PyCustomerHub, so that other tools respect them.
    /// What it could not take now is still due the next time.
    async fn tell_hub(&self) -> Result<usize> {
        let Some(hub) = &self.hub else { return Ok(0) };
        let due: Vec<(Uuid, Uuid, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT id, tenant_id, customer_id, marketing_stopped_at FROM conversations WHERE customer_id IS NOT NULL
                AND marketing_stopped_at IS NOT NULL AND (hub_told_at IS NULL OR hub_told_at < marketing_stopped_at)
             ORDER BY marketing_stopped_at LIMIT 100",
        )
        .fetch_all(self.pool())
        .await?;
        let mut n = 0;
        for (id, tenant, customer, at) in due {
            match hub.refuse_whatsapp(tenant, &customer).await {
                Ok(Told::Yes) => {}
                Ok(Told::Refused(status)) => {
                    tracing::warn!(conversation = %id, status, "PyCustomerHub will not take a WhatsApp opt-out");
                }
                Err(e) => {
                    tracing::warn!(error = format!("{e:#}"), "WhatsApp opt-outs wait for PyCustomerHub");
                    break;
                }
            }
            sqlx::query("UPDATE conversations SET hub_told_at=$2 WHERE id=$1")
                .bind(id)
                .bind(at)
                .execute(self.pool())
                .await?;
            n += 1;
        }
        Ok(n)
    }

    /// Looks at each number every hour and its templates every six, or soon
    /// after a report about them.
    pub async fn upkeep(&self) -> Result<usize> {
        let now = self.now();
        let mut n = self.tell_hub().await? + super::watch::look(self.pool(), now).await?;
        // Taken by writing the time first, so no two workers do the same.
        for (column, age) in [("checked_at", 1), ("templates_synced_at", 6)] {
            // Templates are the same for every number.
            let which = if column == "checked_at" { "true" } else { "main" };
            let due: Vec<(Uuid, String)> = sqlx::query_as(&format!(
                "UPDATE whatsapp_accounts SET {column}=$1 WHERE phone_number_id IN (SELECT phone_number_id FROM whatsapp_accounts
                    WHERE ({column} IS NULL OR {column} < $2) AND {which} LIMIT 20 FOR UPDATE SKIP LOCKED) RETURNING tenant_id, phone_number_id"
            ))
            .bind(now)
            .bind(now - Duration::hours(age))
            .fetch_all(self.pool())
            .await?;
            n += due.len();
            for (tenant, number) in due {
                let done = match column {
                    "checked_at" => accounts::check(self.pool(), &*self.provider, tenant, Some(&number), now)
                        .await
                        .map(|_| ()),
                    _ => wa_templates::sync(self.pool(), &*self.provider, tenant, now)
                        .await
                        .map(|_| ()),
                };
                if let Err(e) = done {
                    tracing::warn!(%tenant, error = %e, "could not look at a WhatsApp account");
                }
            }
        }
        Ok(n)
    }
}

/// Meta did not deliver, to keep the person from getting too much marketing.
const HELD_BACK: i64 = 131049;

enum Again {
    Yes,
    NotYet,
    No,
}

/// Which advertisement or post somebody came from, without its pictures.
fn referral(r: &Value) -> Option<Value> {
    let mut out = json!({});
    for k in [
        "source_type",
        "source_id",
        "source_url",
        "headline",
        "body",
        "ctwa_clid",
    ] {
        if let Some(v) = r[k].as_str() {
            out[k] = json!(v.chars().take(1000).collect::<String>());
        }
    }
    out.as_object().is_some_and(|o| !o.is_empty()).then_some(out)
}

/// What somebody ordered from the catalogue, for journeys to use.
fn order(o: &Value) -> Value {
    let items: Vec<Value> = o["product_items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| {
            json!({"product_id": i["product_retailer_id"], "quantity": number(&i["quantity"]), "price": number(&i["item_price"]),
                "currency": i["currency"]})
        })
        .collect();
    json!({"catalog_id": o["catalog_id"], "items": items})
}

/// Meta sends numbers as numbers or as text.
fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}

/// Seconds since 1970, as text. A time in the future is not believed.
fn time(v: &Value, received: DateTime<Utc>) -> DateTime<Utc> {
    v.as_str()
        .and_then(|s| s.parse().ok())
        .or_else(|| v.as_i64())
        .and_then(|s| Utc.timestamp_opt(s, 0).single())
        .map_or(received, |t| t.min(received))
}

/// A message's kind, the words in it, and the rest.
fn describe(m: &Value) -> (String, String, Value) {
    let kind = m["type"].as_str().unwrap_or("unsupported");
    let c = &m[kind];
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let body = match kind {
        "text" => text(&c["body"]),
        "image" | "video" | "document" | "audio" | "sticker" => text(&c["caption"]),
        "button" => text(&c["text"]),
        "interactive" => text(&c[c["type"].as_str().unwrap_or("none")]["title"]),
        "reaction" => text(&c["emoji"]),
        "system" => text(&c["body"]),
        "order" => {
            let items = c["product_items"].as_array().map_or(0, Vec::len);
            let words = text(&c["text"]);
            let what = format!("Order of {items} product{}", if items == 1 { "" } else { "s" });
            if words.is_empty() {
                what
            } else {
                format!("{what}: {words}")
            }
        }
        "location" => [text(&c["name"]), text(&c["address"])].join(" ").trim().to_string(),
        "contacts" => {
            let names = c
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| text(&p["name"]["formatted_name"]));
            names.collect::<Vec<_>>().join(", ")
        }
        _ => String::new(),
    };
    (kind.chars().take(40).collect(), body, c.clone())
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Logged {
    pub id: Uuid,
    pub kind: String,
    pub status: String,
    pub attempts: i32,
    pub error: Option<String>,
    pub received_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// For operators: what came in and what became of it, without its content.
pub async fn log(pool: &PgPool, tenant: Uuid, status: Option<&str>, limit: i64) -> Result<Vec<Logged>> {
    Ok(sqlx::query_as(
        "SELECT id, kind, status, attempts, error, received_at, finished_at FROM channel_events
         WHERE tenant_id=$1 AND ($2::text IS NULL OR status=$2) ORDER BY received_at DESC, id LIMIT $3",
    )
    .bind(tenant)
    .bind(status)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await?)
}

/// How many of the last day's items are in each state.
pub async fn counts(pool: &PgPool, tenant: Uuid, now: DateTime<Utc>) -> Result<Value> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(jsonb_object_agg(status, n), '{}') FROM (SELECT status, count(*) n FROM channel_events
            WHERE tenant_id=$1 AND (received_at > $2 OR status IN ('queued','dead')) GROUP BY status) s",
    )
    .bind(tenant)
    .bind(now - Duration::days(1))
    .fetch_one(pool)
    .await?)
}

/// Tries dead items again, once whatever was wrong is put right.
pub async fn retry(pool: &PgPool, tenant: Uuid, actor: &str, now: DateTime<Utc>) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query(
        "UPDATE channel_events SET status='queued', attempts=0, next_attempt_at=$2, finished_at=NULL
         WHERE tenant_id=$1 AND status='dead' AND payload IS NOT NULL",
    )
    .bind(tenant)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "whatsapp.retry_events",
        "whatsapp",
        json!({"items": n}),
    )
    .await?;
    tx.commit().await?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_described() {
        for (m, kind, body) in [
            (json!({"type": "text", "text": {"body": "hi"}}), "text", "hi"),
            (
                json!({"type": "image", "image": {"id": "1", "caption": "look"}}),
                "image",
                "look",
            ),
            (
                json!({"type": "interactive", "interactive": {"type": "button_reply", "button_reply": {"id": "a", "title": "Yes"}}}),
                "interactive",
                "Yes",
            ),
            (
                json!({"type": "contacts", "contacts": [{"name": {"formatted_name": "Bo"}}]}),
                "contacts",
                "Bo",
            ),
            (json!({"type": "hologram"}), "hologram", ""),
            (json!({}), "unsupported", ""),
        ] {
            let d = describe(&m);
            assert_eq!((d.0.as_str(), d.1.as_str()), (kind, body));
        }
    }

    #[test]
    fn times_are_not_from_the_future() {
        let now = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
        assert_eq!(time(&json!("1700000000"), now).timestamp(), 1_700_000_000);
        assert_eq!(time(&json!("1900000000"), now), now);
        assert_eq!(time(&json!("x"), now), now);
    }
}
