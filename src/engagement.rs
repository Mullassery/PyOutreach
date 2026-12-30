//! What other products are told about messages and conversations, as
//! schemas/shared/engagement.event.v1.json says it: `GET /v1/message-outcomes`.
//!
//! Only outcomes, never what was written. People whose data may not be passed
//! on are left out, and so is everyone nobody has recognised yet: once they
//! are, theirs is added.

use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{Error, Result};

/// A reader that stays away longer misses what was in between.
pub const KEEP_DAYS: i64 = 90;

#[derive(Debug, Default, Deserialize)]
pub struct Place {
    pub after: Option<String>,
    pub limit: Option<i64>,
}

/// The cluster, a transaction, and a row of it. Transaction ids mean something
/// only within one cluster, so after a move to another the feed starts again.
/// Receivers keep each event once.
fn place(cursor: &str) -> Option<(i64, String, i64)> {
    let mut parts = cursor.split('.');
    let found = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse::<u64>().ok()?.to_string(),
        parts.next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(found)
}

const PAGE: &str = r#"
WITH page AS (
    SELECT tenant_id, xid, seq, kind, ref, verb FROM engagement_feed
    WHERE tenant_id=$1 AND (xid, seq) > ($2::xid8, $3) AND xid < pg_snapshot_xmin(pg_current_snapshot())
    ORDER BY xid, seq LIMIT $4)
SELECT p.xid::text, p.seq, CASE WHEN x.customer_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM processing_restrictions r
        WHERE r.tenant_id=p.tenant_id AND r.customer_id=x.customer_id AND r.scope IN ('all','third_party_sharing'))
    THEN jsonb_build_object('event_id', x.event_id, 'event_type', 'engagement.' || x.event_type, 'event_version', '1.0',
        'tenant_id', p.tenant_id, 'source', 'pyoutreach', 'customer_id', x.customer_id,
        'occurred_at', to_char(x.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"'), 'correlation_id', NULL,
        'journey_id', x.journey_id, 'conversation_id', x.conversation_id, 'message_id', x.message_id,
        'channel', x.channel, 'data', jsonb_strip_nulls(x.data)) END
FROM page p LEFT JOIN LATERAL (
    SELECT e.event_id, e.event_name AS event_type, e.occurred_at, e.customer_id, e.message_id, m.conversation_id, e.journey_id,
        COALESCE(e.channel, 'unknown') AS channel, jsonb_build_object('direction', 'out', 'journey_name', j.name, 'campaign', c.name,
            'template', e.properties->>'template', 'url', e.properties->>'url',
            'reason', COALESCE(e.properties->>'reason', e.properties->>'error')) AS data
    FROM analytics_events e LEFT JOIN journeys j ON j.tenant_id=e.tenant_id AND j.id=e.journey_id
        LEFT JOIN campaigns c ON c.journey_id=e.journey_id LEFT JOIN conversation_messages m ON m.outbox_message_id=e.message_id
    WHERE p.kind='event' AND e.tenant_id=p.tenant_id AND e.event_id=p.ref
    UNION ALL
    SELECT 'conversation:' || m.id || ':' || p.verb, CASE p.verb WHEN 'received' THEN 'conversation.received' ELSE 'message.' || p.verb END,
        CASE p.verb WHEN 'received' THEN m.created_at WHEN 'sent' THEN m.sent_at WHEN 'delivered' THEN m.delivered_at
            WHEN 'opened' THEN m.read_at ELSE m.failed_at END,
        c.customer_id, m.id, c.id, NULL, c.channel, jsonb_build_object('direction', m.direction, 'kind', m.kind, 'author', m.author,
            'template', m.content->>'name', 'reason', CASE WHEN p.verb='failed' THEN m.error END)
    FROM conversation_messages m JOIN conversations c ON c.id=m.conversation_id
    WHERE p.kind='message' AND m.id=CASE WHEN p.kind='message' THEN p.ref::uuid END AND m.tenant_id=p.tenant_id
    UNION ALL
    -- An opt-out that belongs to no message.
    SELECT 'conversation:' || c.id || ':unsubscribed:' || extract(epoch FROM c.marketing_stopped_at)::bigint, 'message.unsubscribed',
        c.marketing_stopped_at, c.customer_id, c.id, c.id, NULL, c.channel, jsonb_build_object('direction', 'in')
    FROM conversations c
    WHERE p.kind='opt_out' AND c.id=CASE WHEN p.kind='opt_out' THEN p.ref::uuid END AND c.tenant_id=p.tenant_id
        AND c.marketing_stopped_at IS NOT NULL AND NOT EXISTS (SELECT 1 FROM analytics_events e WHERE e.tenant_id=c.tenant_id
            AND e.customer_id=c.customer_id AND e.channel=c.channel AND e.event_name='message.unsubscribed'
            AND e.occurred_at >= c.marketing_stopped_at)
    UNION ALL
    SELECT 'handover:' || h.id, 'conversation.handed_over', h.created_at, c.customer_id, NULL, c.id, NULL, c.channel,
        jsonb_build_object('note', h.note)
    FROM conversation_handovers h JOIN conversations c ON c.id=h.conversation_id
    WHERE p.kind='handover' AND h.id=CASE WHEN p.kind='handover' THEN p.ref::uuid END AND h.tenant_id=p.tenant_id
) x ON true
ORDER BY p.xid, p.seq"#;

/// One page, the oldest first, and where the next one starts.
pub async fn feed(pool: &PgPool, tenant: Uuid, p: &Place) -> Result<Value> {
    let limit = p.limit.unwrap_or(500);
    if !(1..=1000).contains(&limit) {
        return Err(Error::Invalid("limit is 1 to 1000".into()));
    }
    let after = match &p.after {
        None => None,
        Some(c) => Some(place(c).ok_or_else(|| Error::Invalid("after is no cursor of ours".into()))?),
    };
    let cluster: i64 = sqlx::query_scalar("SELECT system_identifier FROM pg_control_system()")
        .fetch_one(pool)
        .await?;
    let (_, xid, seq) = after.filter(|a| a.0 == cluster).unwrap_or((cluster, "0".into(), 0));
    let rows: Vec<(String, i64, Option<Value>)> = sqlx::query_as(PAGE)
        .bind(tenant)
        .bind(xid)
        .bind(seq)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    let cursor = rows
        .last()
        .map(|r| format!("{cluster}.{}.{}", r.0, r.1))
        .or_else(|| p.after.clone());
    let more = rows.len() as i64 == limit;
    let items: Vec<Value> = rows.into_iter().filter_map(|r| r.2).collect();
    Ok(json!({"items": items, "cursor": cursor, "more": more}))
}

pub async fn purge(pool: &PgPool, now: DateTime<Utc>) -> Result<u64> {
    let old = now - Duration::days(KEEP_DAYS);
    Ok(sqlx::query("DELETE FROM engagement_feed WHERE created_at < $1")
        .bind(old)
        .execute(pool)
        .await?
        .rows_affected())
}
