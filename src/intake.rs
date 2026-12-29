//! Everything arriving from outside. One transaction stores an event, wakes
//! executions waiting for it and starts new ones, so redelivery either does
//! all of it or finds it already done.
//!
//! All work on a customer takes the same per-customer lock. That closes the
//! gap where an event lands while an execution is starting to wait for it,
//! and it makes entry rules and contact limits exact.

use chrono::{DateTime, Duration, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::clock::Clock;
use crate::condition::Context;
use crate::graph::{held_out, key_value, Graph, Reentry, Trigger, AUDIENCE_ENTERED};
use crate::quality::Problem;
use crate::{audiences, audit, privacy, Error, Result, Tx};

pub const AUDIENCE_EXITED: &str = "audience.exited";
const MAX_ID_LEN: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub event_id: Uuid,
    pub event_type: String,
    pub customer_id: String,
    pub occurred_at: DateTime<Utc>,
    pub data: Value,
    /// The load this came from, so a bad one can be undone.
    #[serde(default)]
    pub batch_id: Option<String>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Entry {
    Entered {
        journey_id: Uuid,
        execution_id: Uuid,
    },
    /// This event or entry key already started this execution.
    Duplicate {
        journey_id: Uuid,
        execution_id: Uuid,
    },
    NotEligible {
        journey_id: Uuid,
        reason: String,
    },
    /// In the journey's holdout: kept out to measure what it changes.
    HeldOut {
        journey_id: Uuid,
    },
    /// Over the journey's entry limit: kept in quarantine for review.
    Held {
        journey_id: Uuid,
    },
}

#[derive(Debug, Serialize, Default, PartialEq)]
pub struct Receipt {
    pub duplicate: bool,
    /// Executions that were waiting for this type of event.
    pub woken: u64,
    pub entries: Vec<Entry>,
}

impl Receipt {
    pub fn started(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| matches!(e, Entry::Entered { .. }))
            .count()
    }
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum AudienceOutcome {
    /// Membership really changed; journeys and waits were notified.
    Changed(Receipt),
    /// Membership recorded without starting anything.
    Seeded,
    Unchanged,
    /// Older than what is already known, so ignored.
    Stale,
    /// The audience is retired, so the change was ignored.
    Retired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudienceChange {
    pub audience_id: String,
    pub customer_id: String,
    pub entered: bool,
    pub occurred_at: DateTime<Utc>,
    /// Record the membership but start nothing (first load of an audience).
    pub seed: bool,
    #[serde(default)]
    pub batch_id: Option<String>,
}

/// Opens a transaction holding the lock for a customer, following any
/// PyCustomerHub profile merge to the surviving id.
pub(crate) async fn lock_customer(pool: &PgPool, tenant: Uuid, customer: &str) -> Result<(Tx<'static>, String)> {
    let mut id = customer.to_string();
    loop {
        let mut tx = pool.begin().await?;
        lock(&mut tx, tenant, &id).await?;
        // Checked under the lock: a merge of this customer needs the same lock.
        match alias(&mut tx, tenant, &id).await? {
            None => return Ok((tx, id)),
            Some(survivor) => id = survivor,
        }
        tx.rollback().await?;
    }
}

/// The same, for taking data in: refuses someone who was erased. The check is
/// under the lock, so it cannot slip past an erasure in progress.
pub(crate) async fn lock_known(pool: &PgPool, tenant: Uuid, customer: &str) -> Result<(Tx<'static>, String)> {
    let (mut tx, id) = lock_customer(pool, tenant, customer).await?;
    if privacy::is_erased(&mut tx, tenant, customer).await? || privacy::is_erased(&mut tx, tenant, &id).await? {
        return Err(Error::Erased);
    }
    Ok((tx, id))
}

async fn lock(tx: &mut Tx<'_>, tenant: Uuid, customer: &str) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("{tenant}:{customer}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn alias(tx: &mut Tx<'_>, tenant: Uuid, customer: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT customer_id FROM customer_aliases WHERE tenant_id=$1 AND alias_id=$2")
            .bind(tenant)
            .bind(customer)
            .fetch_optional(&mut **tx)
            .await?,
    )
}

pub(crate) fn check_id(what: &str, id: &str) -> Result<()> {
    if id.trim().is_empty() || id.len() > MAX_ID_LEN {
        return Err(Error::Invalid(format!("{what} must be 1 to {MAX_ID_LEN} characters")));
    }
    Ok(())
}

#[derive(Clone)]
pub struct Intake {
    pub pool: PgPool,
    pub clock: Clock,
    /// PyTagShield's salt, so that erasing someone finds the visits it sent
    /// under their scrambled id.
    pub tag_salt: Option<String>,
}

/// One candidate entry, before the journey's rules are applied.
struct Candidate<'a> {
    journey_id: Uuid,
    version: i32,
    graph: &'a Graph,
    customer: &'a str,
    source: &'a str,
    entry_key: &'a str,
    instance_key: &'a str,
    event: Option<Value>,
    vars: Value,
    batch_id: Option<&'a str>,
    /// An operator released this entry, so the entry limit does not apply.
    released: bool,
    seq: i64,
}

#[derive(Serialize, Deserialize)]
struct HeldEntry {
    journey_id: Uuid,
    source: String,
    entry_key: String,
    instance_key: String,
    event: Option<Value>,
    vars: Value,
    batch_id: Option<String>,
}

impl Intake {
    /// A checked event. Input from outside goes through `receive`.
    pub async fn event(&self, tenant: Uuid, event: Event) -> Result<Receipt> {
        check_id("customer_id", &event.customer_id)?;
        check_id("event_type", &event.event_type)?;
        let (mut tx, customer) = lock_known(&self.pool, tenant, &event.customer_id).await?;
        let receipt = self.apply(&mut tx, tenant, &customer, &event).await?;
        tx.commit().await?;
        Ok(receipt)
    }

    async fn apply(&self, tx: &mut Tx<'_>, tenant: Uuid, customer: &str, event: &Event) -> Result<Receipt> {
        let now = self.clock.now();
        let seq: Option<i64> = sqlx::query_scalar(
            "INSERT INTO event_inbox (tenant_id, event_id, customer_id, event_type, occurred_at, data, received_at, batch_id)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT (tenant_id, event_id) DO NOTHING RETURNING seq",
        )
        .bind(tenant)
        .bind(event.event_id)
        .bind(customer)
        .bind(&event.event_type)
        .bind(event.occurred_at)
        .bind(&event.data)
        .bind(now)
        .bind(&event.batch_id)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(seq) = seq else {
            return Ok(Receipt {
                duplicate: true,
                ..Default::default()
            });
        };

        // Only a nudge: the runner decides whether the event really matches.
        // Paused executions are nudged too and look at the inbox on resume.
        let woken = sqlx::query(
            "UPDATE executions SET wake_at=$4 WHERE id IN (SELECT execution_id FROM event_subscriptions
             WHERE tenant_id=$1 AND customer_id=$2 AND event_type=$3)",
        )
        .bind(tenant)
        .bind(customer)
        .bind(&event.event_type)
        .bind(now)
        .execute(&mut **tx)
        .await?
        .rows_affected();

        let audience = (event.event_type == AUDIENCE_ENTERED)
            .then(|| event.data.get("audience_id").and_then(Value::as_str))
            .flatten();
        let published: Vec<(Uuid, i32, Value)> = sqlx::query_as(
            "SELECT v.journey_id, v.version, v.graph FROM journeys j
             JOIN journey_versions v ON v.journey_id=j.id AND v.version=j.published_version
             WHERE j.tenant_id=$1 AND ((v.trigger_kind='event' AND v.trigger_key=$2)
                OR (v.trigger_kind='audience_entered' AND v.trigger_key=$3)) ORDER BY j.name",
        )
        .bind(tenant)
        .bind(&event.event_type)
        .bind(audience)
        .fetch_all(&mut **tx)
        .await?;

        let mut entries = vec![];
        for (journey_id, version, raw) in published {
            let graph = stored_graph(raw)?;
            if let Trigger::JourneyFinished {
                journey_id: after,
                status,
            } = &graph.trigger
            {
                let finished = event.data.get("journey_id").and_then(Value::as_str);
                let how = event.data.get("status").and_then(Value::as_str);
                // Never by its own finish, which would start it over and over.
                if finished != Some(after.to_string().as_str())
                    || *after == journey_id
                    || status.as_deref().is_some_and(|s| Some(s) != how)
                {
                    continue;
                }
            }
            if let Trigger::Event {
                max_event_age_hours: Some(hours),
                ..
            } = &graph.trigger
            {
                let age = now - event.occurred_at;
                if age > Duration::hours(*hours as i64) {
                    entries.push(Entry::NotEligible {
                        journey_id,
                        reason: format!(
                            "the event happened {} hours ago; this journey takes events up to {hours} hours old",
                            age.num_hours()
                        ),
                    });
                    continue;
                }
            }
            if let Trigger::Event { condition: Some(c), .. } = &graph.trigger {
                let mut mentioned = Default::default();
                c.audiences(&mut mentioned);
                let ctx = Context {
                    profile: &Value::Null,
                    event: &event.data,
                    vars: &Value::Null,
                    audiences: &audiences::memberships(tx, tenant, customer, &mentioned).await?,
                    engaged: &Default::default(),
                    now,
                };
                if !c.evaluate(&ctx).result {
                    continue;
                }
            }
            let instance = match graph.trigger.key_path() {
                None => String::new(),
                Some(path) => match key_value(path, &event.data) {
                    Some(k) => k,
                    None => {
                        entries.push(Entry::NotEligible {
                            journey_id,
                            reason: format!("the event has no usable '{}' to key this journey", path.join(" > ")),
                        });
                        continue;
                    }
                },
            };
            entries.push(
                enter(
                    tx,
                    now,
                    tenant,
                    Candidate {
                        journey_id,
                        version,
                        graph: &graph,
                        customer,
                        source: &event.event_type,
                        entry_key: &format!("event:{}", event.event_id),
                        instance_key: &instance,
                        event: Some(event_view(
                            event.event_id,
                            &event.event_type,
                            event.occurred_at,
                            &event.data,
                        )),
                        vars: json!({}),
                        batch_id: event.batch_id.as_deref(),
                        released: false,
                        seq,
                    },
                )
                .await?,
            );
        }
        Ok(Receipt {
            duplicate: false,
            woken,
            entries,
        })
    }

    /// Start a journey directly. `entry_key` makes retries safe.
    pub async fn trigger(
        &self,
        tenant: Uuid,
        journey_id: Uuid,
        customer_id: &str,
        entry_key: &str,
        vars: Value,
    ) -> Result<Entry> {
        check_id("entry_key", entry_key)?;
        self.start(
            tenant,
            journey_id,
            customer_id,
            "api",
            &format!("api:{entry_key}"),
            None,
            vars,
        )
        .await
    }

    /// Starts one journey for one customer, from any route that names the
    /// journey: the API, its own webhook, or its schedule.
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        &self,
        tenant: Uuid,
        journey_id: Uuid,
        customer_id: &str,
        source: &str,
        entry_key: &str,
        event: Option<Value>,
        vars: Value,
    ) -> Result<Entry> {
        check_id("customer_id", customer_id)?;
        if !vars.is_object() {
            return Err(Error::Invalid("vars must be an object".into()));
        }
        let (mut tx, customer) = lock_known(&self.pool, tenant, customer_id).await?;
        let row: Option<(Option<i32>, Option<Value>)> = sqlx::query_as(
            "SELECT j.published_version, v.graph FROM journeys j
             LEFT JOIN journey_versions v ON v.journey_id=j.id AND v.version=j.published_version
             WHERE j.tenant_id=$1 AND j.id=$2",
        )
        .bind(tenant)
        .bind(journey_id)
        .fetch_optional(&mut *tx)
        .await?;
        let (version, graph) = match row {
            None => return Err(Error::NotFound("journey")),
            Some((Some(v), Some(g))) => (v, stored_graph(g)?),
            Some(_) => return Err(Error::Conflict("this journey is not published".into())),
        };
        let seq = last_seq(&mut tx, tenant, &customer).await?;
        let entry = enter(
            &mut tx,
            self.clock.now(),
            tenant,
            Candidate {
                journey_id,
                version,
                graph: &graph,
                customer: &customer,
                source,
                entry_key,
                instance_key: "",
                event,
                vars,
                batch_id: None,
                released: false,
                seq,
            },
        )
        .await?;
        tx.commit().await?;
        Ok(entry)
    }

    /// One audience change from any route: PyReverseETL's incremental sync or
    /// PyCustomerHub directly. Only a real transition starts a journey, so
    /// full refreshes, retries and both routes at once are all harmless.
    pub async fn audience_change(&self, tenant: Uuid, mut change: AudienceChange) -> Result<AudienceOutcome> {
        // Postgres keeps microseconds: a finer time would never equal the stored one.
        change.occurred_at = change.occurred_at.trunc_subsecs(6);
        check_id("profile_id", &change.customer_id)?;
        check_id("audience_id", &change.audience_id)?;
        let (mut tx, customer) = lock_known(&self.pool, tenant, &change.customer_id).await?;
        let now = self.clock.now();
        if !audiences::register(&mut tx, tenant, &change.audience_id, &change.audience_id, "sync", now).await? {
            return Ok(AudienceOutcome::Retired);
        }
        let known: Option<(bool, DateTime<Utc>)> = sqlx::query_as(
            "SELECT is_member, changed_at FROM audience_members WHERE tenant_id=$1 AND audience_id=$2 AND customer_id=$3",
        )
        .bind(tenant)
        .bind(&change.audience_id)
        .bind(&customer)
        .fetch_optional(&mut *tx)
        .await?;
        if known.is_some_and(|(_, at)| change.occurred_at < at) {
            return Ok(AudienceOutcome::Stale);
        }
        // When PyCustomerHub merges a profile away, it ends that profile's
        // membership and enters the survivor at the same instant, and the two
        // rows can come in either order. Here they are one person, who stayed.
        let merged_away = customer != change.customer_id;
        let same_instant = known
            .filter(|(_, at)| *at == change.occurred_at)
            .map(|(member, _)| member);
        if merged_away && !change.entered && same_instant == Some(true) {
            return Ok(AudienceOutcome::Unchanged);
        }
        let was_member = known.is_some_and(|(m, _)| m) || (change.entered && same_instant == Some(false));
        sqlx::query(
            "INSERT INTO audience_members (tenant_id, audience_id, customer_id, is_member, changed_at)
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT (tenant_id, audience_id, customer_id)
             DO UPDATE SET is_member=$4, changed_at=$5",
        )
        .bind(tenant)
        .bind(&change.audience_id)
        .bind(&customer)
        .bind(change.entered)
        .bind(change.occurred_at)
        .execute(&mut *tx)
        .await?;
        // Whether the survivor is still in is in the survivor's own row, so the
        // end of the old profile starts and ends nothing.
        let outcome = if was_member == change.entered || (merged_away && !change.entered) {
            AudienceOutcome::Unchanged
        } else if change.seed {
            AudienceOutcome::Seeded
        } else {
            let event = Event {
                event_id: Uuid::new_v4(),
                event_type: if change.entered {
                    AUDIENCE_ENTERED
                } else {
                    AUDIENCE_EXITED
                }
                .into(),
                customer_id: customer.clone(),
                occurred_at: change.occurred_at,
                data: json!({"audience_id": change.audience_id}),
                batch_id: change.batch_id,
            };
            AudienceOutcome::Changed(self.apply(&mut tx, tenant, &customer, &event).await?)
        };
        tx.commit().await?;
        Ok(outcome)
    }

    /// PyCustomerHub folded `merged` into `survivor`. Executions follow the
    /// person; if both were in the same journey, the survivor's one stays.
    pub async fn merge_customers(&self, tenant: Uuid, merged: &str, survivor: &str) -> Result<()> {
        check_id("profile_id", survivor)?;
        check_id("merged_profile_id", merged)?;
        let now = self.clock.now();
        let survivor = loop {
            let resolved: Option<String> =
                sqlx::query_scalar("SELECT customer_id FROM customer_aliases WHERE tenant_id=$1 AND alias_id=$2")
                    .bind(tenant)
                    .bind(survivor)
                    .fetch_optional(&self.pool)
                    .await?;
            let target = resolved.unwrap_or_else(|| survivor.to_string());
            if target == merged {
                return Ok(());
            }
            let mut tx = self.pool.begin().await?;
            // Fixed order, so two merges of the same pair cannot deadlock.
            let mut ids = [merged, target.as_str()];
            ids.sort();
            for id in ids {
                lock(&mut tx, tenant, id).await?;
            }
            if alias(&mut tx, tenant, &target).await?.is_some() {
                tx.rollback().await?;
                continue;
            }
            sqlx::query("UPDATE customer_aliases SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2")
                .bind(tenant)
                .bind(merged)
                .bind(&target)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO customer_aliases VALUES ($1,$2,$3) ON CONFLICT (tenant_id, alias_id) DO UPDATE SET customer_id=$3",
            )
            .bind(tenant)
            .bind(merged)
            .bind(&target)
            .execute(&mut *tx)
            .await?;
            let doubled = "SELECT m.id FROM executions m JOIN executions s ON s.journey_id=m.journey_id
                AND s.instance_key=m.instance_key AND s.tenant_id=m.tenant_id
                WHERE m.tenant_id=$1 AND m.customer_id=$2 AND s.customer_id=$3
                AND m.status IN ('pending','running','waiting','paused')
                AND s.status IN ('pending','running','waiting','paused')";
            for sql in [
                format!("UPDATE outbox_messages SET status='cancelled', finished_at=$4, detail='{{\"reason\":\"profile_merged\"}}'
                         WHERE status='queued' AND execution_id IN ({doubled})"),
                format!("DELETE FROM event_subscriptions WHERE execution_id IN ({doubled}) AND $4::timestamptz IS NOT NULL"),
                format!("UPDATE executions SET status='exited', exit_reason='profile_merged', wake_at=NULL, lease_token=NULL,
                         finished_at=$4, updated_at=$4 WHERE id IN ({doubled})"),
            ] {
                sqlx::query(&sql).bind(tenant).bind(merged).bind(&target).bind(now).execute(&mut *tx).await?;
            }
            for sql in [
                // A worker holding the old id must not commit: drop its lease.
                // Entry keys can clash, and the old one is only history now.
                "UPDATE executions SET customer_id=$3, lease_token=NULL, lease_until=NULL,
                 entry_key=CASE WHEN entry_key LIKE 'api:%' THEN entry_key || ':merged:' || $2 ELSE entry_key END
                 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE archived_executions SET customer_id=$3,
                 entry_key=CASE WHEN entry_key LIKE 'api:%' THEN entry_key || ':merged:' || $2 ELSE entry_key END
                 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE archived_messages SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE event_subscriptions SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE event_inbox SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE outbox_messages SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE quarantine SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE suppressed_addresses SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE devices SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE conversations SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE analytics_events SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2",
                "UPDATE analytics_identities SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2",
                // Both people's decisions now apply to the one profile.
                "INSERT INTO consent_state SELECT tenant_id, subject_id, $3, record, latest_revision, needs_reconciliation, updated_at
                 FROM consent_state WHERE tenant_id=$1 AND (customer_id=$2 OR (customer_id IS NULL AND subject_id=$2))
                 ON CONFLICT (tenant_id, subject_id) DO UPDATE SET customer_id=$3",
                "INSERT INTO processing_restrictions SELECT tenant_id, $3, scope, request_id, created_at
                 FROM processing_restrictions WHERE tenant_id=$1 AND customer_id=$2 ON CONFLICT DO NOTHING",
                "UPDATE audience_members a SET customer_id=$3 WHERE tenant_id=$1 AND customer_id=$2 AND NOT EXISTS
                 (SELECT 1 FROM audience_members s WHERE s.tenant_id=$1 AND s.customer_id=$3 AND s.audience_id=a.audience_id)",
                // A refusal by either of them stands.
                "INSERT INTO channel_permissions SELECT tenant_id, $3, channel, allowed, source, decided_at
                 FROM channel_permissions WHERE tenant_id=$1 AND customer_id=$2
                 ON CONFLICT (tenant_id, customer_id, channel) DO UPDATE SET allowed=false, source=EXCLUDED.source,
                    decided_at=EXCLUDED.decided_at WHERE channel_permissions.allowed AND NOT EXCLUDED.allowed",
                // Here too a "no" from either of them stands.
                "INSERT INTO topic_choices SELECT tenant_id, $3, topic, wanted, source, decided_at
                 FROM topic_choices WHERE tenant_id=$1 AND customer_id=$2
                 ON CONFLICT (tenant_id, customer_id, topic) DO UPDATE SET wanted=false, source=EXCLUDED.source,
                    decided_at=EXCLUDED.decided_at WHERE topic_choices.wanted AND NOT EXCLUDED.wanted",
                "INSERT INTO customers SELECT tenant_id, $3, profile, changed_at, archived, updated_at
                 FROM customers WHERE tenant_id=$1 AND customer_id=$2 ON CONFLICT DO NOTHING",
            ] {
                sqlx::query(sql).bind(tenant).bind(merged).bind(&target).execute(&mut *tx).await?;
            }
            for table in [
                "audience_members",
                "processing_restrictions",
                "channel_permissions",
                "topic_choices",
                "customers",
            ] {
                sqlx::query(&format!("DELETE FROM {table} WHERE tenant_id=$1 AND customer_id=$2"))
                    .bind(tenant)
                    .bind(merged)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            break target;
        };
        tracing::info!(%tenant, %survivor, "customer merge applied");
        Ok(())
    }

    /// Lets in a customer who was held by the entry limit.
    pub(crate) async fn release_entry(&self, tenant: Uuid, customer_id: &str, held: Value) -> Result<Entry> {
        let held: HeldEntry = serde_json::from_value(held)
            .map_err(|e| Error::Invalid(format!("the payload is not a valid entry: {e}")))?;
        let (mut tx, customer) = lock_customer(&self.pool, tenant, customer_id).await?;
        let (version, raw): (i32, Value) = sqlx::query_as(
            "SELECT v.version, v.graph FROM journeys j JOIN journey_versions v ON v.journey_id=j.id AND v.version=j.published_version
             WHERE j.tenant_id=$1 AND j.id=$2",
        )
        .bind(tenant)
        .bind(held.journey_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::Conflict("this journey is no longer published".into()))?;
        let seq = last_seq(&mut tx, tenant, &customer).await?;
        let entry = enter(
            &mut tx,
            self.clock.now(),
            tenant,
            Candidate {
                journey_id: held.journey_id,
                version,
                graph: &stored_graph(raw)?,
                customer: &customer,
                source: &held.source,
                entry_key: &held.entry_key,
                instance_key: &held.instance_key,
                event: held.event,
                vars: held.vars,
                batch_id: held.batch_id.as_deref(),
                released: true,
                seq,
            },
        )
        .await?;
        tx.commit().await?;
        Ok(entry)
    }

    /// Removes everything held about a customer. Returns executions deleted.
    ///
    /// Covers the tenant's sandboxes too, in case someone tested with a real id.
    pub async fn erase_customer(&self, tenant: Uuid, customer_id: &str, actor: &str) -> Result<u64> {
        let sandboxes: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM sandboxes WHERE tenant_id=$1")
            .bind(tenant)
            .fetch_all(&self.pool)
            .await?;
        for id in sandboxes {
            self.erase_in(id, customer_id, actor).await?;
            sqlx::query("DELETE FROM sandbox_customers WHERE sandbox_id=$1 AND customer_id=$2")
                .bind(id)
                .bind(customer_id)
                .execute(&self.pool)
                .await?;
        }
        self.erase_in(tenant, customer_id, actor).await
    }

    async fn erase_in(&self, tenant: Uuid, customer_id: &str, actor: &str) -> Result<u64> {
        check_id("customer_id", customer_id)?;
        let (mut tx, customer) = lock_customer(&self.pool, tenant, customer_id).await?;
        // A consent subject is a person too: later consent events are ignored.
        // So are the visitor ids known to be them.
        let mut ids = privacy::ids_of(&mut tx, tenant, &customer).await?;
        if let Some(salt) = &self.tag_salt {
            let scrambled = privacy::scrambled_ids_of(&mut tx, tenant, salt, &customer, &ids).await?;
            // Wait for events of theirs that are being stored, and make the
            // next ones wait for the fingerprints.
            for id in &scrambled {
                lock(&mut tx, tenant, id).await?;
            }
            let visits = privacy::not_of_others(&mut tx, tenant, &scrambled, &ids).await?;
            sqlx::query(
                "DELETE FROM analytics_events WHERE tenant_id=$1 AND customer_id IS NULL AND anonymous_id=ANY($2)",
            )
            .bind(tenant)
            .bind(&visits)
            .execute(&mut *tx)
            .await?;
            ids.extend(visits);
        }
        privacy::remember_erased(&mut tx, tenant, &ids, self.clock.now()).await?;
        // Steps, subscriptions and messages go with their execution.
        let executions = sqlx::query("DELETE FROM executions WHERE tenant_id=$1 AND customer_id=$2")
            .bind(tenant)
            .bind(&customer)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        for sql in [
            "DELETE FROM event_inbox WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM audience_members WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM archived_executions WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM archived_audience_members WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM devices WHERE tenant_id=$1 AND customer_id=$2",
            // Webhook items not processed yet, or that never could be.
            "DELETE FROM channel_events e USING conversations c WHERE c.tenant_id=$1 AND c.customer_id=$2 AND e.tenant_id=$1
                AND e.payload IS NOT NULL AND (c.contact IN (e.payload #>> '{message,from}', e.payload->>'recipient_id')
                    OR c.contact_user_id IN (e.payload #>> '{message,from_user_id}', e.payload->>'recipient_user_id'))",
            // Messages, notes and proposals go with it.
            "DELETE FROM conversations WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM analytics_events WHERE tenant_id=$1 AND (customer_id=$2 OR (customer_id IS NULL AND anonymous_id=$2))",
            "DELETE FROM analytics_identities WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM consent_state WHERE tenant_id=$1 AND (customer_id=$2 OR subject_id=$2)",
            "DELETE FROM processing_restrictions WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM customers WHERE tenant_id=$1 AND customer_id=$2",
            // What stays is a fingerprint nobody can be found by.
            "UPDATE suppressed_addresses SET customer_id=NULL, message_id=NULL, detail=NULL WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM channel_permissions WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM topic_choices WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM journey_signals WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM variant_assignments WHERE tenant_id=$1 AND customer_id=$2",
            "DELETE FROM quarantine WHERE tenant_id=$1 AND (customer_id=$2 OR customer_id IN
                (SELECT alias_id FROM customer_aliases WHERE tenant_id=$1 AND customer_id=$2))",
            "DELETE FROM customer_aliases WHERE tenant_id=$1 AND customer_id=$2",
        ] {
            sqlx::query(sql).bind(tenant).bind(&customer).execute(&mut *tx).await?;
        }
        // The audit entry deliberately does not name the person.
        audit(
            &mut tx,
            self.clock.now(),
            tenant,
            actor,
            "customer.erase",
            "customer",
            json!({"executions": executions}),
        )
        .await?;
        tx.commit().await?;
        Ok(executions)
    }
}

pub(crate) fn stored_graph(raw: Value) -> Result<Graph> {
    serde_json::from_value(raw).map_err(|e| Error::Invalid(format!("stored journey version is unreadable: {e}")))
}

pub(crate) fn event_view(id: Uuid, event_type: &str, occurred_at: DateTime<Utc>, data: &Value) -> Value {
    json!({"event_id": id, "event_type": event_type, "occurred_at": occurred_at, "data": data})
}

pub(crate) async fn last_seq(tx: &mut Tx<'_>, tenant: Uuid, customer: &str) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT COALESCE(MAX(seq),0) FROM event_inbox WHERE tenant_id=$1 AND customer_id=$2")
            .bind(tenant)
            .bind(customer)
            .fetch_one(&mut **tx)
            .await?,
    )
}

async fn enter(tx: &mut Tx<'_>, now: DateTime<Utc>, tenant: Uuid, c: Candidate<'_>) -> Result<Entry> {
    let journey_id = c.journey_id;
    let existing: Option<Uuid> =
        // Archived runs count: an event repeated months later is still a repeat.
        sqlx::query_scalar(
            "SELECT id FROM executions WHERE journey_id=$1 AND customer_id=$2 AND entry_key=$3
             UNION ALL SELECT id FROM archived_executions WHERE journey_id=$1 AND customer_id=$2 AND entry_key=$3 LIMIT 1",
        )
            .bind(journey_id)
            .bind(c.customer)
            .bind(c.entry_key)
            .fetch_optional(&mut **tx)
            .await?;
    if let Some(execution_id) = existing {
        return Ok(Entry::Duplicate {
            journey_id,
            execution_id,
        });
    }

    if privacy::restrictions(tx, tenant, c.customer)
        .await?
        .iter()
        .any(|s| privacy::stops_everything(s))
    {
        return Ok(Entry::NotEligible {
            journey_id,
            reason: "processing of this customer's data is restricted".into(),
        });
    }

    let (total, active, last_left): (i64, i64, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE finished_at IS NULL), max(finished_at) FROM (
            SELECT finished_at FROM executions WHERE journey_id=$1 AND customer_id=$2 AND instance_key=$3
            UNION ALL SELECT finished_at FROM archived_executions WHERE journey_id=$1 AND customer_id=$2 AND instance_key=$3) x",
    )
    .bind(journey_id)
    .bind(c.customer)
    .bind(c.instance_key)
    .fetch_one(&mut **tx)
    .await?;
    let refusal = match c.graph.reentry {
        Reentry::Once if total > 0 => Some("already entered, and this journey allows one entry"),
        Reentry::AfterExit { .. } if active > 0 => Some("already in this journey"),
        Reentry::AfterExit { cooldown_seconds }
            if last_left.is_some_and(|t| now < t + Duration::seconds(cooldown_seconds)) =>
        {
            Some("left this journey too recently")
        }
        _ => None,
    };
    if let Some(reason) = refusal {
        return Ok(Entry::NotEligible {
            journey_id,
            reason: reason.into(),
        });
    }

    if c.graph
        .holdout_percent
        .is_some_and(|p| held_out(p, c.customer, journey_id))
    {
        sqlx::query(
            "INSERT INTO analytics_events (tenant_id, event_id, origin, event_name, occurred_at, received_at, customer_id, source,
                journey_id, journey_version, batch_id)
             VALUES ($1,$2,'pyoutreach','journey.held_out',$3,$3,$4,'journey',$5,$6,$7) ON CONFLICT DO NOTHING",
        )
        .bind(tenant)
        .bind(format!("journey:{journey_id}:{}:held_out:{}", c.version, c.customer))
        .bind(now)
        .bind(c.customer)
        .bind(journey_id)
        .bind(c.version)
        .bind(c.batch_id)
        .execute(&mut **tx)
        .await?;
        return Ok(Entry::HeldOut { journey_id });
    }

    if let Some(limit) = c.graph.entry_limit.filter(|_| !c.released) {
        // Serialises entries to this journey only, so the count is exact.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 1))")
            .bind(journey_id.to_string())
            .execute(&mut **tx)
            .await?;
        let recent: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM executions WHERE tenant_id=$1 AND journey_id=$2 AND created_at > $3",
        )
        .bind(tenant)
        .bind(journey_id)
        .bind(now - Duration::seconds(limit.window_seconds))
        .fetch_one(&mut **tx)
        .await?;
        if recent >= limit.max_entries {
            let problem = Problem {
                code: "entry_limit".into(),
                message: format!(
                    "more than {} customers entered within {} seconds",
                    limit.max_entries, limit.window_seconds
                ),
            };
            let held = HeldEntry {
                journey_id,
                source: c.source.into(),
                entry_key: c.entry_key.into(),
                instance_key: c.instance_key.into(),
                event: c.event,
                vars: c.vars,
                batch_id: c.batch_id.map(String::from),
            };
            sqlx::query(
                "INSERT INTO quarantine (id, tenant_id, source, kind, dedupe_key, customer_id, payload, problems, created_at)
                 VALUES ($1,$2,$3,'entry',$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING",
            )
            .bind(Uuid::new_v4())
            .bind(tenant)
            .bind(c.source)
            .bind(format!("{journey_id}:{}:{}", c.customer, c.entry_key))
            .bind(c.customer)
            .bind(json!(held))
            .bind(json!([problem]))
            .bind(now)
            .execute(&mut **tx)
            .await?;
            return Ok(Entry::Held { journey_id });
        }
    }

    let execution_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO executions (id, tenant_id, journey_id, version, customer_id, entry_source, entry_key, instance_key,
            status, current_node, vars, event, node_seq, prev_node_seq, consumed_seq, wake_at, created_at, updated_at, batch_id)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'pending',$9,$10,$11,$12,$12,$12,$13,$13,$13,$14)",
    )
    .bind(execution_id)
    .bind(tenant)
    .bind(journey_id)
    .bind(c.version)
    .bind(c.customer)
    .bind(c.source)
    .bind(c.entry_key)
    .bind(c.instance_key)
    .bind(&c.graph.entry)
    .bind(c.vars)
    .bind(c.event)
    .bind(c.seq)
    .bind(now)
    .bind(c.batch_id)
    .execute(&mut **tx)
    .await?;
    Ok(Entry::Entered {
        journey_id,
        execution_id,
    })
}
