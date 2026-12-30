//! What must hold just before a journey's WhatsApp message goes, on top of
//! consent, quiet hours and contact limits, which the outbox has checked.

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::accounts::{self, Account};
use super::{wa_templates, Contact};
use crate::limits;
use crate::outbox::Message;
use crate::Result;

pub enum Verdict {
    Go,
    /// It must not be sent.
    Suppress(Value),
    /// It cannot be sent.
    Fail(Value),
    /// Not now. Whoever waits too long expires, like any message.
    Wait(Value, Duration),
}

/// Counting everyone written to today gets slow beyond this; for numbers
/// allowed more, Meta's own refusal does the job.
const COUNTED_LIMIT: i32 = 10_000;

/// Who the message goes to: the number in the profile, or whom we already
/// have a conversation with.
pub async fn contact(pool: &PgPool, account: &Account, customer: &str, profile: &Value) -> Result<Option<Contact>> {
    if let Some(phone) = account.phone_of(profile) {
        return Ok(Some(Contact {
            phone: Some(phone),
            user_id: None,
        }));
    }
    let known: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT contact, contact_user_id FROM conversations WHERE tenant_id=$1 AND customer_id=$2 AND phone_number_id=$3
         ORDER BY last_message_at DESC LIMIT 1",
    )
    .bind(account.tenant_id)
    .bind(customer)
    .bind(&account.phone_number_id)
    .fetch_optional(pool)
    .await?;
    Ok(known.map(|(phone, user_id)| Contact { phone, user_id }))
}

/// The number a journey's message goes from: the one its template names, else
/// the main one.
pub async fn sender(pool: &PgPool, m: &Message) -> Result<Option<Account>> {
    let named = m
        .content
        .as_ref()
        .and_then(|c| c.whatsapp.as_ref())
        .and_then(|f| f.number.as_deref());
    accounts::at(pool, m.tenant_id, named).await
}

/// Whether they stopped marketing and have not agreed again since.
pub async fn stopped(pool: &PgPool, tenant: Uuid, who: &Contact, customer: Option<&str>) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM conversations c WHERE c.tenant_id=$1 AND (c.contact=$2 OR c.contact_user_id=$3 OR c.customer_id=$4)
            AND c.marketing_stopped_at IS NOT NULL AND NOT EXISTS (SELECT 1 FROM channel_permissions p WHERE p.tenant_id=$1
                AND p.customer_id=$4 AND p.channel='whatsapp' AND p.allowed AND p.decided_at > c.marketing_stopped_at))",
    )
    .bind(tenant)
    .bind(&who.phone)
    .bind(&who.user_id)
    .bind(customer)
    .fetch_one(pool)
    .await?)
}

/// How long before the 24 hours end an answer in free text has to go, so that
/// it is not stuck behind others.
const WINDOW_MARGIN_MINUTES: i64 = 10;

/// Until when this template may be sent to this customer, if it is free text
/// and they wrote lately.
pub async fn free_text_until(
    pool: &PgPool,
    tenant: Uuid,
    customer: &str,
    template: &str,
) -> Result<Option<DateTime<Utc>>> {
    let end: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT max(c.window_until) FROM conversations c JOIN whatsapp_accounts a ON a.tenant_id=c.tenant_id AND a.phone_number_id=c.phone_number_id
         WHERE c.tenant_id=$1 AND c.customer_id=$2 AND (SELECT t.whatsapp IS NULL FROM templates t WHERE t.tenant_id=$1 AND t.key=$3
            ORDER BY t.version DESC LIMIT 1)",
    )
    .bind(tenant)
    .bind(customer)
    .bind(template)
    .fetch_one(pool)
    .await?;
    Ok(end.map(|t| t - Duration::minutes(WINDOW_MARGIN_MINUTES)))
}

pub async fn check(pool: &PgPool, m: &Message, now: DateTime<Utc>) -> Result<Verdict> {
    let campaign: Option<(bool, bool, Uuid)> = sqlx::query_as(
        "SELECT c.cancelled_at IS NOT NULL, c.paused_at IS NOT NULL, c.id FROM executions e JOIN campaigns c ON c.journey_id=e.journey_id
         WHERE e.id=$1",
    )
    .bind(m.execution_id)
    .fetch_optional(pool)
    .await?;
    // Queued at the very moment it was cancelled.
    if campaign.as_ref().is_some_and(|c| c.0) {
        return Ok(Verdict::Suppress(json!({"reason": "campaign_cancelled"})));
    }
    if campaign.as_ref().is_some_and(|c| c.1) {
        // A pause may last over a weekend. Its messages wait with it, and have
        // a day left once it goes on.
        sqlx::query("UPDATE outbox_messages SET expires_at=GREATEST(expires_at, $2) WHERE id=$1")
            .bind(m.id)
            .bind(now + Duration::hours(24))
            .execute(pool)
            .await?;
        return Ok(Verdict::Wait(
            json!({"reason": "campaign_paused"}),
            Duration::minutes(1),
        ));
    }
    // Without a number of its own, the tenant's messages go to the delivery
    // address, whose owner knows its rules.
    let Some(account) = sender(pool, m).await? else {
        return Ok(match accounts::exists(pool, m.tenant_id).await? {
            true => Verdict::Fail(json!({"reason": "number_not_set_up"})),
            false => Verdict::Go,
        });
    };
    if let Some(until) = account.held_until.filter(|t| *t > now) {
        let detail = json!({"reason": "whatsapp_on_hold", "error": account.issue, "until": until});
        return Ok(Verdict::Wait(detail, until - now));
    }
    let Some(who) = contact(pool, &account, &m.customer_id, &m.profile).await? else {
        return Ok(Verdict::Fail(json!({"reason": "no_phone_number"})));
    };
    if m.purpose == "marketing" && stopped(pool, m.tenant_id, &who, Some(&m.customer_id)).await? {
        return Ok(Verdict::Suppress(json!({"reason": "marketing_stopped"})));
    }
    let known: Option<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "SELECT id, window_until FROM conversations WHERE tenant_id=$1 AND phone_number_id=$2
            AND (contact=$3 OR contact_user_id=$4 OR customer_id=$5) ORDER BY window_until DESC NULLS LAST LIMIT 1",
    )
    .bind(m.tenant_id)
    .bind(&account.phone_number_id)
    .bind(&who.phone)
    .bind(&who.user_id)
    .bind(&m.customer_id)
    .fetch_optional(pool)
    .await?;
    let window = known.and_then(|k| k.1).is_some_and(|t| t > now);
    if let Some(until) = account.restricted_until.filter(|t| *t > now && !window) {
        let detail = json!({"reason": "whatsapp_restricted", "error": account.issue, "until": until});
        return Ok(Verdict::Wait(detail, (until - now).min(Duration::hours(6))));
    }
    match m.content.as_ref().and_then(|c| c.whatsapp.as_ref()) {
        None if !window => {
            return Ok(Verdict::Suppress(json!({"reason": "outside_service_window",
                "error": "free text is only allowed within 24 hours of the customer's last message; use an approved template"})));
        }
        None => {}
        Some(f) => {
            let Some(t) = wa_templates::one(pool, m.tenant_id, &f.name, &f.language).await? else {
                return Ok(Verdict::Fail(
                    json!({"reason": "template_not_at_meta", "name": f.name, "language": f.language}),
                ));
            };
            if t.status != "APPROVED" {
                let detail = json!({"reason": "template_not_approved", "name": f.name, "status": t.status});
                return Ok(Verdict::Wait(detail, Duration::minutes(15)));
            }
            // Meta may have changed the category since the journey was published.
            if t.category == "MARKETING" && m.purpose != "marketing" {
                return Ok(Verdict::Fail(json!({"reason": "marketing_template", "name": f.name,
                    "error": "Meta counts this template as marketing, so the step's purpose must be marketing"})));
            }
        }
    }
    if let Some((_, _, campaign)) = campaign {
        if !first_for(pool, campaign, &who, m.id).await? {
            return Ok(Verdict::Suppress(json!({"reason": "same_number"})));
        }
        if let Some(wait) = super::watch::room(pool, campaign, &account, m, now).await? {
            return Ok(wait);
        }
    }
    if let Some(limit) = account.daily_limit.filter(|l| *l <= COUNTED_LIMIT && !window) {
        let (others, already): (i64, bool) = sqlx::query_as(
            "SELECT count(DISTINCT conversation_id) FILTER (WHERE conversation_id IS DISTINCT FROM $3),
                COALESCE(bool_or(conversation_id = $3), false)
             FROM conversation_messages WHERE tenant_id=$1 AND direction='out' AND sent_at > $2 AND kind='template'",
        )
        .bind(m.tenant_id)
        .bind(now - Duration::hours(24))
        .bind(known.map(|k| k.0))
        .fetch_one(pool)
        .await?;
        if !already && others >= limit as i64 {
            let detail = json!({"reason": "daily_limit", "limit": limit});
            return Ok(Verdict::Wait(detail, Duration::minutes(30)));
        }
    }
    // Last, so that only messages about to go use up the allowance.
    Ok(match pace(pool, &account, now).await? {
        Some(wait) => Verdict::Wait(json!({"reason": "rate_limit"}), wait),
        None => Verdict::Go,
    })
}

/// Whether this is the campaign's one message to that number. A place whose
/// message will never go is free again.
async fn first_for(pool: &PgPool, campaign: Uuid, who: &Contact, message: Uuid) -> Result<bool> {
    let Some(contact) = who.phone.as_ref().or(who.user_id.as_ref()) else {
        return Ok(true);
    };
    let mine = sqlx::query(
        "INSERT INTO campaign_recipients VALUES ($1,$2,$3) ON CONFLICT (campaign_id, contact) DO UPDATE SET message_id=$3
         WHERE campaign_recipients.message_id=$3 OR EXISTS (SELECT 1 FROM outbox_messages o
            WHERE o.id=campaign_recipients.message_id AND o.status IN ('suppressed','cancelled','expired'))",
    )
    .bind(campaign)
    .bind(Sha256::digest(format!("{campaign}:{contact}")).to_vec())
    .bind(message)
    .execute(pool)
    .await?;
    Ok(mine.rows_affected() > 0)
}

/// Journeys and replies share one allowance per number.
pub async fn pace(pool: &PgPool, account: &Account, now: DateTime<Utc>) -> Result<Option<Duration>> {
    let key = format!("whatsapp:{}", account.phone_number_id);
    limits::take(pool, &key, account.config.messages_per_minute, now).await
}
