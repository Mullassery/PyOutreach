//! Keeps a campaign from doing harm. It can start with a few people and grow
//! day by day, only while the day before went well. It stops by itself when
//! too many people want no more, against those who got nothing, and only for
//! the group it happens in; or when Meta marks its template as bad.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::accounts::Account;
use super::campaigns;
use super::gate::Verdict;
use crate::outbox::Message;
use crate::{audit, Result};

/// So many people on the first day, then more.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Daily {
    pub first: i32,
    /// How much more than the day before, if that went well.
    #[serde(default)]
    pub grow_percent: i32,
}

/// When to stop by itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Watch {
    /// More opt-outs than this, in 100 people, are too many. Those that would
    /// have come anyway, as the holdout group shows, are taken off.
    pub opt_out_percent: f64,
    /// Fewer messages than this say nothing.
    #[serde(default = "enough")]
    pub min_messages: i64,
    /// A profile field, such as `["country"]`. Then each of its values is
    /// judged, and stopped, alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by: Vec<String>,
}

fn enough() -> i64 {
    100
}

/// How many opt-outs still count as a good day, unless the campaign says.
const GOOD_DAY_PERCENT: f64 = 2.0;

pub fn check(daily: Option<&Daily>, watch: Option<&Watch>) -> Result<(), String> {
    if let Some(d) = daily {
        if !(1..=10_000_000).contains(&d.first) || !(0..=1000).contains(&d.grow_percent) {
            return Err("'daily' starts with at least 1 person and grows by 0 to 1000 percent".into());
        }
    }
    if let Some(w) = watch {
        if !(w.opt_out_percent > 0.0 && w.opt_out_percent <= 100.0) || w.min_messages < 10 || w.by.len() > 10 {
            return Err("'watch' needs an opt_out_percent of up to 100, and min_messages of at least 10".into());
        }
    }
    Ok(())
}

fn percent(part: i64, of: i64) -> f64 {
    100.0 * part as f64 / of.max(1) as f64
}

/// The group this customer is in, for a campaign that watches groups.
fn group(profile: &Value, by: &[String]) -> Option<String> {
    if by.is_empty() {
        return None;
    }
    let v = by.iter().try_fold(profile, |v, k| v.get(k));
    Some(match v {
        None | Some(Value::Null) => "(unknown)".into(),
        Some(Value::String(s)) => s.chars().take(200).collect(),
        Some(v) => v.to_string().chars().take(200).collect(),
    })
}

async fn wait(pool: &PgPool, m: &Message, why: Value, wait: Duration, now: DateTime<Utc>) -> Result<Option<Verdict>> {
    // It waits because we say so, so that does not make it too old.
    sqlx::query("UPDATE outbox_messages SET expires_at=GREATEST(expires_at, $2) WHERE id=$1")
        .bind(m.id)
        .bind(now + wait + Duration::hours(24))
        .execute(pool)
        .await?;
    Ok(Some(Verdict::Wait(why, wait)))
}

/// Whether the campaign has room for this message today. `None`: it has.
pub async fn room(
    pool: &PgPool,
    campaign: Uuid,
    account: &Account,
    m: &Message,
    now: DateTime<Utc>,
) -> Result<Option<Verdict>> {
    let request: Value = sqlx::query_scalar("SELECT request FROM campaigns WHERE id=$1")
        .bind(campaign)
        .fetch_one(pool)
        .await?;
    let daily: Option<Daily> = serde_json::from_value(request["daily"].clone()).unwrap_or_default();
    let watch: Option<Watch> = serde_json::from_value(request["watch"].clone()).unwrap_or_default();
    if daily.is_none() && watch.is_none() {
        return Ok(None);
    }
    let part = watch.as_ref().and_then(|w| group(&m.profile, &w.by));
    let mut tx = pool.begin().await?;
    // One at a time for each campaign, so that the count is exact.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 7))")
        .bind(campaign.to_string())
        .execute(&mut *tx)
        .await?;
    let began: DateTime<Utc> =
        sqlx::query_scalar("UPDATE campaigns SET began_at=COALESCE(began_at, $2) WHERE id=$1 RETURNING began_at")
            .bind(campaign)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
    let stopped: Option<String> =
        sqlx::query_scalar("SELECT reason FROM campaign_groups WHERE campaign_id=$1 AND name=$2")
            .bind(campaign)
            .bind(&part)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(why) = stopped {
        tx.commit().await?;
        let why = json!({"reason": "campaign_group_paused", "group": part, "error": why});
        return self::wait(pool, m, why, Duration::minutes(15), now).await;
    }
    let day = i32::try_from((now - began).num_days()).unwrap_or(i32::MAX);
    if let Some(d) = &daily {
        let limit = allowance(&mut tx, campaign, account, m, d, watch.as_ref(), day, now).await?;
        let others: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM campaign_recipients r JOIN outbox_messages o ON o.id=r.message_id
             WHERE r.campaign_id=$1 AND r.day=$2 AND r.message_id<>$3 AND o.status NOT IN ('suppressed','cancelled','expired','failed')",
        )
        .bind(campaign)
        .bind(day)
        .bind(m.id)
        .fetch_one(&mut *tx)
        .await?;
        if others >= i64::from(limit) {
            tx.commit().await?;
            let next = began + Duration::days(i64::from(day) + 1);
            let why = json!({"reason": "campaign_day_full", "limit": limit, "until": next});
            return self::wait(pool, m, why, next - now, now).await;
        }
    }
    sqlx::query("UPDATE campaign_recipients SET day=$3, part=$4 WHERE campaign_id=$1 AND message_id=$2")
        .bind(campaign)
        .bind(m.id)
        .bind(day)
        .bind(&part)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(None)
}

/// How many people today. Decided once a day and written down, with why.
#[allow(clippy::too_many_arguments)]
async fn allowance(
    tx: &mut crate::Tx<'_>,
    campaign: Uuid,
    account: &Account,
    m: &Message,
    d: &Daily,
    watch: Option<&Watch>,
    day: i32,
    now: DateTime<Utc>,
) -> Result<i32> {
    let last: Option<(i32, i32)> = sqlx::query_as(
        "SELECT day, allowance FROM campaign_days WHERE campaign_id=$1 AND day <= $2 ORDER BY day DESC LIMIT 1",
    )
    .bind(campaign)
    .bind(day)
    .fetch_optional(&mut **tx)
    .await?;
    let (limit, note) = match last {
        Some((of, limit)) if of == day => return Ok(limit),
        None => (d.first, "the first day".to_string()),
        Some((of, limit)) => {
            let (sent, stopped): (i64, i64) = sqlx::query_as(
                "SELECT count(*), count(e.message_id) FROM campaign_recipients r JOIN outbox_messages o ON o.id=r.message_id
                 LEFT JOIN LATERAL (SELECT message_id FROM analytics_events e WHERE e.tenant_id=o.tenant_id AND e.message_id=o.id
                    AND e.event_name='message.unsubscribed' LIMIT 1) e ON true
                 WHERE r.campaign_id=$1 AND r.day=$2 AND o.status IN ('sent','unknown')",
            )
            .bind(campaign)
            .bind(of)
            .fetch_one(&mut **tx)
            .await?;
            let template: Option<String> = match m.content.as_ref().and_then(|c| c.whatsapp.as_ref()) {
                None => None,
                Some(f) => sqlx::query_scalar(
                    "SELECT quality FROM whatsapp_templates WHERE tenant_id=$1 AND name=$2 AND language=$3",
                )
                .bind(m.tenant_id)
                .bind(&f.name)
                .bind(&f.language)
                .fetch_optional(&mut **tx)
                .await?
                .flatten(),
            };
            let poor = |q: &Option<String>| q.as_deref().is_some_and(|q| ["YELLOW", "RED"].contains(&q));
            let most = watch.map_or(GOOD_DAY_PERCENT, |w| w.opt_out_percent);
            let grown = (i64::from(limit) * i64::from(100 + d.grow_percent) + 99) / 100;
            if poor(&account.quality) || poor(&template) {
                (limit, "not more: Meta rates the number or the template as poor".into())
            } else if percent(stopped, sent) > most {
                (limit, format!("not more: {stopped} of {sent} wanted no more"))
            } else if sent < i64::from(limit) / 2 {
                (limit, format!("not more: only {sent} went out the day before"))
            } else {
                (
                    i32::try_from(grown).unwrap_or(i32::MAX),
                    "the day before went well".into(),
                )
            }
        }
    };
    sqlx::query("INSERT INTO campaign_days VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING")
        .bind(campaign)
        .bind(day)
        .bind(limit)
        .bind(note)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(limit)
}

#[derive(sqlx::FromRow)]
struct Running {
    id: Uuid,
    tenant_id: Uuid,
    journey_id: Uuid,
    request: Value,
    began_at: DateTime<Utc>,
    /// Somebody let it go on; only what came after that is judged.
    judged_from: Option<DateTime<Utc>>,
    quality: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Count {
    name: Option<String>,
    sent: i64,
    stopped: i64,
}

/// Looks at every campaign that is sending. Returns how many it stopped.
pub async fn look(pool: &PgPool, now: DateTime<Utc>) -> Result<usize> {
    let all: Vec<Running> = sqlx::query_as(
        "SELECT c.id, c.tenant_id, c.journey_id, c.request, c.began_at, c.judged_from,
            (SELECT w.quality FROM (SELECT whatsapp FROM templates t WHERE t.tenant_id=c.tenant_id AND t.key=c.request->>'template'
                ORDER BY version DESC LIMIT 1) t JOIN whatsapp_templates w ON w.tenant_id=c.tenant_id AND w.name=t.whatsapp->>'name'
                AND w.language=t.whatsapp->>'language') quality
         FROM campaigns c WHERE c.paused_at IS NULL AND c.cancelled_at IS NULL AND c.began_at IS NOT NULL
            AND EXISTS (SELECT 1 FROM executions e LEFT JOIN outbox_messages o ON o.execution_id=e.id AND o.status='queued'
                WHERE e.journey_id=c.journey_id AND (e.finished_at IS NULL OR o.id IS NOT NULL))",
    )
    .fetch_all(pool)
    .await?;
    let mut n = 0;
    for c in all {
        match judge(pool, &c, now).await {
            Ok(k) => n += k,
            Err(e) => tracing::warn!(campaign = %c.id, error = %e, "could not look at a campaign"),
        }
    }
    Ok(n)
}

async fn judge(pool: &PgPool, c: &Running, now: DateTime<Utc>) -> Result<usize> {
    if c.quality.as_deref() == Some("RED") && c.judged_from.is_none() {
        campaigns::stop(pool, c.tenant_id, c.id, "Meta rates its template as poor", now).await?;
        return Ok(1);
    }
    let Ok(Some(w)) = serde_json::from_value::<Option<Watch>>(c.request["watch"].clone()) else {
        return Ok(0);
    };
    let from = c.judged_from.unwrap_or(c.began_at);
    let groups: Vec<Count> = sqlx::query_as(
        "SELECT r.part AS name, count(*) sent, count(e.message_id) stopped FROM campaign_recipients r
         JOIN outbox_messages o ON o.id=r.message_id AND o.status IN ('sent','unknown') AND o.reserved_at >= $2
         LEFT JOIN LATERAL (SELECT message_id FROM analytics_events e WHERE e.tenant_id=o.tenant_id AND e.message_id=o.id
            AND e.event_name='message.unsubscribed' LIMIT 1) e ON true
         WHERE r.campaign_id=$1 AND NOT EXISTS (SELECT 1 FROM campaign_groups g WHERE g.campaign_id=r.campaign_id AND g.name=r.part)
         GROUP BY r.part",
    )
    .bind(c.id)
    .bind(from)
    .fetch_all(pool)
    .await?;
    // Who got nothing and wants no more all the same.
    let (kept, kept_stopped): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE EXISTS (SELECT 1 FROM channel_permissions p WHERE p.tenant_id=$1 AND p.customer_id=h.customer_id
                AND p.channel='whatsapp' AND NOT p.allowed AND p.decided_at >= $3)
            OR EXISTS (SELECT 1 FROM conversations v WHERE v.tenant_id=$1 AND v.customer_id=h.customer_id AND v.marketing_stopped_at >= $3))
         FROM (SELECT DISTINCT customer_id FROM analytics_events WHERE tenant_id=$1 AND journey_id=$2 AND event_name='journey.held_out'
            AND origin='pyoutreach') h",
    )
    .bind(c.tenant_id)
    .bind(c.journey_id)
    .bind(from)
    .fetch_one(pool)
    .await?;
    // A handful of people is no comparison.
    let anyway = if kept >= w.min_messages {
        percent(kept_stopped, kept)
    } else {
        0.0
    };
    let bad = |sent: i64, stopped: i64| sent >= w.min_messages && percent(stopped, sent) - anyway > w.opt_out_percent;
    let words = |sent: i64, stopped: i64| {
        let mut s = format!(
            "{stopped} of {sent} people wanted no more ({:.1}%)",
            percent(stopped, sent)
        );
        if anyway > 0.0 {
            s.push_str(&format!(", against {anyway:.1}% of those who got nothing"));
        }
        s
    };
    let mut n = 0;
    let (mut sent, mut stopped) = (0, 0);
    for g in &groups {
        match &g.name {
            Some(name) if bad(g.sent, g.stopped) => {
                let why = words(g.sent, g.stopped);
                let mut tx = pool.begin().await?;
                sqlx::query("INSERT INTO campaign_groups VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING")
                    .bind(c.id)
                    .bind(name)
                    .bind(&why)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                let (id, detail) = (c.id.to_string(), json!({"group": name, "reason": why}));
                audit(&mut tx, now, c.tenant_id, "system", "campaign.pause_group", &id, detail).await?;
                tx.commit().await?;
                n += 1;
            }
            _ => {
                sent += g.sent;
                stopped += g.stopped;
            }
        }
    }
    if bad(sent, stopped) {
        campaigns::stop(pool, c.tenant_id, c.id, &words(sent, stopped), now).await?;
        n += 1;
    }
    Ok(n)
}

/// The days so far and the groups that were stopped, for the campaign's page.
pub async fn story(pool: &PgPool, campaign: Uuid) -> Result<Value> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'days', COALESCE((SELECT jsonb_agg(jsonb_build_object('day', d.day + 1, 'limit', d.allowance, 'why', d.note, 'messages',
                (SELECT count(*) FROM campaign_recipients r WHERE r.campaign_id=d.campaign_id AND r.day=d.day)) ORDER BY d.day)
                FROM campaign_days d WHERE d.campaign_id=$1), '[]'),
            'paused_groups', COALESCE((SELECT jsonb_agg(jsonb_build_object('group', g.name, 'reason', g.reason, 'at', g.paused_at) ORDER BY g.name)
                FROM campaign_groups g WHERE g.campaign_id=$1), '[]'))",
    )
    .bind(campaign)
    .fetch_one(pool)
    .await?)
}
