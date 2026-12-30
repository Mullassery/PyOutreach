//! A campaign is a journey made from a short form: at a time, to an
//! audience, one message. The journey engine starts people, asks for
//! consent, and sends, so a campaign can do nothing a journey cannot. What
//! is added here is the form, a pause, and the results.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::watch::{Daily, Watch};
use crate::archive::{self, ArchiveJourney, Running};
use crate::condition::Condition;
use crate::graph::{Channel, Purpose};
use crate::journeys::Journeys;
use crate::{audit, Error, Result, Tx};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCampaign {
    pub name: String,
    /// Exactly one of these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience_id: Option<String>,
    #[serde(default)]
    pub everyone: bool,
    /// Of those, only customers this holds for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment: Option<Condition>,
    /// Now, if left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<DateTime<Utc>>,
    /// A PyOutreach template tied to an approved one.
    pub template: String,
    #[serde(default)]
    pub purpose: Purpose,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// This many in 100 get nothing, to measure what the campaign changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdout_percent: Option<u32>,
    /// Then to each at the hour they usually react, within a while.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_time: Option<crate::sendtime::BestTime>,
    /// For customers whose own time zone is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// So many people a day, growing while it goes well. All at once, if left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily: Option<Daily>,
    /// When too many opt-outs stop it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<Watch>,
}

impl NewCampaign {
    /// The journey this stands for.
    pub fn graph(&self, now: DateTime<Utc>) -> Value {
        let mut trigger = json!({"kind": "schedule", "start": self.start.unwrap_or(now)});
        if let Some(a) = &self.audience_id {
            trigger["audience_id"] = json!(a);
        }
        if self.everyone {
            trigger["everyone"] = json!(true);
        }
        let mut message = json!({"id": "message", "kind": "message", "channel": Channel::Whatsapp, "template": self.template,
            "purpose": self.purpose, "next": "end"});
        if let Some(t) = &self.topic {
            message["topic"] = json!(t);
        }
        if let Some(b) = &self.best_time {
            message["wait"] = json!({"best_time": b, "timezone": self.timezone});
        }
        let mut nodes = vec![message, json!({"id": "end", "kind": "end"})];
        let mut entry = "message";
        if let Some(c) = &self.segment {
            nodes.push(json!({"id": "segment", "kind": "condition", "condition": c, "if_true": "message", "if_false": "outside"}));
            nodes.push(json!({"id": "outside", "kind": "exit", "reason": "outside the segment"}));
            entry = "segment";
        }
        let mut graph = json!({"trigger": trigger, "reentry": {"mode": "once"}, "entry": entry, "nodes": nodes});
        if let Some(h) = self.holdout_percent {
            graph["holdout_percent"] = json!(h);
        }
        graph
    }

    async fn check_template(&self, pool: &PgPool, tenant: Uuid) -> Result<()> {
        super::watch::check(self.daily.as_ref(), self.watch.as_ref()).map_err(Error::Invalid)?;
        let t = crate::templates::get(pool, tenant, &self.template, None).await?;
        if (self.daily.is_some() || self.watch.is_some()) && !super::accounts::exists(pool, tenant).await? {
            return Err(Error::Invalid(
                "'daily' and 'watch' need a WhatsApp number that is connected here".into(),
            ));
        }
        if t.content.channel == Channel::Whatsapp
            && t.whatsapp.is_none()
            && super::accounts::exists(pool, tenant).await?
        {
            return Err(Error::Invalid(
                "a campaign writes to people first, which WhatsApp allows only with an approved template: tie this one to Meta's".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Campaign {
    pub id: Uuid,
    pub name: String,
    pub journey_id: Uuid,
    pub channel: String,
    pub request: Value,
    /// `scheduled`, `sending`, `paused`, `done` or `cancelled`.
    pub state: String,
    pub paused_at: Option<DateTime<Utc>>,
    pub pause_reason: Option<String>,
    pub starts_at: Option<DateTime<Utc>>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

const SELECT: &str = "SELECT c.id, c.name, c.journey_id, c.channel, c.request, c.paused_at, c.pause_reason, c.created_by, c.created_at,
    COALESCE(s.next_run_at, s.run_at, s.last_run_at) AS starts_at,
    CASE WHEN c.cancelled_at IS NOT NULL THEN 'cancelled' WHEN c.paused_at IS NOT NULL THEN 'paused'
        WHEN s.run_at IS NULL AND s.next_run_at IS NOT NULL THEN 'scheduled'
        WHEN s.run_at IS NOT NULL OR EXISTS (SELECT 1 FROM executions e WHERE e.journey_id=c.journey_id AND e.finished_at IS NULL)
            OR EXISTS (SELECT 1 FROM executions e JOIN outbox_messages o ON o.execution_id=e.id
                WHERE e.journey_id=c.journey_id AND o.status IN ('queued','sending')) THEN 'sending'
        ELSE 'done' END AS state
    FROM campaigns c LEFT JOIN journey_schedules s ON s.journey_id=c.journey_id";

pub async fn list(pool: &PgPool, tenant: Uuid) -> Result<Vec<Campaign>> {
    Ok(sqlx::query_as(&format!(
        "{SELECT} WHERE c.tenant_id=$1 ORDER BY c.created_at DESC LIMIT 200"
    ))
    .bind(tenant)
    .fetch_all(pool)
    .await?)
}

pub async fn get(pool: &PgPool, tenant: Uuid, id: Uuid) -> Result<Campaign> {
    sqlx::query_as(&format!("{SELECT} WHERE c.tenant_id=$1 AND c.id=$2"))
        .bind(tenant)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::NotFound("campaign"))
}

const NOBODY: &str = "no customers are stored here, so everyone is nobody: with PyCustomerHub, choose an audience";

/// What would go wrong, and how many people it may reach at most.
pub async fn check(j: &Journeys<'_>, c: &NewCampaign) -> Result<Value> {
    c.check_template(j.pool, j.tenant).await?;
    let (issues, warnings) = j.check(&c.graph(j.now)).await?;
    let mut warnings = warnings;
    let mut as_of: Option<DateTime<Utc>> = None;
    let people: i64 = match &c.audience_id {
        Some(a) => {
            let (n, changed): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
                "SELECT count(*) FILTER (WHERE is_member), max(changed_at) FROM audience_members WHERE tenant_id=$1 AND audience_id=$2",
            )
            .bind(j.tenant)
            .bind(a)
            .fetch_one(j.pool)
            .await?;
            as_of = changed;
            n
        }
        None => {
            sqlx::query_scalar("SELECT count(*) FROM customers WHERE tenant_id=$1 AND NOT archived")
                .bind(j.tenant)
                .fetch_one(j.pool)
                .await?
        }
    };
    if people == 0 && c.everyone {
        warnings.push(NOBODY.into());
    }
    // Who is in an audience is as fresh as the last change that arrived.
    Ok(json!({"issues": issues, "warnings": warnings, "people": people, "audience_changed_at": as_of}))
}

/// Creates the campaign and starts its schedule. The same request key again
/// gives the same campaign, so a repeated click sends nothing twice.
pub async fn create(j: &Journeys<'_>, c: &NewCampaign, request_key: Option<&str>) -> Result<Campaign> {
    let mut tx = j.pool.begin().await?;
    let id = create_in(&mut tx, j, c, request_key).await?;
    tx.commit().await?;
    get(j.pool, j.tenant, id).await
}

pub(crate) async fn create_in(
    tx: &mut Tx<'_>,
    j: &Journeys<'_>,
    c: &NewCampaign,
    request_key: Option<&str>,
) -> Result<Uuid> {
    if c.name.trim().is_empty() || c.name.len() > 200 {
        return Err(Error::Invalid(
            "a campaign needs a name of at most 200 characters".into(),
        ));
    }
    if request_key.is_some_and(|k| k.is_empty() || k.len() > 200) {
        return Err(Error::Invalid("Idempotency-Key has 1 to 200 characters".into()));
    }
    if let Some(key) = request_key {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 6))")
            .bind(format!("{}:{key}", j.tenant))
            .execute(&mut **tx)
            .await?;
        let again: Option<(Uuid, Value)> =
            sqlx::query_as("SELECT id, request FROM campaigns WHERE tenant_id=$1 AND request_key=$2")
                .bind(j.tenant)
                .bind(key)
                .fetch_optional(&mut **tx)
                .await?;
        match again {
            Some((id, request)) if request == json!(c) => return Ok(id),
            Some(_) => {
                return Err(Error::Conflict(
                    "this Idempotency-Key was used for another campaign".into(),
                ))
            }
            None => {}
        }
    }
    if crate::quality::settings(j.pool, j.tenant).await?.require_sandbox {
        return Err(Error::Conflict(
            "live journeys must be rehearsed here, and so must campaigns: build this one as a journey in a sandbox"
                .into(),
        ));
    }
    c.check_template(j.pool, j.tenant).await?;
    if c.everyone {
        let anyone: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM customers WHERE tenant_id=$1 AND NOT archived)")
                .bind(j.tenant)
                .fetch_one(&mut **tx)
                .await?;
        if !anyone {
            return Err(Error::Invalid(NOBODY.into()));
        }
    }
    let journey = j
        .create_in(tx, &format!("Campaign: {}", c.name.trim()), &c.graph(j.now))
        .await?;
    j.publish_in(tx, journey.id).await?;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO campaigns (id, tenant_id, name, journey_id, channel, request, request_key, created_by, created_at)
         VALUES ($1,$2,$3,$4,'whatsapp',$5,$6,$7,$8)",
    )
    .bind(id)
    .bind(j.tenant)
    .bind(c.name.trim())
    .bind(journey.id)
    .bind(json!(c))
    .bind(request_key)
    .bind(j.actor)
    .bind(j.now)
    .execute(&mut **tx)
    .await?;
    let detail = json!({"journey_id": journey.id, "name": c.name});
    audit(tx, j.now, j.tenant, j.actor, "campaign.create", &id.to_string(), detail).await?;
    Ok(id)
}

/// Holds what is not sent yet, for as long as it takes. See `gate::check`.
pub async fn pause(
    pool: &PgPool,
    tenant: Uuid,
    id: Uuid,
    paused: bool,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Campaign> {
    let mut tx = pool.begin().await?;
    let changed = sqlx::query(
        "UPDATE campaigns SET paused_at=CASE WHEN $3 THEN COALESCE(paused_at, $4) END, pause_reason=CASE WHEN $3 THEN 'paused by ' || $5 END,
            judged_from=CASE WHEN $3 THEN judged_from ELSE $4 END
         WHERE tenant_id=$1 AND id=$2 AND cancelled_at IS NULL",
    )
    .bind(tenant)
    .bind(id)
    .bind(paused)
    .bind(now)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() == 0 {
        get(pool, tenant, id).await?;
        return Err(Error::Conflict("this campaign was cancelled".into()));
    }
    if !paused {
        // Whoever lets it go on has seen why it stopped.
        sqlx::query("DELETE FROM campaign_groups WHERE campaign_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    let action = if paused { "campaign.pause" } else { "campaign.resume" };
    audit(&mut tx, now, tenant, actor, action, &id.to_string(), json!({})).await?;
    tx.commit().await?;
    get(pool, tenant, id).await
}

/// It does harm. A person can let it go on.
pub(crate) async fn stop(pool: &PgPool, tenant: Uuid, id: Uuid, reason: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let done = sqlx::query(
        "UPDATE campaigns SET paused_at=$2, pause_reason=$3 WHERE id=$1 AND paused_at IS NULL AND cancelled_at IS NULL",
    )
    .bind(id)
    .bind(now)
    .bind(reason)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() > 0 {
        let detail = json!({"reason": reason});
        audit(
            &mut tx,
            now,
            tenant,
            "system",
            "campaign.pause",
            &id.to_string(),
            detail,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The number is in trouble at Meta: sending on would make it worse.
pub(crate) async fn pause_all(pool: &PgPool, tenant: Uuid, reason: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE campaigns c SET paused_at=$2, pause_reason=$3 WHERE tenant_id=$1 AND paused_at IS NULL AND cancelled_at IS NULL
            AND (EXISTS (SELECT 1 FROM journey_schedules s WHERE s.journey_id=c.journey_id AND (s.next_run_at IS NOT NULL OR s.run_at IS NOT NULL))
                OR EXISTS (SELECT 1 FROM executions e JOIN outbox_messages o ON o.execution_id=e.id
                    WHERE e.journey_id=c.journey_id AND o.status='queued')
                OR EXISTS (SELECT 1 FROM executions e WHERE e.journey_id=c.journey_id AND e.finished_at IS NULL)) RETURNING id",
    )
    .bind(tenant)
    .bind(now)
    .bind(reason)
    .fetch_all(&mut *tx)
    .await?;
    for id in ids {
        audit(
            &mut tx,
            now,
            tenant,
            "system",
            "campaign.pause",
            &id.to_string(),
            json!({"reason": reason}),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// For good. What was sent stays sent; its journey is archived.
pub async fn cancel(pool: &PgPool, tenant: Uuid, id: Uuid, actor: &str, now: DateTime<Utc>) -> Result<Campaign> {
    let c = get(pool, tenant, id).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE campaigns SET cancelled_at=COALESCE(cancelled_at, $2) WHERE id=$1")
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    // A run is over once its message is queued, so archiving the journey
    // stops only those who are still waiting for one.
    sqlx::query(
        "UPDATE outbox_messages o SET status='cancelled', finished_at=$2, lease_token=NULL, lease_until=NULL,
            detail='{\"reason\":\"campaign_cancelled\"}' FROM executions e
         WHERE e.id=o.execution_id AND e.journey_id=$1 AND o.status='queued'",
    )
    .bind(c.journey_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "campaign.cancel",
        &id.to_string(),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    let how = ArchiveJourney {
        running: Running::Cancel,
        audiences: false,
    };
    archive::archive_journey(pool, tenant, c.journey_id, &how, actor, now).await?;
    get(pool, tenant, id).await
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Results {
    pub messages: i64,
    /// Not sent yet.
    pub waiting: i64,
    /// Meta took them.
    pub sent: i64,
    pub delivered: i64,
    /// Only people who share read receipts are counted.
    pub read: i64,
    /// People who pressed a button.
    pub clicked: i64,
    /// People who wrote back within a day, or answered the message itself.
    pub replied: i64,
    /// People who wanted no more marketing after it.
    pub unsubscribed: i64,
    pub failed: i64,
    /// Held back by consent, limits or an opt-out.
    pub suppressed: i64,
    /// Too late to send, or nobody knows whether they arrived.
    pub other: i64,
    /// Why messages were not sent or delivered.
    pub reasons: Value,
}

pub async fn results(pool: &PgPool, tenant: Uuid, journey: Uuid) -> Result<Results> {
    Ok(sqlx::query_as(
        "WITH m AS (SELECT a.id, a.status, a.customer_id, c.delivered_at, c.read_at FROM all_messages a
                LEFT JOIN conversation_messages c ON c.outbox_message_id=a.id WHERE a.tenant_id=$1 AND a.journey_id=$2),
            said AS (SELECT event_name, count(DISTINCT customer_id) n FROM analytics_events WHERE tenant_id=$1 AND journey_id=$2
                AND origin='pyoutreach' AND event_name IN ('message.clicked','message.replied','message.unsubscribed') GROUP BY 1),
            -- The archive keeps the reason, without what Meta said.
            why AS (SELECT COALESCE(o.detail->>'error', o.detail->>'reason', a.reason) reason, count(*) n FROM m
                LEFT JOIN outbox_messages o ON o.id=m.id LEFT JOIN archived_messages a ON a.id=m.id
                WHERE m.status NOT IN ('sent','sending') AND COALESCE(o.detail->>'reason', a.reason) IS NOT NULL
                GROUP BY 1 ORDER BY 2 DESC LIMIT 10)
         SELECT count(*) messages, count(*) FILTER (WHERE status IN ('queued','sending')) waiting,
            count(*) FILTER (WHERE status='sent') sent, count(delivered_at) delivered, count(read_at) \"read\",
            COALESCE((SELECT n FROM said WHERE event_name='message.clicked'), 0) clicked,
            COALESCE((SELECT n FROM said WHERE event_name='message.replied'), 0) replied,
            COALESCE((SELECT n FROM said WHERE event_name='message.unsubscribed'), 0) unsubscribed,
            count(*) FILTER (WHERE status='failed') failed, count(*) FILTER (WHERE status='suppressed') suppressed,
            count(*) FILTER (WHERE status IN ('expired','unknown','cancelled')) other,
            COALESCE((SELECT jsonb_agg(jsonb_build_object('reason', reason, 'messages', n)) FROM why), '[]') reasons FROM m",
    )
    .bind(tenant)
    .bind(journey)
    .fetch_one(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Graph;

    #[test]
    fn a_campaign_is_a_valid_journey() {
        let mut c: NewCampaign = serde_json::from_value(json!({"name": "Sale", "audience_id": "vip", "template": "sale",
            "segment": {"compare": {"source": "profile", "path": ["city"], "op": "eq", "value": "Bonn"}}, "holdout_percent": 10}))
        .unwrap();
        Graph::parse_and_validate(&c.graph(Utc::now())).unwrap();
        c.audience_id = None;
        assert!(Graph::parse_and_validate(&c.graph(Utc::now())).is_err());
        c.everyone = true;
        c.segment = None;
        c.best_time = Some(serde_json::from_value(json!({"within_hours": 48, "goal": "reply"})).unwrap());
        c.timezone = Some("Asia/Kolkata".into());
        let g = c.graph(Utc::now());
        assert_eq!(g["nodes"][0]["wait"]["best_time"]["goal"], "reply");
        Graph::parse_and_validate(&g).unwrap();
    }
}
