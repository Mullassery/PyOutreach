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
use super::{gate, wa_templates, Media, MediaKind, Outgoing, Parcel, Top, WhatsApp};
use crate::connect::{channels, usage};
use crate::consent::{self, Local};
use crate::hub::Hub;
use crate::outbox::{ConsentSource as _, SendError};
use crate::{audit, privacy, Error, Result, Tx};

const LEASE_SECONDS: i64 = 60;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewReply {
    pub content: Outgoing,
    /// One of the messages in the conversation.
    #[serde(default)]
    pub reply_to: Option<Uuid>,
    /// Not before then. It can be cancelled until it goes.
    #[serde(default)]
    pub send_at: Option<DateTime<Utc>>,
}

/// More than anybody writes on purpose.
const MAX_PARTS: usize = 10;
const MAX_AHEAD_DAYS: i64 = 30;

/// WhatsApp takes 4096 characters at once. A longer text is cut where a
/// paragraph, a line, a sentence or at least a word ends.
fn parts(text: &str, most: usize) -> Vec<String> {
    let mut out = vec![];
    let mut rest = text.trim();
    while rest.chars().count() > most {
        let end = rest.char_indices().nth(most).map_or(rest.len(), |(i, _)| i);
        let head = &rest[..end];
        let cut = ["\n\n", "\n", ". ", " "]
            .iter()
            .find_map(|sep| head.rfind(sep).map(|i| i + sep.len()).filter(|i| *i > end / 2))
            .unwrap_or(end);
        out.push(rest[..cut].trim_end().to_string());
        rest = rest[cut..].trim_start();
    }
    out.push(rest.to_string());
    out
}

fn length(what: &str, s: &str, max: usize) -> Result<(), String> {
    match s.trim().is_empty() || s.chars().count() > max {
        true => Err(format!("{what} has 1 to {max} characters")),
        false => Ok(()),
    }
}

fn file(media_id: &Option<String>, link: &Option<String>) -> Result<(), String> {
    match (media_id, link) {
        (Some(id), None) if !id.is_empty() && id.len() < 200 => Ok(()),
        (None, Some(l)) if l.starts_with("https://") && l.len() < 2000 => Ok(()),
        _ => Err("a file needs either 'media_id' from an upload or an https 'link'".into()),
    }
}

fn top(h: &Option<Top>, files: bool) -> Result<(), String> {
    let Some(h) = h else { return Ok(()) };
    match (&h.text, h.media) {
        (Some(t), None) if h.media_id.is_none() && h.link.is_none() => length("the header", t, 60),
        (None, Some(MediaKind::Image | MediaKind::Video | MediaKind::Document)) if files => file(&h.media_id, &h.link),
        _ if files => Err("a header is either text, or an image, video or document".into()),
        _ => Err("a list's header is text".into()),
    }
}

/// Meta's limits, checked here so that the sender hears of it at once.
pub(crate) fn check(o: &Outgoing) -> Result<String, String> {
    let foot = |f: &Option<String>| f.as_ref().map_or(Ok(()), |f| length("the footer", f, 60));
    match o {
        Outgoing::Text { body } => {
            length("a message", body, MAX_TEXT * MAX_PARTS)?;
            Ok(body.clone())
        }
        Outgoing::Template { .. } => Ok(String::new()),
        Outgoing::Media {
            media_id,
            link,
            caption,
            ..
        } => {
            file(media_id, link)?;
            if let Some(c) = caption {
                length("the caption", c, 1024)?;
            }
            Ok(caption.clone().unwrap_or_default())
        }
        Outgoing::Buttons {
            body,
            buttons,
            header,
            footer,
        } => {
            length("a message with buttons", body, 1024)?;
            top(header, true)?;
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
            header,
            footer,
        } => {
            length("a message with a list", body, 4096)?;
            top(header, false)?;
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
        Outgoing::Link {
            body,
            button,
            url,
            header,
            footer,
        } => {
            length("a message with a link", body, 1024)?;
            top(header, true)?;
            foot(footer)?;
            length("the button", button, 20)?;
            if reqwest::Url::parse(url).map_or(true, |u| !["https", "http"].contains(&u.scheme())) {
                return Err("the button's address must be a web address".into());
            }
            Ok(format!("{body}\n{url}"))
        }
        Outgoing::Location {
            latitude,
            longitude,
            name,
            address,
        } => {
            if !(-90.0..=90.0).contains(latitude) || !(-180.0..=180.0).contains(longitude) {
                return Err("there is no such place: latitude is -90 to 90 and longitude -180 to 180".into());
            }
            if address.is_some() && name.is_none() {
                return Err("an address is only shown together with a name".into());
            }
            for (what, given) in [("the place's name", name), ("the address", address)] {
                if let Some(given) = given {
                    length(what, given, 1000)?;
                }
            }
            Ok([name.as_deref(), address.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(", "))
        }
        Outgoing::AskLocation { body } => {
            length("the question", body, 1024)?;
            Ok(body.clone())
        }
        Outgoing::Contacts { contacts } => {
            if !(1..=10).contains(&contacts.len()) {
                return Err("there can be one to ten contacts".into());
            }
            for c in contacts {
                length("a contact's name", &c.name, 200)?;
                if c.phone.is_none() && c.email.is_none() {
                    return Err(format!("'{}' has neither a phone number nor an email address", c.name));
                }
                if c.phone.as_ref().is_some_and(|p| super::phone(p, None).is_none()) {
                    return Err(format!("the phone number of '{}' needs its country code", c.name));
                }
            }
            Ok(contacts.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", "))
        }
        Outgoing::Reaction { emoji, .. } if emoji.chars().count() > 10 => Err("a reaction is one emoji".into()),
        Outgoing::Reaction { emoji, .. } => Ok(emoji.clone()),
    }
}

/// `Err`: it may not go. `Ok(Some)`: nobody can say right now, and why.
type May = Result<Option<String>>;

/// Whether this may go to this person now. Asked when it is written and
/// again when it is sent, since either can change in between.
async fn allowed(
    pool: &PgPool,
    hub: Option<&Hub>,
    tenant: Uuid,
    c: &Conversation,
    o: &Outgoing,
    now: DateTime<Utc>,
    // When it is to go.
    then: DateTime<Utc>,
) -> May {
    let mut marketing = false;
    if let Outgoing::Template { filled } = o {
        let (t, ..) = wa_templates::check_filled(pool, tenant, filled).await?;
        marketing = t.category == "MARKETING";
    } else if !c.window_open(then) {
        if c.channel != "whatsapp" {
            return Err(Error::Conflict(
                "too much time has passed since they last wrote; this channel does not allow an answer any more".into(),
            ));
        }
        return Err(Error::Conflict(
            match c.window_open(now) {
                true => "by then more than 24 hours will have passed since they last wrote; only an approved template can be sent",
                false => "more than 24 hours have passed since they last wrote; only an approved template can be sent",
            }
            .into(),
        ));
    }
    // An employee is asked for no consent: they wrote to their own company.
    if c.party == "employee" {
        return Ok(None);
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
            false => Ok(None),
        };
    };
    let mut db = pool.acquire().await?;
    let purpose = if marketing { "marketing" } else { "transactional" };
    let local = consent::check(&mut db, tenant, customer, &c.channel, purpose, None, now).await?;
    drop(db);
    let refused = |why: &Value| Err(Error::Conflict(format!("this customer may not be written to: {why}")));
    match (local, hub) {
        (Local::Blocked(why), _) => refused(&why),
        (Local::Hold(why), _) => Ok(Some(format!("consent is not certain yet: {why}"))),
        // It may know of a restriction, so it is asked for every message.
        (_, Some(hub)) => match hub.decide(tenant, customer, &c.channel, purpose).await {
            Ok(Some(d)) if d.allowed => Ok(None),
            Ok(Some(d)) => refused(&d.reasons),
            Ok(None) => Ok(Some("PyCustomerHub gave no decision".into())),
            Err(e) => {
                tracing::warn!(error = format!("{e:#}"), "no decision about a reply");
                Ok(Some("PyCustomerHub cannot be asked whether this is allowed".into()))
            }
        },
        (Local::Allowed, None) => Ok(None),
        (Local::NoOpinion, None) => Err(Error::Conflict(
            "no marketing permission for WhatsApp is recorded for this customer".into(),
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
        if request_key.is_some_and(|k| k.is_empty() || k.len() > 200) {
            return Err(Error::Invalid("Idempotency-Key has 1 to 200 characters".into()));
        }
        check(&r.content).map_err(Error::Invalid)?;
        // A text that is too long is cut, wherever it goes.
        let most = match &r.content {
            Outgoing::Text { body } if body.chars().count() > 900 => {
                let c = conversations::get(self.pool(), tenant, conversation).await?;
                channels::longest(&c.channel).unwrap_or(MAX_TEXT)
            }
            _ => MAX_TEXT,
        };
        let long = match &r.content {
            Outgoing::Text { body } => parts(body, most),
            _ => vec![],
        };
        if long.len() < 2 {
            return self.reply_one(tx, tenant, conversation, r, request_key, actor).await;
        }
        let mut first = None;
        for (i, body) in long.into_iter().enumerate() {
            let part = NewReply {
                content: Outgoing::Text { body },
                reply_to: r.reply_to.filter(|_| i == 0),
                send_at: r.send_at,
            };
            let key = request_key.map(|k| if i == 0 { k.to_string() } else { format!("{k}#{i}") });
            let e = self
                .reply_one(tx, tenant, conversation, &part, key.as_deref(), actor)
                .await?;
            first.get_or_insert(e);
        }
        first.ok_or_else(|| Error::Invalid("the message is empty".into()))
    }

    async fn reply_one(
        &self,
        tx: &mut Tx<'_>,
        tenant: Uuid,
        conversation: Uuid,
        r: &NewReply,
        request_key: Option<&str>,
        actor: &str,
    ) -> Result<Entry> {
        let (pool, now) = (self.pool(), self.now());
        let later = r.send_at.filter(|t| *t > now);
        if later.is_some_and(|t| t > now + Duration::days(MAX_AHEAD_DAYS)) {
            return Err(Error::Invalid(format!(
                "a message can be scheduled at most {MAX_AHEAD_DAYS} days ahead"
            )));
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
        match c.channel.as_str() {
            "whatsapp" => accounts::need_at(pool, tenant, Some(&c.phone_number_id))
                .await
                .map(|_| ())?,
            _ => {
                channels::fits(&c.channel, &r.content)?;
                if channels::of(pool, &c, tenant).await?.is_none() {
                    return Err(Error::Conflict("this channel is no longer connected".into()));
                }
            }
        }
        if let Some(why) = usage::full(pool, tenant, "messages", now).await? {
            return Err(Error::Conflict(why));
        }
        let mut content = r.content.clone();
        let mut body = check(&content).map_err(Error::Invalid)?;
        if let Some(why) = allowed(
            pool,
            self.hub.as_deref(),
            tenant,
            &c,
            &content,
            now,
            later.unwrap_or(now),
        )
        .await?
        {
            return Err(Error::Conflict(format!("{why}; try again in a moment")));
        }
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
                status, next_attempt_at, created_at, scheduled_for) VALUES ($1,$2,$3,'out',$4,$5,$6,$7,$8,'queued',COALESCE($10,$9),$9,$10)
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
        .bind(later)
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
        let detail = json!({"message_id": entry.id, "kind": entry.kind, "send_at": later});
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

    /// Takes back what has not gone yet.
    pub async fn cancel(&self, tenant: Uuid, conversation: Uuid, message: Uuid, actor: &str) -> Result<Entry> {
        let mut tx = self.pool().begin().await?;
        let taken: Option<Entry> = sqlx::query_as(&format!(
            "UPDATE conversation_messages SET status='cancelled', lease_until=NULL, next_attempt_at=NULL
             WHERE tenant_id=$1 AND conversation_id=$2 AND id=$3 AND status='queued' RETURNING {ENTRY}"
        ))
        .bind(tenant)
        .bind(conversation)
        .bind(message)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(taken) = taken else {
            let there: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM conversation_messages WHERE tenant_id=$1 AND conversation_id=$2 AND id=$3)",
            )
            .bind(tenant)
            .bind(conversation)
            .bind(message)
            .fetch_one(&mut *tx)
            .await?;
            return Err(match there {
                true => Error::Conflict("it is no longer waiting, so it cannot be cancelled".into()),
                false => Error::NotFound("message"),
            });
        };
        let detail = json!({"message_id": message});
        audit(
            &mut tx,
            self.now(),
            tenant,
            actor,
            "conversation.cancel_reply",
            &conversation.to_string(),
            detail,
        )
        .await?;
        tx.commit().await?;
        Ok(taken)
    }

    pub async fn upload(
        &self,
        tenant: Uuid,
        number: Option<&str>,
        mime: &str,
        filename: &str,
        bytes: axum::body::Bytes,
    ) -> Result<Value> {
        let account = accounts::need_at(self.pool(), tenant, number).await?;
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
                accounts::note(self.pool(), &account, &f, self.now()).await?;
                Err(Error::Conflict(format!("Meta did not take the file: {f}")))
            }
        }
    }

    /// The file of a message, fetched from Meta when somebody opens it, unless
    /// a copy was kept (see `files`).
    pub async fn file(&self, tenant: Uuid, conversation: Uuid, message: Uuid) -> Result<(Media, String)> {
        let c = conversations::get(self.pool(), tenant, conversation).await?;
        let account = accounts::need_at(self.pool(), tenant, Some(&c.phone_number_id)).await?;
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
        let kept = self.kept(message).await?;
        let name = content["data"]["filename"]
            .as_str()
            .or_else(|| content["filename"].as_str());
        let media = match kept {
            Some(m) => m,
            None => {
                let found = self.provider.download(&account, id).await;
                found.map_err(|f| Error::Conflict(format!("the file could not be fetched: {f}")))?
            }
        };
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
                        AND e.status IN ('queued','sending') AND e.seq < m.seq
                        AND (e.scheduled_for IS NULL OR e.scheduled_for <= $1))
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
            "SELECT tenant_id, conversation_id, content, GREATEST(created_at, scheduled_for), attempts FROM conversation_messages WHERE id=$1 AND status='queued'",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        let Some((tenant, conversation, content, written, attempts)) = row else {
            return Ok(());
        };
        let c = conversations::get(pool, tenant, conversation).await?;
        let elsewhere = match c.channel.as_str() {
            "whatsapp" => None,
            _ => match channels::of(pool, &c, tenant).await? {
                Some(a) => Some(a),
                None => return self.failed(id, "this channel is no longer connected").await,
            },
        };
        let number = match &elsewhere {
            Some(_) => None,
            None => match accounts::at(pool, tenant, Some(&c.phone_number_id)).await? {
                Some(a) => Some(a),
                None => return self.failed(id, "this number is no longer set up").await,
            },
        };
        let (issue, held_until) = match (&elsewhere, &number) {
            (Some(a), _) => (a.issue.clone(), a.held_until),
            (_, Some(a)) => (a.issue.clone(), a.held_until),
            _ => (None, None),
        };
        let lifetime = crate::quality::settings(pool, tenant).await?.message_lifetime_hours;
        if now - written > Duration::hours(lifetime as i64) {
            let why = issue.unwrap_or_else(|| "it was not taken".into());
            return self.failed(id, &format!("too old to send: {why}")).await;
        }
        if let Some(until) = held_until.filter(|t| *t > now) {
            return self.again(id, "queued", issue.as_deref(), until - now).await;
        }
        let about = content["reply_to"].as_str().and_then(|s| Uuid::parse_str(s).ok());
        let Ok(content) = serde_json::from_value::<Outgoing>(content) else {
            return self.failed(id, "the stored message is unreadable").await;
        };
        match allowed(pool, self.hub.as_deref(), tenant, &c, &content, now, now).await {
            Err(Error::Db(e)) => return Err(e.into()),
            Err(e) => return self.failed(id, &e.to_string()).await,
            Ok(Some(why)) => return self.again(id, "queued", Some(&why), Duration::seconds(30)).await,
            Ok(None) => {}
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
        let wait = match (&elsewhere, &number) {
            (Some(a), _) => self.channel_pace(a).await?,
            (_, Some(a)) => gate::pace(pool, a, now).await?,
            _ => None,
        };
        if let Some(wait) = wait {
            return self.again(id, "queued", None, wait).await;
        }
        // A restriction set while this was prepared still stops it: both take
        // the customer's lock.
        if !self.reserve(id, tenant, c.customer_id.as_deref()).await? {
            return Ok(());
        }
        let who = c.who();
        let failure = match (&elsewhere, &number) {
            (Some(a), _) => match self.channel_send(a, conversation, &content, about.as_deref()).await {
                Ok(provider_id) => return self.sent(id, &provider_id).await,
                Err(f) => f,
            },
            (None, Some(account)) => {
                let parcel = Parcel {
                    to: &who,
                    content: &content,
                    about: about.as_deref(),
                    reference: id,
                };
                match self.provider.send(account, parcel).await {
                    Ok(a) => {
                        self.sent(id, &a.provider_id).await?;
                        return accounts::works(pool, account).await;
                    }
                    Err(f) => {
                        self.learn(account, &who, &f).await?;
                        f
                    }
                }
            }
            (None, None) => return Ok(()),
        };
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
    fn long_texts_are_cut_between_words() {
        assert_eq!(parts("short", MAX_TEXT), ["short"]);
        let long = format!("{}\n\n{}", "one two. ".repeat(400), "drei ä ".repeat(700));
        let cut = parts(&long, MAX_TEXT);
        assert_eq!(cut.len(), 3);
        assert!(cut.iter().all(|p| p.chars().count() <= MAX_TEXT && !p.is_empty()));
        assert!(cut[0].ends_with("two."));
        assert_eq!(
            cut.join(" ").split_whitespace().collect::<Vec<_>>(),
            long.split_whitespace().collect::<Vec<_>>()
        );
        // Nothing to cut at.
        assert_eq!(parts(&"ü".repeat(MAX_TEXT + 1), MAX_TEXT).len(), 2);
    }

    #[test]
    fn metas_limits() {
        let c = |v: Value| check(&serde_json::from_value(v).unwrap());
        assert!(c(json!({"type": "text", "body": "hi"})).is_ok());
        assert!(c(json!({"type": "text", "body": " "})).is_err());
        assert!(c(json!({"type": "text", "body": "x".repeat(4097)})).is_ok());
        assert!(c(json!({"type": "text", "body": "x".repeat(40_961)})).is_err());
        assert!(c(json!({"type": "location", "latitude": 91, "longitude": 0})).is_err());
        assert!(c(json!({"type": "location", "latitude": 52.5, "longitude": 13.4, "name": "Shop"})).is_ok());
        assert!(c(json!({"type": "link", "body": "Look", "button": "Open", "url": "javascript:alert(1)"})).is_err());
        assert!(c(json!({"type": "link", "body": "Look", "button": "Open", "url": "https://shop.example"})).is_ok());
        assert!(c(json!({"type": "contacts", "contacts": [{"name": "Bo", "phone": "0170 1"}]})).is_err());
        let list = |h: Value| {
            c(json!({"type": "list", "body": "?", "button": "Open", "rows": [{"id": "1", "title": "x"}], "header": h}))
        };
        assert!(list(json!({"text": "Teas"})).is_ok());
        assert!(list(json!({"media": "image", "link": "https://x.example/a.png"})).is_err());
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
