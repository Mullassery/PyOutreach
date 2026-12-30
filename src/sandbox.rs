//! Sandboxes: plan and rehearse journeys before they can reach anyone.
//!
//! A sandbox has its own journeys, customers, audiences, limits and clock,
//! and runs on exactly the same code as live. It differs in three ways: the
//! live workers never see its rows, its messages are rendered and recorded
//! but handed to nobody, and its clock moves only when told to, so a 14-day
//! journey can be watched in a second.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::clock::Clock;
use crate::graph::Graph;
use crate::journeys::{Journeys, Version};
use crate::outbox::{ChannelSender, ConsentSource, Decision, Message, Outbox, SendError};
use crate::runner::{ProfileSource, Runner, Scope};
use crate::{audit, Error, Result};

const MAX_ROUNDS: usize = 5_000;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Sandbox {
    pub id: Uuid,
    pub name: String,
    #[serde(skip)]
    pub clock_offset_ms: i64,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    /// What time it is inside the sandbox.
    #[sqlx(skip)]
    pub now: DateTime<Utc>,
}
const COLS: &str = "id, name, clock_offset_ms, created_by, created_at";

impl Sandbox {
    pub fn clock(&self) -> Clock {
        let c = Clock::default();
        c.advance(Duration::milliseconds(self.clock_offset_ms));
        c
    }
    fn with_now(mut self) -> Self {
        self.now = self.clock().now();
        self
    }
}

/// Starts with live's contact limits, event contracts, settings, templates
/// and audience names, so a rehearsal meets the same rules. Never copies
/// customers or events.
pub async fn create(pool: &PgPool, tenant: Uuid, name: &str, actor: &str) -> Result<Sandbox> {
    if name.trim().is_empty() {
        return Err(Error::Invalid("a sandbox needs a name".into()));
    }
    let (now, mut tx) = (Utc::now(), pool.begin().await?);
    let s: Sandbox = sqlx::query_as(&format!(
        "INSERT INTO sandboxes (id, tenant_id, name, created_by, created_at) VALUES ($1,$2,$3,$4,$5) RETURNING {COLS}"
    ))
    .bind(Uuid::new_v4())
    .bind(tenant)
    .bind(name.trim())
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            Error::Conflict("a sandbox with this name already exists".into())
        }
        _ => e.into(),
    })?;
    for sql in [
        "INSERT INTO contact_limits SELECT gen_random_uuid(), $2, channel, max_messages, window_seconds, created_at FROM contact_limits WHERE tenant_id=$1",
        "INSERT INTO event_contracts SELECT $2, event_type, fields, updated_at FROM event_contracts WHERE tenant_id=$1",
        // A sandbox is where publishing directly is the point.
        "INSERT INTO tenant_settings SELECT $2, unknown_events, max_event_age_seconds, false, quiet_hours, false, test_recipients FROM tenant_settings WHERE tenant_id=$1",
        "INSERT INTO analytics_goals SELECT $2, key, config, updated_by, updated_at FROM analytics_goals WHERE tenant_id=$1",
        "INSERT INTO audiences SELECT $2, audience_id, name, origin, retired_at, created_at FROM audiences WHERE tenant_id=$1",
        "INSERT INTO products SELECT $2, id, title, url, image, price, was, currency, categories, rank, available, updated_at FROM products WHERE tenant_id=$1",
        "INSERT INTO topics SELECT $2, key, name, description, opt_in, created_at, retired_at FROM topics WHERE tenant_id=$1",
        "INSERT INTO templates SELECT DISTINCT ON (key) $2, key, 1, channel, subject, body, text, link, created_by, created_at, studio, whatsapp
         FROM templates WHERE tenant_id=$1 ORDER BY key, version DESC",
    ] {
        sqlx::query(sql).bind(tenant).bind(s.id).execute(&mut *tx).await?;
    }
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "sandbox.create",
        &s.id.to_string(),
        json!({"name": s.name}),
    )
    .await?;
    tx.commit().await?;
    Ok(s.with_now())
}

pub async fn list(pool: &PgPool, tenant: Uuid) -> Result<Vec<Sandbox>> {
    let rows: Vec<Sandbox> = sqlx::query_as(&format!(
        "SELECT {COLS} FROM sandboxes WHERE tenant_id=$1 ORDER BY name"
    ))
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Sandbox::with_now).collect())
}

pub async fn get(pool: &PgPool, tenant: Uuid, id: Uuid) -> Result<Sandbox> {
    sqlx::query_as::<_, Sandbox>(&format!("SELECT {COLS} FROM sandboxes WHERE tenant_id=$1 AND id=$2"))
        .bind(tenant)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .map(Sandbox::with_now)
        .ok_or(Error::NotFound("sandbox"))
}

pub async fn remove(pool: &PgPool, tenant: Uuid, id: Uuid, actor: &str) -> Result<()> {
    get(pool, tenant, id).await?;
    let mut tx = pool.begin().await?;
    for table in [
        "executions",
        "journey_versions",
        "campaigns",
        "agent_proposals",
        "conversations",
        "engagement_feed",
        "journeys",
        "event_inbox",
        "audience_members",
        "audiences",
        "customer_aliases",
        "contact_limits",
        "event_contracts",
        "tenant_settings",
        "quarantine",
        "templates",
        "devices",
        "consent_state",
        "consent_events_seen",
        "processing_restrictions",
        "customers",
        "channel_permissions",
        "analytics_events",
        "analytics_identities",
        "analytics_goals",
        "products",
        "topics",
        "topic_choices",
        "journey_signals",
        "journey_hooks",
        "journey_schedules",
        "variant_assignments",
        "archived_messages",
        "archived_executions",
        "archived_audience_members",
        "erased_customers",
        "audit_log",
    ] {
        sqlx::query(&format!("DELETE FROM {table} WHERE tenant_id=$1"))
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("DELETE FROM sandboxes WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    audit(
        &mut tx,
        Utc::now(),
        tenant,
        actor,
        "sandbox.delete",
        &id.to_string(),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Debug, Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
pub struct TestCustomer {
    #[serde(default)]
    pub customer_id: String,
    /// Same shape as PyCustomerHub mixins.
    #[serde(default)]
    pub profile: Value,
    #[serde(default)]
    pub opted_out: Vec<String>,
}

pub async fn save_customer(pool: &PgPool, sandbox: Uuid, c: &TestCustomer) -> Result<()> {
    if c.customer_id.trim().is_empty() || !(c.profile.is_object() || c.profile.is_null()) {
        return Err(Error::Invalid(
            "a test customer needs an id, and 'profile' must be an object".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO sandbox_customers VALUES ($1,$2,$3,$4) ON CONFLICT (sandbox_id, customer_id) DO UPDATE SET profile=$3, opted_out=$4",
    )
    .bind(sandbox)
    .bind(&c.customer_id)
    .bind(if c.profile.is_null() { json!({}) } else { c.profile.clone() })
    .bind(&c.opted_out)
    .execute(pool)
    .await?;
    Ok(())
}

/// Stands in for PyCustomerHub and for every provider. It has no network
/// access at all, so there is nothing to misconfigure.
struct Stage(PgPool);

#[async_trait]
impl ProfileSource for Stage {
    async fn profile(&self, sandbox: Uuid, customer: &str) -> anyhow::Result<Value> {
        Ok(
            sqlx::query_scalar("SELECT profile FROM sandbox_customers WHERE sandbox_id=$1 AND customer_id=$2")
                .bind(sandbox)
                .bind(customer)
                .fetch_optional(&self.0)
                .await?
                .unwrap_or(Value::Null),
        )
    }
}
#[async_trait]
impl ConsentSource for Stage {
    async fn decide(
        &self,
        sandbox: Uuid,
        customer: &str,
        channel: &str,
        purpose: &str,
    ) -> anyhow::Result<Option<Decision>> {
        let opted_out: Option<bool> = sqlx::query_scalar(
            "SELECT $3=ANY(opted_out) FROM sandbox_customers WHERE sandbox_id=$1 AND customer_id=$2",
        )
        .bind(sandbox)
        .bind(customer)
        .bind(channel)
        .fetch_optional(&self.0)
        .await?;
        Ok(Some(Decision {
            allowed: purpose == "transactional" || opted_out != Some(true),
            reasons: json!([{"kind": "sandbox_opt_out", "channel": channel}]),
        }))
    }
}
#[async_trait]
impl ChannelSender for Stage {
    async fn send(&self, _: &Message) -> Result<Option<String>, SendError> {
        Ok(Some("sandbox".into()))
    }
    async fn deduplicates(&self, _: Uuid, _: &str) -> crate::Result<bool> {
        Ok(true)
    }
}

#[derive(Debug, Serialize)]
pub struct Advanced {
    pub now: DateTime<Utc>,
    /// False when there was too much to do in one call: call again.
    pub reached: bool,
}

/// Moves the sandbox's clock forward, running everything that falls due on
/// the way, in order and at its own time.
pub async fn advance(pool: &PgPool, tenant: Uuid, id: Uuid, seconds: i64) -> Result<Advanced> {
    if !(0..=366 * 86_400).contains(&seconds) {
        return Err(Error::Invalid("advance by 0 seconds to 1 year at a time".into()));
    }
    // Two advances at once would each think it is a different time.
    let mut lock = pool.begin().await?;
    let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 3))")
        .bind(id.to_string())
        .fetch_one(&mut *lock)
        .await?;
    if !free {
        return Err(Error::Conflict("this sandbox is already advancing".into()));
    }
    let sandbox = get(pool, tenant, id).await?;
    let clock = sandbox.clock();
    let target = clock.now() + Duration::seconds(seconds);
    let stage = Arc::new(Stage(pool.clone()));
    let runner = Runner {
        pool: pool.clone(),
        clock: clock.clone(),
        profiles: stage.clone(),
        scope: Scope::Sandbox(id),
    };
    let outbox = Outbox {
        pool: pool.clone(),
        clock: clock.clone(),
        profiles: stage.clone(),
        consent: stage.clone(),
        sender: stage,
        scope: Scope::Sandbox(id),
    };
    let mut reached = false;
    for _ in 0..MAX_ROUNDS {
        if runner.run_due(50).await? + outbox.deliver_due(50).await? > 0 {
            continue;
        }
        let next: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT min(t) FROM (SELECT min(wake_at) t FROM executions WHERE tenant_id=$1 AND status IN ('pending','running','waiting')
             UNION ALL SELECT min(next_attempt_at) FROM outbox_messages WHERE tenant_id=$1 AND status='queued') due",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        match next.filter(|t| *t <= target) {
            // At least a millisecond, so this always makes progress.
            Some(t) => clock.advance((t - clock.now()).max(Duration::zero()) + Duration::milliseconds(1)),
            None => {
                clock.advance((target - clock.now()).max(Duration::zero()));
                reached = true;
                break;
            }
        }
    }
    sqlx::query("UPDATE sandboxes SET clock_offset_ms=$2 WHERE id=$1")
        .bind(id)
        .bind(clock.offset_ms())
        .execute(pool)
        .await?;
    lock.rollback().await?;
    Ok(Advanced {
        now: clock.now(),
        reached,
    })
}

/// Brings a live journey's draft into the sandbox to work on.
pub async fn copy_in(
    pool: &PgPool,
    tenant: Uuid,
    sandbox: Uuid,
    journey: Uuid,
    actor: &str,
) -> Result<crate::journeys::Journey> {
    get(pool, tenant, sandbox).await?;
    let now = Utc::now();
    let source = Journeys {
        pool,
        tenant,
        actor,
        now,
    }
    .get(journey)
    .await?;
    let copy = Journeys {
        pool,
        tenant: sandbox,
        actor,
        now,
    }
    .create(&source.name, &source.draft)
    .await?;
    sqlx::query("UPDATE journeys SET origin_id=$2, origin_revision=$3 WHERE id=$1")
        .bind(copy.id)
        .bind(source.id)
        .bind(source.draft_revision)
        .execute(pool)
        .await?;
    Ok(copy)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Promote {
    /// Go ahead without a clean rehearsal. Recorded in the audit log.
    pub skip_rehearsal: bool,
    /// Replace the live draft even though it changed since it was copied.
    pub overwrite: bool,
}

#[derive(Debug, Serialize)]
pub struct Promoted {
    pub journey_id: Uuid,
    pub version: i32,
    /// Templates that got a new live version.
    pub templates: Vec<String>,
    pub warnings: Vec<String>,
}

/// Publishes exactly the rehearsed version to live, with the templates it
/// was rehearsed with.
pub async fn promote(
    pool: &PgPool,
    tenant: Uuid,
    sandbox: Uuid,
    journey: Uuid,
    how: &Promote,
    actor: &str,
) -> Result<Promoted> {
    get(pool, tenant, sandbox).await?;
    let now = Utc::now();
    let staged = Journeys {
        pool,
        tenant: sandbox,
        actor,
        now,
    };
    let live = Journeys {
        pool,
        tenant,
        actor,
        now,
    };
    let j = staged.get(journey).await?;
    let Some(version) = j.published_version else {
        return Err(Error::Conflict(
            "publish the journey in the sandbox and rehearse it first".into(),
        ));
    };
    let v: Version = staged
        .versions(journey)
        .await?
        .into_iter()
        .find(|v| v.version == version)
        .ok_or(Error::NotFound("version"))?;
    if v.graph != j.draft {
        return Err(Error::Conflict(
            "the sandbox draft has changes that were never published there, so they were not rehearsed".into(),
        ));
    }
    let (finished, failed): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE status IN ('completed','exited')), count(*) FILTER (WHERE status='failed')
         FROM executions WHERE journey_id=$1 AND version=$2",
    )
    .bind(journey)
    .bind(version)
    .fetch_one(pool)
    .await?;
    if !how.skip_rehearsal && (finished == 0 || failed > 0) {
        return Err(Error::Conflict(format!(
            "this version is not rehearsed: {finished} executions finished and {failed} failed in the sandbox"
        )));
    }
    let (origin, origin_revision): (Option<Uuid>, Option<i32>) =
        sqlx::query_as("SELECT origin_id, origin_revision FROM journeys WHERE id=$1")
            .bind(journey)
            .fetch_one(pool)
            .await?;
    let target = match origin {
        Some(id) => Some(live.get(id).await?),
        None => None,
    };
    if let Some(t) = &target {
        if Some(t.draft_revision) != origin_revision && !how.overwrite {
            return Err(Error::Conflict(
                "the live journey was edited since it was copied to the sandbox; set overwrite to replace those edits"
                    .into(),
            ));
        }
    }

    // One transaction: live gets the templates and the version, or neither.
    let graph = Graph::parse_and_validate(&v.graph).map_err(Error::Issues)?;
    let approval = crate::quality::settings(pool, tenant).await?.require_email_approval;
    let mut tx = pool.begin().await?;
    let mut templates = vec![];
    for (key, uses) in graph.templates() {
        let pinned = v.template_versions.get(key).and_then(Value::as_i64).unwrap_or(0) as i32;
        let copied = sqlx::query(
            "INSERT INTO templates SELECT $1, s.key, (SELECT COALESCE(MAX(version),0)+1 FROM templates WHERE tenant_id=$1 AND key=$3),
                s.channel, s.subject, s.body, s.text, s.link, $5, $6, s.studio, s.whatsapp
             FROM templates s WHERE s.tenant_id=$2 AND s.key=$3 AND s.version=$4 AND NOT EXISTS (
                SELECT 1 FROM (SELECT * FROM templates WHERE tenant_id=$1 AND key=$3 ORDER BY version DESC LIMIT 1) l
                WHERE (l.channel, l.subject, l.body, l.text, l.link, l.studio, l.whatsapp) IS NOT DISTINCT FROM (s.channel, s.subject, s.body, s.text, s.link, s.studio, s.whatsapp))",
        )
        .bind(tenant)
        .bind(sandbox)
        .bind(key)
        .bind(pinned)
        .bind(actor)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if copied > 0 && approval && uses.iter().any(|u| u.1 == crate::graph::Channel::Email) {
            return Err(Error::Conflict(format!(
                "email '{key}' differs from the approved one live: publish it live through the Email Studio first"
            )));
        }
        if copied > 0 {
            templates.push(key.to_string());
        }
    }
    let id = match &target {
        Some(t) => {
            sqlx::query("UPDATE journeys SET draft=$2, draft_revision=draft_revision+1, updated_at=$3 WHERE id=$1")
                .bind(t.id)
                .bind(&v.graph)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            t.id
        }
        None => live.create_in(&mut tx, &j.name, &v.graph).await?.id,
    };
    let published = live.publish_in(&mut tx, id).await?;
    sqlx::query(
        "UPDATE journeys SET origin_id=$2, origin_revision=(SELECT draft_revision FROM journeys WHERE id=$2) WHERE id=$1",
    )
    .bind(journey)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let detail = json!({"sandbox": sandbox, "sandbox_version": version, "version": published.version,
        "rehearsed": finished, "skip_rehearsal": how.skip_rehearsal, "templates": templates});
    audit(&mut tx, now, tenant, actor, "journey.promote", &id.to_string(), detail).await?;
    tx.commit().await?;
    Ok(Promoted {
        journey_id: id,
        version: published.version,
        templates,
        warnings: live.warnings(&graph).await?,
    })
}
