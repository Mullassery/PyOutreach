//! The only way a message leaves PyOutreach. Every message passes the same
//! gate immediately before sending: restrictions and PyConsent records held
//! here, then PyCustomerHub's decision, then contact limits under the
//! per-customer lock. The strictest answer wins, and no step can go around it.
//!
//! A message is marked `sending` before the network call. If the worker dies
//! or the provider's answer is lost, whether it was delivered is unknown: it
//! is resent only when the transport deduplicates, and otherwise reported as
//! `unknown`, never as sent.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::channels::gate::Verdict;
use crate::clock::Clock;
use crate::consent::{self, Local};
use crate::intake::lock_customer;
use crate::quality::settings;
use crate::runner::{ProfileSource, Scope};
use crate::studio::render;
use crate::templates::{self, Data, Rendered};
use crate::{Result, Tx};

const LEASE_SECONDS: i64 = 60;
/// Sends that got no answer before it is given up as `unknown`. Those that
/// were certainly not accepted go on until the message is too old to send.
pub(crate) const MAX_UNANSWERED: i32 = 6;
const LONGEST_RETRY_SECONDS: i64 = 600;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Message {
    /// Stable across retries; transports use it as the idempotency key.
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub customer_id: String,
    pub execution_id: Uuid,
    pub node_id: String,
    pub channel: String,
    pub purpose: String,
    pub template: String,
    pub template_version: Option<i32>,
    /// What the customer will see.
    #[sqlx(skip)]
    pub content: Option<Rendered>,
    /// What the message is about, for the customer's preferences.
    #[serde(skip)]
    pub topic: Option<String>,
    /// Which variant and language of a studio email the customer got.
    #[sqlx(skip)]
    pub variant: Option<String>,
    #[sqlx(skip)]
    pub language: Option<String>,
    #[serde(skip)]
    pub context: Value,
    /// Fetched just before sending and never stored.
    #[serde(skip)]
    #[sqlx(skip)]
    pub profile: Value,
    #[serde(skip)]
    pub(crate) attempts: i32,
    #[serde(skip)]
    may_have_arrived: bool,
    #[serde(skip)]
    lease_token: Uuid,
    #[serde(skip)]
    pub(crate) expires_at: DateTime<Utc>,
}

impl Message {
    /// A test email, which goes straight to the provider and nowhere else.
    pub fn test(tenant: Uuid, to: Value, content: Rendered) -> Message {
        Message {
            id: Uuid::new_v4(),
            tenant_id: tenant,
            customer_id: "test".into(),
            execution_id: Uuid::nil(),
            node_id: "test".into(),
            channel: "email".into(),
            purpose: "transactional".into(),
            template: "test".into(),
            template_version: None,
            content: Some(content),
            topic: None,
            variant: None,
            language: None,
            context: Value::Null,
            profile: to,
            attempts: 0,
            may_have_arrived: false,
            lease_token: Uuid::nil(),
            expires_at: DateTime::<Utc>::MAX_UTC,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub allowed: bool,
    /// PyCustomerHub's structured reasons, kept for the operator.
    pub reasons: Value,
}

#[async_trait]
pub trait ConsentSource: Send + Sync {
    /// An error means "could not find out", and the message is then held.
    /// `None` means this source is not set up.
    async fn decide(
        &self,
        tenant: Uuid,
        customer: &str,
        channel: &str,
        purpose: &str,
    ) -> anyhow::Result<Option<Decision>>;
}

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    /// The provider refused this message; retrying will not help.
    #[error("rejected: {0}")]
    Rejected(String),
    /// Certainly not accepted, e.g. connection refused or rate limited.
    #[error("not accepted: {0}")]
    NotAccepted(String),
    /// It may or may not have been accepted, e.g. a timeout.
    #[error("no answer: {0}")]
    NoAnswer(String),
}

#[async_trait]
pub trait ChannelSender: Send + Sync {
    async fn send(&self, message: &Message) -> Result<Option<String>, SendError>;
    /// Whether sending this message's id twice, on the route it takes now,
    /// delivers it only once.
    async fn deduplicates(&self, tenant: Uuid, channel: &str) -> crate::Result<bool>;
}

enum RenderError {
    Retry(String),
    Failed(Value),
}

#[derive(Clone)]
pub struct Outbox {
    pub pool: PgPool,
    pub clock: Clock,
    pub profiles: Arc<dyn ProfileSource>,
    pub consent: Arc<dyn ConsentSource>,
    pub scope: Scope,
    pub sender: Arc<dyn ChannelSender>,
}

impl Outbox {
    pub async fn deliver_due(&self, limit: i64) -> Result<usize> {
        self.recover().await?;
        let now = self.clock.now();
        let messages: Vec<Message> = sqlx::query_as(
            "UPDATE outbox_messages SET lease_token=gen_random_uuid(), lease_until=$2
             WHERE id IN (SELECT id FROM outbox_messages o WHERE status='queued' AND next_attempt_at <= $1
                AND (lease_until IS NULL OR lease_until < $1)
                AND sandbox = ($4::uuid IS NOT NULL) AND ($4::uuid IS NULL OR tenant_id = $4)
                -- In order per journey run and channel: a later message never overtakes.
                AND NOT EXISTS (SELECT 1 FROM outbox_messages b WHERE b.execution_id=o.execution_id AND b.channel=o.channel
                    AND b.step_no < o.step_no AND b.status IN ('queued','sending'))
                ORDER BY next_attempt_at LIMIT $3 FOR UPDATE SKIP LOCKED)
             RETURNING id, tenant_id, customer_id, execution_id, node_id, channel, purpose, template, template_version, topic, context, attempts, may_have_arrived, lease_token, expires_at",
        )
        .bind(now)
        .bind(now + Duration::seconds(LEASE_SECONDS))
        .bind(limit)
        .bind(self.scope.sandbox())
        .fetch_all(&self.pool)
        .await?;
        let n = messages.len();
        let tasks: Vec<_> = messages
            .into_iter()
            .map(|m| {
                let outbox = self.clone();
                let span = crate::telemetry::work("send a message", m.id);
                let send = async move {
                    let id = m.id;
                    if let Err(e) = outbox.deliver(m).await {
                        tracing::error!(message = %id, error = %e, "delivery bookkeeping failed");
                    }
                };
                tokio::spawn(send.instrument(span))
            })
            .collect();
        for t in tasks {
            if let Err(e) = t.await {
                tracing::error!(error = %e, "delivery task crashed");
            }
        }
        Ok(n)
    }

    /// Messages whose worker vanished after `sending` was recorded.
    async fn recover(&self) -> Result<()> {
        let now = self.clock.now();
        for sql in [
            "UPDATE outbox_messages SET status='queued', lease_token=NULL, lease_until=NULL, next_attempt_at=$1, may_have_arrived=true
             WHERE repeatable",
            "UPDATE outbox_messages SET status='unknown', lease_token=NULL, lease_until=NULL, finished_at=$1,
                detail='{\"reason\":\"interrupted_while_sending\"}' WHERE NOT repeatable",
        ] {
            sqlx::query(&format!(
                "{sql} AND status='sending' AND lease_until < $1
                 AND sandbox = ($2::uuid IS NOT NULL) AND ($2::uuid IS NULL OR tenant_id = $2)"
            ))
            .bind(now)
            .bind(self.scope.sandbox())
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    async fn deliver(&self, mut m: Message) -> Result<()> {
        if self.clock.now() >= m.expires_at {
            let last: Option<Value> = sqlx::query_scalar("SELECT detail FROM outbox_messages WHERE id=$1")
                .bind(m.id)
                .fetch_optional(&self.pool)
                .await?
                .flatten();
            let mut detail = json!({"reason": "too_old_to_send"});
            if let Some(last) = last {
                detail["waiting_for"] = last["reason"].clone();
                detail["error"] = last["error"].clone();
            }
            // Never reported as not sent when nobody knows.
            let status = if m.may_have_arrived { "unknown" } else { "expired" };
            return self.finish(&m, status, detail, None).await;
        }
        let local = self.local_consent(&mut *self.pool.acquire().await?, &m).await?;
        let asked = match &local {
            Local::Blocked(why) => Ok(Some(Decision {
                allowed: false,
                reasons: why.clone(),
            })),
            Local::Hold(why) => Err(anyhow::anyhow!("{why}")),
            _ => {
                self.consent
                    .decide(m.tenant_id, &m.customer_id, &m.channel, &m.purpose)
                    .await
            }
        };
        let decision = match asked {
            Ok(None) if local == Local::NoOpinion => Err(anyhow::anyhow!(
                "no marketing permission is recorded for this channel (PATCH /v1/customers/:id)"
            )),
            other => other,
        };
        match decision {
            Err(e) => {
                let detail = json!({"reason": "consent_unavailable", "error": format!("{e:#}")});
                return self.requeue(&m, detail, Duration::seconds(60)).await;
            }
            Ok(Some(d)) if !d.allowed => {
                return self
                    .finish(
                        &m,
                        "suppressed",
                        json!({"reason": "consent", "detail": d.reasons}),
                        None,
                    )
                    .await
            }
            Ok(_) => {}
        }
        if m.purpose == "marketing" {
            if let Some(until) = self.quiet_until(&m).await? {
                let detail = json!({"reason": "quiet_hours", "until": until});
                return self.requeue(&m, detail, until - self.clock.now()).await;
            }
        }
        match self.render(&m).await? {
            Ok((content, profile, choice)) => {
                m.content = Some(content);
                m.profile = profile;
                (m.variant, m.language) = choice.map_or((None, None), |(v, l)| (Some(v), Some(l)));
            }
            Err(RenderError::Retry(e)) => {
                let detail = json!({"reason": "profile_unavailable", "error": e});
                return self.requeue(&m, detail, Duration::seconds(60)).await;
            }
            Err(RenderError::Failed(detail)) => return self.finish(&m, "failed", detail, None).await,
        }
        if m.channel == "email" {
            if let Some(why) = crate::feedback::suppressed(&self.pool, &m).await? {
                return self.finish(&m, "suppressed", why, None).await;
            }
        }
        if m.channel == "whatsapp" {
            match crate::channels::gate::check(&self.pool, &m, self.clock.now()).await? {
                Verdict::Go => {}
                Verdict::Suppress(why) => return self.finish(&m, "suppressed", why, None).await,
                Verdict::Fail(why) => return self.finish(&m, "failed", why, None).await,
                Verdict::Wait(why, wait) => return self.requeue(&m, why, wait).await,
            }
        }
        if self.scope.sandbox().is_none() {
            if let Some(why) =
                crate::connect::usage::full(&self.pool, m.tenant_id, "messages", self.clock.now()).await?
            {
                let detail = json!({"reason": "monthly_limit", "error": why});
                return self.requeue(&m, detail, Duration::hours(1)).await;
            }
        }
        let Some(repeatable) = self.reserve(&m).await? else {
            return Ok(());
        };
        match self.sender.send(&m).await {
            Ok(reference) => self.finish(&m, "sent", json!({}), reference).await,
            Err(SendError::Rejected(e)) => {
                self.finish(&m, "failed", json!({"reason": "rejected", "error": e}), None)
                    .await
            }
            Err(SendError::NoAnswer(e)) if !repeatable => {
                self.finish(&m, "unknown", json!({"reason": "no_answer", "error": e}), None)
                    .await
            }
            Err(SendError::NoAnswer(e)) if m.attempts + 1 >= MAX_UNANSWERED => {
                self.finish(&m, "unknown", json!({"reason": "gave_up", "error": e}), None)
                    .await
            }
            Err(e) => {
                let delay = Duration::seconds((10 * (1 << m.attempts.clamp(0, 8))).min(LONGEST_RETRY_SECONDS));
                m.may_have_arrived |= matches!(e, SendError::NoAnswer(_));
                self.requeue(&m, json!({"reason": "retrying", "error": e.to_string()}), delay)
                    .await
            }
        }
    }

    async fn local_consent(&self, db: &mut PgConnection, m: &Message) -> Result<Local> {
        consent::check(
            db,
            m.tenant_id,
            &m.customer_id,
            &m.channel,
            &m.purpose,
            m.topic.as_deref(),
            self.clock.now(),
        )
        .await
    }

    /// When quiet hours end for this customer, if it is quiet there now.
    async fn quiet_until(&self, m: &Message) -> Result<Option<DateTime<Utc>>> {
        let Some(quiet) = settings(&self.pool, m.tenant_id).await?.quiet_hours else {
            return Ok(None);
        };
        let profile = match quiet.timezone_path.is_empty() {
            true => Value::Null,
            // Unknown for now: the fallback time zone decides.
            false => self
                .profiles
                .profile(m.tenant_id, &m.customer_id)
                .await
                .unwrap_or_default(),
        };
        Ok(quiet.until(&profile, self.clock.now()))
    }

    #[allow(clippy::type_complexity)]
    async fn render(&self, m: &Message) -> Result<Result<(Rendered, Value, Option<(String, String)>), RenderError>> {
        let template = match templates::get(&self.pool, m.tenant_id, &m.template, m.template_version).await {
            Ok(t) => t,
            Err(crate::Error::NotFound(_)) => {
                return Ok(Err(RenderError::Failed(json!({"reason": "template_missing"}))));
            }
            Err(e) => return Err(e),
        };
        // Email and WhatsApp also need the address or number in it.
        let profile = if ["email", "whatsapp"].contains(&m.channel.as_str()) || template.needs_profile() {
            match self.profiles.profile(m.tenant_id, &m.customer_id).await {
                Ok(p) => p,
                Err(e) => return Ok(Err(RenderError::Retry(format!("{e:#}")))),
            }
        } else {
            Value::Null
        };
        let event = m.context.pointer("/event/data").unwrap_or(&Value::Null);
        let adaptive =
            crate::variants::assigned(&self.pool, m.tenant_id, &template, &m.customer_id, self.clock.now()).await?;
        let choice = template.choose_as(&m.customer_id, &profile, adaptive.as_deref());
        let place = render::Place {
            execution: Some(m.execution_id),
            step: Some(&m.node_id),
        };
        let more = render::extras(
            &self.pool,
            m.tenant_id,
            &template,
            choice,
            &m.customer_id,
            &profile,
            event,
            place,
        )
        .await?;
        let data = Data {
            customer_id: &m.customer_id,
            profile: &profile,
            event,
            vars: m.context.get("vars").unwrap_or(&Value::Null),
            more: &more,
        };
        let picked = choice.map(|c| (c.variant.clone(), c.language.clone()));
        Ok(match template.render(choice, &data) {
            Ok(content) => Ok((content, profile, picked)),
            Err(e) => Err(RenderError::Failed(json!({"reason": "cannot_render", "error": e}))),
        })
    }

    /// Checks contact limits and marks the message `sending`, atomically for
    /// this customer, so parallel journeys cannot both take the last slot.
    ///
    /// Returns whether it may be sent again if the answer is lost, or `None`
    /// when it must not be sent now.
    async fn reserve(&self, m: &Message) -> Result<Option<bool>> {
        let repeatable = self.sender.deduplicates(m.tenant_id, &m.channel).await?;
        if m.may_have_arrived && !repeatable {
            // The route changed since, and the new one could not tell.
            self.finish(m, "unknown", json!({"reason": "route_changed"}), None)
                .await?;
            return Ok(None);
        }
        let (mut tx, customer) = lock_customer(&self.pool, m.tenant_id, &m.customer_id).await?;
        let now = self.clock.now();
        let still_ours: Option<String> = sqlx::query_scalar(
            "SELECT customer_id FROM outbox_messages WHERE id=$1 AND lease_token=$2 AND status='queued' FOR UPDATE",
        )
        .bind(m.id)
        .bind(m.lease_token)
        .fetch_optional(&mut *tx)
        .await?;
        if still_ours.as_deref() != Some(m.customer_id.as_str()) || customer != m.customer_id {
            return Ok(None);
        }
        // Asked again under the lock: a withdrawal or restriction that came in
        // while this message was being prepared still stops it.
        match self.local_consent(&mut tx, m).await? {
            Local::Blocked(why) => {
                self.suppress(&mut tx, m, json!({"reason": "consent", "detail": why}))
                    .await?;
                tx.commit().await?;
                return Ok(None);
            }
            // Tried again when this worker's lease runs out.
            Local::Hold(_) => return Ok(None),
            _ => {}
        }
        // Messages that may have reached the customer count as sent.
        // Transactional ones are neither limited nor counted.
        let hit: Option<(Uuid, i32, i64)> = sqlx::query_as(
            "SELECT l.id, l.max_messages, l.window_seconds FROM contact_limits l
             WHERE l.tenant_id=$1 AND $6='marketing' AND (l.channel IS NULL OR l.channel=$3)
               AND l.max_messages <= (SELECT count(*) FROM outbox_messages o
                    WHERE o.tenant_id=$1 AND o.customer_id=$2 AND o.id<>$5 AND o.purpose='marketing'
                      AND (l.channel IS NULL OR o.channel=l.channel)
                      AND o.status IN ('sending','sent','unknown')
                      AND o.reserved_at > $4 - make_interval(secs => l.window_seconds::double precision))
             ORDER BY l.created_at LIMIT 1",
        )
        .bind(m.tenant_id)
        .bind(&customer)
        .bind(&m.channel)
        .bind(now)
        .bind(m.id)
        .bind(&m.purpose)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((limit, max, window)) = hit {
            let detail =
                json!({"reason": "contact_limit", "limit_id": limit, "max_messages": max, "window_seconds": window});
            self.suppress(&mut tx, m, detail).await?;
            tx.commit().await?;
            return Ok(None);
        }
        sqlx::query("UPDATE outbox_messages SET status='sending', reserved_at=$2, attempts=attempts+1, lease_until=$3, rendered=$4, repeatable=$5, variant=$6, language=$7 WHERE id=$1")
            .bind(m.id)
            .bind(now)
            .bind(now + Duration::seconds(LEASE_SECONDS))
            .bind(json!(m.content))
            .bind(repeatable)
            .bind(&m.variant)
            .bind(m.language.as_deref().filter(|l| !l.is_empty()))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(repeatable))
    }

    async fn suppress(&self, tx: &mut Tx<'_>, m: &Message, detail: Value) -> Result<()> {
        sqlx::query(
            "WITH m AS (UPDATE outbox_messages SET status='suppressed', detail=$2, finished_at=$3, lease_token=NULL, lease_until=NULL
                WHERE id=$1 RETURNING execution_id)
             UPDATE executions SET wake_at=$3 WHERE id IN (SELECT execution_id FROM m) AND status='waiting' AND wake_at > $3",
        )
        .bind(m.id)
        .bind(detail)
        .bind(self.clock.now())
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn finish(&self, m: &Message, status: &str, detail: Value, reference: Option<String>) -> Result<()> {
        // A push that one device took while another was still being tried has
        // reached the person, whatever stopped the rest.
        let reached = m.channel == "push" && status != "sent" && m.attempts > 0 && {
            let one = "SELECT EXISTS (SELECT 1 FROM push_deliveries WHERE message_id=$1 AND status='accepted')";
            sqlx::query_scalar::<_, bool>(one)
                .bind(m.id)
                .fetch_one(&self.pool)
                .await?
        };
        let status = if reached { "sent" } else { status };
        sqlx::query(
            "WITH m AS (UPDATE outbox_messages SET status=$3, detail=$4, provider_ref=$5, finished_at=$6, lease_token=NULL,
                lease_until=NULL WHERE id=$1 AND lease_token=$2 RETURNING execution_id)
             UPDATE executions SET wake_at=$6 WHERE id IN (SELECT execution_id FROM m) AND status='waiting' AND wake_at > $6",
        )
        .bind(m.id)
        .bind(m.lease_token)
        .bind(status)
        .bind(detail)
        .bind(reference)
        .bind(self.clock.now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn requeue(&self, m: &Message, detail: Value, delay: Duration) -> Result<()> {
        sqlx::query(
            "UPDATE outbox_messages SET status='queued', detail=$3, next_attempt_at=$4, may_have_arrived=$5, lease_token=NULL, lease_until=NULL
             WHERE id=$1 AND lease_token=$2",
        )
        .bind(m.id)
        .bind(m.lease_token)
        .bind(detail)
        .bind(self.clock.now() + delay)
        .bind(m.may_have_arrived)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
