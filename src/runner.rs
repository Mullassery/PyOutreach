//! Moves executions forward.
//!
//! A worker claims due executions with a lease, then commits one node per
//! transaction: the history entry, the outgoing message, the event
//! subscriptions and the new position land together or not at all. Each
//! commit checks the lease token, so a worker that stalled and lost its lease
//! cannot write. A crash anywhere leaves the last committed position, and
//! another worker continues from there once the lease runs out.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;
use tracing::Instrument as _;
use uuid::Uuid;

use crate::clock::Clock;
use crate::condition::Context;
use crate::graph::{choose_branch, key_value, Channel, Graph, Node, NodeKind, Purpose, Reached, JOURNEY_FINISHED};
use crate::intake::{event_view, last_seq, lock_customer, stored_graph, Event, Intake};
use crate::quality::settings;
use crate::timing::Ends;
use crate::{audiences, privacy, Error, Tx};

/// Longest answer a webhook step keeps.
const MAX_ANSWER: usize = 64 * 1024;
const WEBHOOK_TIMEOUT_SECONDS: u64 = 15;
/// Journeys that start one another as they finish stop after this many.
pub const MAX_CHAIN: i32 = 20;

pub const LEASE_SECONDS: i64 = 60;
/// Claims without progress before an execution is marked failed.
pub const MAX_ATTEMPTS: i32 = 8;
/// Backstop against a journey that loops for years.
const MAX_STEPS: i32 = 10_000;
/// Nodes run per claim before yielding to other executions.
const STEPS_PER_CLAIM: usize = 100;
const MESSAGE_LIFETIME_HOURS: i32 = 24;
/// For what another system's outage holds up: about a day.
const MAX_WAITS: i32 = 74;

/// Where conditions read the customer from. PyOutreach keeps no copy.
#[async_trait]
pub trait ProfileSource: Send + Sync {
    /// Profile mixins, or null when the customer has no profile.
    async fn profile(&self, tenant: Uuid, customer: &str) -> anyhow::Result<Value>;
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Claim {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub customer_id: String,
    pub journey_id: Uuid,
    pub version: i32,
    pub lease_token: Uuid,
    pub attempts: i32,
    pub last_error: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct State {
    customer_id: String,
    current_node: String,
    instance_key: String,
    step_no: i32,
    vars: Value,
    event: Option<Value>,
    node_seq: i64,
    prev_node_seq: i64,
    consumed_seq: i64,
    deadline: Option<DateTime<Utc>>,
    ready_at: Option<DateTime<Utc>>,
}

type Queued = (&'static str, String, &'static str);
/// Execution, tenant, customer, journey, status, reason, when, chain depth.
type Signal = (Uuid, Uuid, String, Uuid, String, Option<String>, DateTime<Utc>, i32);

enum Outcome {
    Advance {
        next: String,
        detail: Value,
        consumed: Option<(i64, Value)>,
        message: Option<Queued>,
        /// Replaces the execution's variables.
        vars: Option<Value>,
    },
    Wait {
        deadline: DateTime<Utc>,
        events: BTreeSet<String>,
        detail: Value,
        /// Sent as the wait begins, for a message the journey waits on.
        message: Option<Queued>,
    },
    /// The step's own wait, before it runs.
    Hold { until: DateTime<Utc>, detail: Value },
    Finish {
        status: &'static str,
        reason: Option<String>,
    },
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Step {
    Advanced,
    /// Waiting, finished, or taken over by someone else: nothing more to do.
    Stopped,
}

#[derive(Debug, thiserror::Error)]
pub enum StepError {
    /// Worth trying again later.
    #[error("{0}")]
    Retry(String),
    #[error("{0}")]
    Permanent(String),
}

impl From<Error> for StepError {
    fn from(e: Error) -> Self {
        match e {
            Error::Db(e) => StepError::Retry(e.to_string()),
            e => StepError::Permanent(e.to_string()),
        }
    }
}
impl From<sqlx::Error> for StepError {
    fn from(e: sqlx::Error) -> Self {
        Error::from(e).into()
    }
}

/// Which rows a worker may touch. Live workers never see a sandbox.
#[derive(Debug, Clone, Copy, Default)]
pub enum Scope {
    #[default]
    Live,
    Sandbox(Uuid),
}

impl Scope {
    /// Bound as one nullable parameter: `sandbox = ($n IS NOT NULL) AND ...`.
    pub(crate) fn sandbox(self) -> Option<Uuid> {
        match self {
            Scope::Live => None,
            Scope::Sandbox(id) => Some(id),
        }
    }
}

#[derive(Clone)]
pub struct Runner {
    pub pool: PgPool,
    pub clock: Clock,
    pub profiles: Arc<dyn ProfileSource>,
    pub scope: Scope,
}

impl Runner {
    /// Claims and runs one batch. Returns how many executions were claimed.
    pub async fn run_due(&self, limit: i64) -> crate::Result<usize> {
        let signalled = self.signal_finished(limit).await?
            + crate::schedules::run_due(&self.pool, &self.clock, self.scope, 5).await?;
        let claims = self.claim(limit).await?;
        let n = claims.len();
        // Separate tasks: one bad execution, even a panic, cannot hold up others.
        let tasks: Vec<_> = claims
            .into_iter()
            .map(|c| {
                let runner = self.clone();
                let id = c.id;
                let span = crate::telemetry::work("take a journey further", id);
                (id, tokio::spawn(async move { runner.drive(c).await }.instrument(span)))
            })
            .collect();
        for (execution, task) in tasks {
            if let Err(e) = task.await {
                tracing::error!(%execution, error = %e, "execution task crashed; it will be retried when its lease ends");
            }
        }
        Ok(n + signalled)
    }

    /// Offers customers who finished a journey to the journeys that follow it.
    /// The event id comes from the execution, so doing this twice is harmless.
    ///
    /// No transaction is held while the journeys are offered the event:
    /// that takes connections of its own, and holding one here while waiting
    /// for them can starve a small pool. Two workers may offer the same
    /// signal; intake keeps the event only once.
    async fn signal_finished(&self, limit: i64) -> crate::Result<usize> {
        let due: Vec<Signal> = sqlx::query_as(
            "SELECT s.execution_id, s.tenant_id, s.customer_id, s.journey_id, s.status, s.exit_reason, s.finished_at,
                CASE WHEN e.event->>'event_type' = 'journey.finished'
                     THEN COALESCE((e.event->'data'->>'depth')::int, 0) + 1 ELSE 1 END
             FROM journey_signals s LEFT JOIN executions e ON e.id = s.execution_id
             WHERE s.sandbox = ($1::uuid IS NOT NULL) AND ($1::uuid IS NULL OR s.tenant_id = $1)
             ORDER BY s.finished_at LIMIT $2",
        )
        .bind(self.scope.sandbox())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let intake = Intake {
            pool: self.pool.clone(),
            clock: self.clock.clone(),
            tag_salt: None,
        };
        let mut handled = 0;
        for (execution, tenant, customer, journey, status, reason, at, depth) in &due {
            if *depth > MAX_CHAIN {
                tracing::warn!(%execution, "{MAX_CHAIN} journeys started one another in a row; not starting another");
                sqlx::query("DELETE FROM journey_signals WHERE execution_id=$1")
                    .bind(execution)
                    .execute(&self.pool)
                    .await?;
                handled += 1;
                continue;
            }
            use sha2::Digest;
            let digest = sha2::Sha256::digest(format!("finished:{execution}"));
            let id = uuid::Builder::from_custom_bytes(digest[..16].try_into().expect("16 bytes")).into_uuid();
            let event = Event {
                event_id: id,
                event_type: JOURNEY_FINISHED.into(),
                customer_id: customer.clone(),
                occurred_at: *at,
                data: json!({"journey_id": journey, "execution_id": execution, "status": status, "exit_reason": reason, "depth": depth}),
                batch_id: None,
            };
            match intake.event(*tenant, event).await {
                Ok(_) | Err(Error::Erased) => {}
                Err(e) => {
                    tracing::warn!(%execution, error = %e, "could not start the journeys that follow; will try again");
                    continue;
                }
            }
            sqlx::query("DELETE FROM journey_signals WHERE execution_id=$1")
                .bind(execution)
                .execute(&self.pool)
                .await?;
            handled += 1;
        }
        // Failures wait for the next round, so they are not counted as done.
        Ok(handled)
    }

    pub async fn claim(&self, limit: i64) -> crate::Result<Vec<Claim>> {
        let now = self.clock.now();
        Ok(sqlx::query_as(
            "UPDATE executions SET lease_token=gen_random_uuid(), lease_until=$2, attempts=attempts+1
             WHERE id IN (
                SELECT id FROM executions
                WHERE status IN ('pending','running','waiting') AND wake_at <= $1
                  AND (lease_until IS NULL OR lease_until < $1)
                  AND sandbox = ($4::uuid IS NOT NULL) AND ($4::uuid IS NULL OR tenant_id = $4)
                ORDER BY wake_at LIMIT $3 FOR UPDATE SKIP LOCKED)
             RETURNING id, tenant_id, customer_id, journey_id, version, lease_token, attempts, last_error",
        )
        .bind(now)
        .bind(now + Duration::seconds(LEASE_SECONDS))
        .bind(limit)
        .bind(self.scope.sandbox())
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn drive(&self, claim: Claim) {
        if let Err(e) = self.try_drive(&claim).await {
            let permanent = matches!(e, StepError::Permanent(_));
            tracing::warn!(execution = %claim.id, attempt = claim.attempts, permanent, error = %e, "step failed");
            if let Err(e) = self.record_failure(&claim, &e.to_string(), permanent).await {
                // The lease will run out and someone will try again.
                tracing::error!(execution = %claim.id, error = %e, "could not record the failure");
            }
        }
    }

    async fn try_drive(&self, claim: &Claim) -> Result<(), StepError> {
        // A step that stops its worker, and so leaves no error, gets fewer.
        let most = match claim.last_error {
            Some(_) => MAX_WAITS,
            None => MAX_ATTEMPTS,
        };
        if claim.attempts > most {
            let last = claim.last_error.as_deref().unwrap_or("the worker stopped each time");
            return Err(StepError::Permanent(format!("gave up after {most} attempts: {last}")));
        }
        let raw: Value = sqlx::query_scalar("SELECT graph FROM journey_versions WHERE journey_id=$1 AND version=$2")
            .bind(claim.journey_id)
            .bind(claim.version)
            .fetch_one(&self.pool)
            .await?;
        let graph = stored_graph(raw)?;
        for _ in 0..STEPS_PER_CLAIM {
            if self.step(claim, &graph).await? == Step::Stopped {
                return Ok(());
            }
        }
        // Long chain: hand back, still due, so others get a turn.
        sqlx::query("UPDATE executions SET lease_token=NULL, lease_until=NULL WHERE id=$1 AND lease_token=$2")
            .bind(claim.id)
            .bind(claim.lease_token)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Runs the current node once and commits the result.
    pub async fn step(&self, claim: &Claim, graph: &Graph) -> Result<Step, StepError> {
        // The profile is fetched before the transaction opens, so a slow
        // PyCustomerHub never holds a database lock.
        let current: Option<String> =
            sqlx::query_scalar("SELECT current_node FROM executions WHERE id=$1 AND lease_token=$2")
                .bind(claim.id)
                .bind(claim.lease_token)
                .fetch_optional(&self.pool)
                .await?;
        let Some(current) = current else {
            return Ok(Step::Stopped);
        };
        let node = graph
            .node(&current)
            .ok_or_else(|| StepError::Permanent(format!("step '{current}' is not in version {}", claim.version)))?;
        let profile = if node.needs_profile() {
            self.profiles
                .profile(claim.tenant_id, &claim.customer_id)
                .await
                .map_err(|e| StepError::Retry(format!("customer profile unavailable: {e:#}")))?
        } else {
            Value::Null
        };

        let now = self.clock.now();
        // A call to another system happens outside the transaction too, and
        // only once the step's own wait is over.
        let called = match &node.kind {
            NodeKind::Webhook { .. } => {
                let peek: Option<State> = sqlx::query_as(&format!(
                    "SELECT {STATE} FROM executions WHERE id=$1 AND lease_token=$2"
                ))
                .bind(claim.id)
                .bind(claim.lease_token)
                .fetch_optional(&self.pool)
                .await?;
                match peek {
                    Some(p) if self.wait_over(node, &p, &profile, now) => {
                        match self.call(claim, node, &p, &profile).await? {
                            Called::Later(wait, why) => {
                                self.put_off(claim, now + wait, &why).await?;
                                return Ok(Step::Stopped);
                            }
                            called => Some((p.step_no, called)),
                        }
                    }
                    _ => None,
                }
            }
            _ => None,
        };

        let (mut tx, customer) = lock_customer(&self.pool, claim.tenant_id, &claim.customer_id).await?;
        let state: Option<State> = sqlx::query_as(&format!(
            "SELECT {STATE} FROM executions WHERE id=$1 AND lease_token=$2 FOR UPDATE"
        ))
        .bind(claim.id)
        .bind(claim.lease_token)
        .fetch_optional(&mut *tx)
        .await?;
        // Lease lost, paused, cancelled, merged or erased since the claim.
        let Some(state) = state.filter(|s| s.customer_id == customer && s.current_node == node.id) else {
            return Ok(Step::Stopped);
        };
        if state.step_no >= MAX_STEPS {
            return Err(StepError::Permanent(format!("stopped after {MAX_STEPS} steps")));
        }
        // Its own wait first: begun once, then honoured.
        if let Some(w) = node.wait.as_ref().filter(|w| !w.is_empty()) {
            match state.ready_at {
                Some(t) if t > now => {
                    let step = self
                        .commit(
                            &mut tx,
                            claim,
                            node,
                            &state,
                            Outcome::Hold {
                                until: t,
                                detail: Value::Null,
                            },
                            now,
                        )
                        .await?;
                    tx.commit().await?;
                    return Ok(step);
                }
                Some(_) => {}
                None => {
                    let (ends, why) = self
                        .wait_end(
                            w,
                            node,
                            &root(&state, &profile),
                            &profile,
                            claim.tenant_id,
                            &customer,
                            now,
                        )
                        .await?;
                    let until = match ends {
                        Ends::At(t) => t,
                        Ends::NoDate(_) => now,
                    };
                    sqlx::query("UPDATE executions SET ready_at=$2 WHERE id=$1")
                        .bind(claim.id)
                        .bind(until)
                        .execute(&mut *tx)
                        .await?;
                    // A best time was not known before the claim, so a
                    // webhook was not called for it: come back for that.
                    if until > now || w.best_time.is_some() {
                        let hold = Outcome::Hold {
                            until: until.max(now),
                            detail: why,
                        };
                        let step = self.commit(&mut tx, claim, node, &state, hold, now).await?;
                        tx.commit().await?;
                        return Ok(step);
                    }
                }
            }
        }
        if let NodeKind::Webhook { .. } = &node.kind {
            // Called for an earlier position: someone else moved it on.
            if called.as_ref().is_none_or(|(step_no, _)| *step_no != state.step_no) {
                return Ok(Step::Stopped);
            }
        }

        let mut mentioned = BTreeSet::new();
        node.kind.conditions().iter().for_each(|c| c.audiences(&mut mentioned));
        let audiences = audiences::memberships(&mut tx, claim.tenant_id, &customer, &mentioned).await?;
        let outcome = self
            .evaluate(
                &mut tx,
                claim,
                graph,
                node,
                &state,
                &profile,
                &audiences,
                now,
                called.map(|c| c.1),
            )
            .await?;
        let step = self.commit(&mut tx, claim, node, &state, outcome, now).await?;
        tx.commit().await?;
        Ok(step)
    }

    #[allow(clippy::too_many_arguments)]
    async fn evaluate(
        &self,
        tx: &mut Tx<'_>,
        claim: &Claim,
        graph: &Graph,
        node: &Node,
        state: &State,
        profile: &Value,
        audiences: &HashSet<String>,
        now: DateTime<Utc>,
        called: Option<Called>,
    ) -> Result<Outcome, StepError> {
        let go = |next: &str, detail: Value| Outcome::Advance {
            next: next.into(),
            detail,
            consumed: None,
            message: None,
            vars: None,
        };
        let event_data = state.event.as_ref().and_then(|e| e.get("data")).unwrap_or(&Value::Null);
        Ok(match &node.kind {
            NodeKind::Delay { wait, next } => {
                let mut why = Value::Null;
                let deadline = match state.deadline {
                    Some(d) => d,
                    None => {
                        let (ends, w) = self
                            .wait_end(
                                wait,
                                node,
                                &root(state, profile),
                                profile,
                                claim.tenant_id,
                                &state.customer_id,
                                now,
                            )
                            .await?;
                        why = w;
                        match ends {
                            Ends::At(t) => t,
                            Ends::NoDate(why) => return Ok(go(next, json!({"no_wait": why}))),
                        }
                    }
                };
                if now >= deadline {
                    go(next, json!({"waited_until": deadline}))
                } else {
                    let mut detail = json!({"until": deadline});
                    if let Value::Object(more) = why {
                        detail.as_object_mut().expect("an object").extend(more);
                    }
                    Outcome::Wait {
                        deadline,
                        events: BTreeSet::new(),
                        detail,
                        message: None,
                    }
                }
            }
            NodeKind::Condition {
                condition,
                if_true,
                if_false,
            } => {
                let mut asked = vec![];
                condition.engagements(&mut asked);
                let mut engaged = HashSet::new();
                for e in asked {
                    if engagement(tx, claim, &state.customer_id, e, now).await? {
                        engaged.insert(e.key());
                    }
                }
                let trace = condition.evaluate(&Context {
                    profile,
                    event: event_data,
                    vars: &state.vars,
                    audiences,
                    engaged: &engaged,
                    now,
                });
                let next = if trace.result { if_true } else { if_false };
                go(next, json!({"result": trace.result, "trace": trace}))
            }
            NodeKind::Split { branches } => {
                let b = choose_branch(branches, &state.customer_id, &node.id)
                    .ok_or_else(|| StepError::Permanent("the split has no weighted branch".into()))?;
                go(&b.next, json!({"weight": b.weight}))
            }
            NodeKind::WaitForEvent {
                branches,
                timeout_seconds,
                on_timeout,
                late_minutes,
            } => {
                // With a late window the stored deadline is the timeout plus
                // the window; events must have happened by the timeout itself.
                let late = Duration::minutes(*late_minutes as i64);
                let deadline = state
                    .deadline
                    .unwrap_or(now + Duration::seconds(*timeout_seconds) + late);
                let cutoff = deadline - late;
                let events: BTreeSet<String> = branches.iter().map(|b| b.event_type.clone()).collect();
                // Looks back to when the previous step began, so a purchase
                // landing between "send" and "wait" counts; never reuses an
                // event. Arrival time decides, so a late worker cannot turn a
                // missed deadline into a match.
                let candidates: Vec<(i64, Uuid, String, DateTime<Utc>, Value)> = sqlx::query_as(
                    "SELECT seq, event_id, event_type, occurred_at, data FROM event_inbox
                     WHERE tenant_id=$1 AND customer_id=$2 AND event_type=ANY($3) AND seq > $4 AND received_at <= $5
                       AND (received_at <= $6 OR occurred_at <= $6)
                     ORDER BY seq",
                )
                .bind(claim.tenant_id)
                .bind(&state.customer_id)
                .bind(events.iter().cloned().collect::<Vec<_>>())
                .bind(state.prev_node_seq.max(state.consumed_seq))
                .bind(deadline)
                .bind(cutoff)
                .fetch_all(&mut **tx)
                .await?;
                for (seq, id, event_type, occurred_at, data) in candidates {
                    for b in branches.iter().filter(|b| b.event_type == event_type) {
                        if let (Some(path), true) = (graph.trigger.key_path(), b.same_key) {
                            if key_value(path, &data).as_deref() != Some(&state.instance_key) {
                                continue;
                            }
                        }
                        let trace = b.condition.as_ref().map(|c| {
                            c.evaluate(&Context {
                                profile,
                                event: &data,
                                vars: &state.vars,
                                audiences,
                                engaged: &HashSet::new(),
                                now,
                            })
                        });
                        if trace.as_ref().is_none_or(|t| t.result) {
                            return Ok(Outcome::Advance {
                                next: b.next.clone(),
                                detail: json!({"matched": event_type, "event_id": id, "trace": trace}),
                                consumed: Some((seq, event_view(id, &event_type, occurred_at, &data))),
                                message: None,
                                vars: None,
                            });
                        }
                    }
                }
                if now >= deadline {
                    go(on_timeout, json!({"timed_out": true, "deadline": cutoff}))
                } else {
                    let mut detail = json!({"events": &events, "until": cutoff});
                    if *late_minutes > 0 {
                        detail["late_until"] = json!(deadline);
                    }
                    Outcome::Wait {
                        deadline,
                        events,
                        detail,
                        message: None,
                    }
                }
            }
            NodeKind::Message {
                channel,
                template,
                purpose,
                next,
                wait_for: None,
                ..
            } => Outcome::Advance {
                next: next.clone(),
                detail: json!({"channel": channel, "template": template}),
                consumed: None,
                message: Some((channel.as_str(), template.clone(), purpose.as_str())),
                vars: None,
            },
            NodeKind::Message {
                channel,
                template,
                purpose,
                next,
                wait_for: Some(reached),
                within,
                on_timeout,
                ignore_scanner_opens,
                late_minutes,
                ..
            } => {
                let on_timeout = on_timeout.as_deref().unwrap_or(next);
                let events: BTreeSet<String> = reached.events(*channel).into_iter().collect();
                let late = Duration::minutes(*late_minutes as i64);
                let late_detail = |d: &mut Value, deadline: DateTime<Utc>| {
                    if *late_minutes > 0 {
                        d["late_until"] = json!(deadline);
                    }
                };
                let Some(deadline) = state.deadline else {
                    // Sent now; the wait starts with it. The stored deadline
                    // includes the late window.
                    let cutoff = match within.as_ref().map(|w| w.ends(&root(state, profile), now)) {
                        Some(Ends::At(t)) if t > now => t,
                        _ => now + Duration::days(1),
                    };
                    let deadline = cutoff + late;
                    let mut detail = json!({"channel": channel, "template": template, "waiting_for": reached.as_str(), "until": cutoff});
                    late_detail(&mut detail, deadline);
                    return Ok(Outcome::Wait {
                        deadline,
                        events,
                        detail,
                        message: Some((channel.as_str(), template.clone(), purpose.as_str())),
                    });
                };
                let cutoff = deadline - late;
                let sent: Option<(Uuid, String, DateTime<Utc>)> = sqlx::query_as(
                    "SELECT id, status, COALESCE(reserved_at, created_at) FROM outbox_messages WHERE execution_id=$1 AND node_id=$2 AND step_no=$3",
                )
                .bind(claim.id)
                .bind(&node.id)
                .bind(state.step_no)
                .fetch_optional(&mut **tx)
                .await?;
                let Some((message, status, sent_at)) = sent else {
                    return Ok(go(on_timeout, json!({"not_sent": "no message"})));
                };
                if ["failed", "suppressed", "expired", "cancelled"].contains(&status.as_str()) {
                    return Ok(go(on_timeout, json!({"not_sent": status, "message_id": message})));
                }
                let got_there = match reached {
                    Reached::Sent => status == "sent",
                    _ => {
                        let seen = Seen {
                            message,
                            sent_at,
                            events: events.iter().cloned().collect(),
                            ignore_scanner_opens: *ignore_scanner_opens,
                            cutoff,
                            until: deadline,
                        };
                        seen.found(tx, claim.tenant_id, &state.customer_id).await?
                    }
                };
                if got_there {
                    go(next, json!({"reached": reached.as_str(), "message_id": message}))
                } else if now >= deadline {
                    go(
                        on_timeout,
                        json!({"timed_out": true, "waiting_for": reached.as_str(), "message_id": message}),
                    )
                } else {
                    let mut detail = json!({"waiting_for": reached.as_str(), "until": cutoff});
                    late_detail(&mut detail, deadline);
                    Outcome::Wait {
                        deadline,
                        events,
                        detail,
                        message: None,
                    }
                }
            }
            NodeKind::Digest {
                event_type,
                window,
                max,
                next,
            } => {
                let deadline = match state.deadline {
                    Some(d) => d,
                    None => match window.ends(&root(state, profile), now) {
                        Ends::At(t) => t,
                        Ends::NoDate(_) => now,
                    },
                };
                if now < deadline {
                    return Ok(Outcome::Wait {
                        deadline,
                        events: BTreeSet::new(),
                        detail: json!({"collecting": event_type, "until": deadline}),
                        message: None,
                    });
                }
                let found: Vec<(i64, Uuid, DateTime<Utc>, Value)> = sqlx::query_as(
                    "SELECT seq, event_id, occurred_at, data FROM event_inbox
                     WHERE tenant_id=$1 AND customer_id=$2 AND event_type=$3 AND seq > $4 AND received_at <= $5
                     ORDER BY seq LIMIT $6",
                )
                .bind(claim.tenant_id)
                .bind(&state.customer_id)
                .bind(event_type)
                .bind(state.prev_node_seq.max(state.consumed_seq))
                .bind(deadline)
                .bind(*max as i64)
                .fetch_all(&mut **tx)
                .await?;
                // The event that started the journey counts as the first.
                let mut events: Vec<Value> = state
                    .event
                    .iter()
                    .filter(|e| e.get("event_type").and_then(Value::as_str) == Some(event_type))
                    .map(|e| json!({"event_id": e["event_id"], "occurred_at": e["occurred_at"], "data": e["data"]}))
                    .collect();
                events.extend(
                    found
                        .iter()
                        .map(|(_, id, at, data)| json!({"event_id": id, "occurred_at": at, "data": data})),
                );
                events.truncate(*max);
                let mut vars = state.vars.clone();
                if !vars.is_object() {
                    vars = json!({});
                }
                vars["digest"] = json!({"event_type": event_type, "count": events.len(), "events": events});
                Outcome::Advance {
                    next: next.clone(),
                    detail: json!({"collected": events.len(), "until": deadline}),
                    consumed: found
                        .last()
                        .map(|(seq, ..)| (*seq, state.event.clone().unwrap_or(Value::Null))),
                    message: None,
                    vars: Some(vars),
                }
            }
            NodeKind::Webhook {
                next,
                on_failure,
                save_as,
                ..
            } => {
                let called = called.ok_or_else(|| StepError::Retry("the call was not made".into()))?;
                match called {
                    Called::Answered { status, body } => {
                        let mut vars = None;
                        if let (Some(name), Some(body)) = (save_as, &body) {
                            let mut v = state.vars.clone();
                            if !v.is_object() {
                                v = json!({});
                            }
                            v[name] = body.clone();
                            vars = Some(v);
                        }
                        Outcome::Advance {
                            next: next.clone(),
                            detail: json!({"status": status, "saved": save_as.is_some() && body.is_some()}),
                            consumed: None,
                            message: None,
                            vars,
                        }
                    }
                    Called::Refused(why) => match on_failure {
                        Some(f) => go(f, json!({"failed": why})),
                        None => return Err(StepError::Permanent(format!("the webhook failed: {why}"))),
                    },
                    Called::Later(_, why) => return Err(StepError::Retry(why)),
                    Called::Skipped(why) => go(on_failure.as_deref().unwrap_or(next), json!({"skipped": why})),
                }
            }
            NodeKind::End => Outcome::Finish {
                status: "completed",
                reason: None,
            },
            NodeKind::Exit { reason } => Outcome::Finish {
                status: "exited",
                reason: Some(reason.clone()),
            },
        })
    }

    async fn commit(
        &self,
        tx: &mut Tx<'_>,
        claim: &Claim,
        node: &Node,
        state: &State,
        outcome: Outcome,
        now: DateTime<Utc>,
    ) -> Result<Step, StepError> {
        match outcome {
            Outcome::Advance {
                next,
                mut detail,
                consumed,
                message,
                vars,
            } => {
                detail["next"] = json!(next);
                record(tx, claim.id, state.step_no, "done", node, &detail, now).await?;
                if let Some(m) = message {
                    queue(tx, claim, node, state, m, now).await?;
                }
                if let Some(vars) = vars {
                    sqlx::query("UPDATE executions SET vars=$2 WHERE id=$1")
                        .bind(claim.id)
                        .bind(vars)
                        .execute(&mut **tx)
                        .await?;
                }
                unsubscribe(tx, claim.id).await?;
                let seq = last_seq(tx, claim.tenant_id, &state.customer_id).await?;
                let (consumed_seq, event) = match consumed {
                    Some((s, e)) => (s, Some(e)),
                    None => (state.consumed_seq, state.event.clone()),
                };
                sqlx::query(
                    "UPDATE executions SET status='running', current_node=$2, step_no=step_no+1, prev_node_seq=$3, node_seq=$4,
                        consumed_seq=$5, event=$6, deadline=NULL, ready_at=NULL, wake_at=$7, lease_until=$8, attempts=1,
                        last_error=NULL, updated_at=$7 WHERE id=$1",
                )
                .bind(claim.id)
                .bind(next)
                .bind(state.node_seq)
                .bind(seq)
                .bind(consumed_seq)
                .bind(event)
                .bind(now)
                .bind(now + Duration::seconds(LEASE_SECONDS))
                .execute(&mut **tx)
                .await?;
                Ok(Step::Advanced)
            }
            Outcome::Hold { until, detail } => {
                let mut d = json!({"until": until, "before_step": true});
                if let Value::Object(more) = detail {
                    d.as_object_mut().expect("an object").extend(more);
                }
                record(tx, claim.id, state.step_no, "waiting", node, &d, now).await?;
                sqlx::query(
                    "UPDATE executions SET status='waiting', wake_at=$2, lease_token=NULL, lease_until=NULL, attempts=0,
                        last_error=NULL, updated_at=$3 WHERE id=$1",
                )
                .bind(claim.id)
                .bind(until)
                .bind(now)
                .execute(&mut **tx)
                .await?;
                Ok(Step::Stopped)
            }
            Outcome::Wait {
                deadline,
                events,
                detail,
                message,
            } => {
                if let Some(m) = message {
                    queue(tx, claim, node, state, m, now).await?;
                }
                record(tx, claim.id, state.step_no, "waiting", node, &detail, now).await?;
                for event_type in events {
                    sqlx::query("INSERT INTO event_subscriptions VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING")
                        .bind(claim.id)
                        .bind(claim.tenant_id)
                        .bind(&state.customer_id)
                        .bind(event_type)
                        .execute(&mut **tx)
                        .await?;
                }
                sqlx::query(
                    "UPDATE executions SET status='waiting', deadline=$2, wake_at=$2, lease_token=NULL, lease_until=NULL,
                        attempts=0, last_error=NULL, updated_at=$3 WHERE id=$1",
                )
                .bind(claim.id)
                .bind(deadline)
                .bind(now)
                .execute(&mut **tx)
                .await?;
                Ok(Step::Stopped)
            }
            Outcome::Finish { status, reason } => {
                record(
                    tx,
                    claim.id,
                    state.step_no,
                    "done",
                    node,
                    &json!({"reason": reason}),
                    now,
                )
                .await?;
                sqlx::query(
                    "UPDATE executions SET status=$2, exit_reason=$3, finished_at=$4, updated_at=$4, deadline=NULL, wake_at=NULL,
                        ready_at=NULL, lease_token=NULL, lease_until=NULL, attempts=0, last_error=NULL WHERE id=$1",
                )
                .bind(claim.id)
                .bind(status)
                .bind(&reason)
                .bind(now)
                .execute(&mut **tx)
                .await?;
                signal(tx, claim, &state.customer_id, status, reason.as_deref(), now).await?;
                Ok(Step::Stopped)
            }
        }
    }

    async fn record_failure(&self, claim: &Claim, error: &str, permanent: bool) -> crate::Result<()> {
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        if !permanent {
            let delay = Duration::seconds(5 * (1 << claim.attempts.clamp(0, 8)));
            sqlx::query(
                "UPDATE executions SET last_error=$3, wake_at=$4, lease_token=NULL, lease_until=NULL, updated_at=$5
                 WHERE id=$1 AND lease_token=$2",
            )
            .bind(claim.id)
            .bind(claim.lease_token)
            .bind(error)
            .bind(now + delay)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        } else {
            let at: Option<(String, i32)> = sqlx::query_as(
                "UPDATE executions SET status='failed', last_error=$3, exit_reason='failed', finished_at=$4, updated_at=$4,
                    wake_at=NULL, lease_token=NULL, lease_until=NULL WHERE id=$1 AND lease_token=$2 RETURNING current_node, step_no",
            )
            .bind(claim.id)
            .bind(claim.lease_token)
            .bind(error)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((node, step_no)) = at {
                unsubscribe(&mut tx, claim.id).await?;
                signal(&mut tx, claim, &claim.customer_id, "failed", Some("failed"), now).await?;
                sqlx::query(
                    "INSERT INTO execution_steps (execution_id, step_no, phase, node_id, node_kind, detail, created_at)
                     VALUES ($1,$2,'failed',$3,'',$4,$5) ON CONFLICT (execution_id, step_no, phase)
                     DO UPDATE SET detail=$4, created_at=$5",
                )
                .bind(claim.id)
                .bind(step_no)
                .bind(node)
                .bind(json!({"error": error}))
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

const STATE: &str =
    "customer_id, current_node, instance_key, step_no, vars, event, node_seq, prev_node_seq, consumed_seq, deadline, ready_at";

/// What a step can read: the customer, the event and the variables.
fn root(state: &State, profile: &Value) -> Value {
    json!({
        "customer": crate::templates::customer(&state.customer_id, profile),
        "event": state.event.as_ref().and_then(|e| e.get("data")).unwrap_or(&Value::Null),
        "vars": state.vars,
    })
}

/// What came of calling another system.
pub enum Called {
    Answered {
        status: u16,
        body: Option<Value>,
    },
    /// Refused, or failed every time it was tried.
    Refused(String),
    /// Not called, because the customer's data may not go there.
    Skipped(String),
    /// Not called yet: that server has had all the calls it may get for now.
    Later(Duration, String),
}

async fn queue(
    tx: &mut Tx<'_>,
    claim: &Claim,
    node: &Node,
    state: &State,
    m: Queued,
    now: DateTime<Utc>,
) -> Result<(), StepError> {
    let (channel, template, purpose) = m;
    sqlx::query(
        "INSERT INTO outbox_messages (id, tenant_id, execution_id, step_no, node_id, customer_id, channel,
            template, context, status, next_attempt_at, expires_at, created_at, purpose, template_version, topic)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'queued',$10,$10::timestamptz + make_interval(hours => COALESCE(
                (SELECT message_lifetime_hours FROM tenant_settings WHERE tenant_id=$2), $11)),$10,$14,
            (SELECT (template_versions->>$8)::int FROM journey_versions WHERE journey_id=$12 AND version=$13),
            (SELECT n->>'topic' FROM journey_versions v, jsonb_array_elements(v.graph->'nodes') n
             WHERE v.journey_id=$12 AND v.version=$13 AND n->>'id'=$5))",
    )
    .bind(Uuid::new_v4())
    .bind(claim.tenant_id)
    .bind(claim.id)
    .bind(state.step_no)
    .bind(&node.id)
    .bind(&state.customer_id)
    .bind(channel)
    .bind(template)
    .bind(json!({"event": state.event, "vars": state.vars}))
    .bind(now)
    .bind(MESSAGE_LIFETIME_HOURS)
    .bind(claim.journey_id)
    .bind(claim.version)
    .bind(purpose)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Recorded with the finish, so the journeys that follow it never miss it.
async fn signal(
    tx: &mut Tx<'_>,
    claim: &Claim,
    customer: &str,
    status: &str,
    reason: Option<&str>,
    now: DateTime<Utc>,
) -> crate::Result<()> {
    sqlx::query(
        "INSERT INTO journey_signals (execution_id, tenant_id, customer_id, journey_id, status, exit_reason, finished_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
    )
    .bind(claim.id)
    .bind(claim.tenant_id)
    .bind(customer)
    .bind(claim.journey_id)
    .bind(status)
    .bind(reason)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Engagement events with one message: those received by `until` that
/// happened by `cutoff` (the same moment unless events may come late).
struct Seen {
    message: Uuid,
    sent_at: DateTime<Utc>,
    events: Vec<String>,
    ignore_scanner_opens: bool,
    cutoff: DateTime<Utc>,
    until: DateTime<Utc>,
}

impl Seen {
    async fn found(&self, tx: &mut Tx<'_>, tenant: Uuid, customer: &str) -> Result<bool, StepError> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM event_inbox WHERE tenant_id=$1 AND customer_id=$2 AND event_type=ANY($3)
               AND data->>'message_id' = $4 AND received_at <= $5 AND (received_at <= $6 OR occurred_at <= $6)
               AND NOT ($7 AND event_type LIKE '%.opened'
                    AND (COALESCE(data->>'machine_open', data->>'is_machine_open', 'false') = 'true'
                         OR occurred_at < $8 + make_interval(secs => $9))))",
        )
        .bind(tenant)
        .bind(customer)
        .bind(&self.events)
        .bind(self.message.to_string())
        .bind(self.until)
        .bind(self.cutoff)
        .bind(self.ignore_scanner_opens)
        .bind(self.sent_at)
        .bind(crate::sendtime::SCANNER_SECONDS as f64)
        .fetch_one(&mut **tx)
        .await?)
    }
}

/// Whether the message the step sent last in this run got that far by now.
async fn engagement(
    tx: &mut Tx<'_>,
    claim: &Claim,
    customer: &str,
    e: &crate::condition::Engaged,
    now: DateTime<Utc>,
) -> Result<bool, StepError> {
    let last: Option<(Uuid, String, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT id, status, channel, COALESCE(reserved_at, created_at) FROM outbox_messages
         WHERE execution_id=$1 AND node_id=$2 ORDER BY step_no DESC LIMIT 1",
    )
    .bind(claim.id)
    .bind(&e.step)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((message, status, channel, sent_at)) = last else {
        return Ok(false);
    };
    if e.reached == Reached::Sent {
        return Ok(status == "sent");
    }
    if !["sent", "unknown"].contains(&status.as_str()) {
        return Ok(false);
    }
    Seen {
        message,
        sent_at,
        events: e.reached.events_on(&channel),
        ignore_scanner_opens: e.ignore_scanner_opens,
        cutoff: now,
        until: now,
    }
    .found(tx, claim.tenant_id, customer)
    .await
}

impl Runner {
    /// When a wait that starts now ends, at this customer's best hour if it
    /// asks for one, with why. That hour is outside quiet hours, and an answer
    /// on WhatsApp goes out while it still may.
    #[allow(clippy::too_many_arguments)]
    async fn wait_end(
        &self,
        w: &crate::timing::Wait,
        node: &Node,
        root: &Value,
        profile: &Value,
        tenant: Uuid,
        customer: &str,
        now: DateTime<Utc>,
    ) -> Result<(Ends, Value), StepError> {
        let Some(best) = &w.best_time else {
            return Ok((w.ends(root, now), Value::Null));
        };
        let (mut channel, mut quiet, mut window) = (None, None, None);
        if let NodeKind::Message {
            channel: by,
            template,
            purpose,
            ..
        } = &node.kind
        {
            channel = Some(by.as_str());
            if *purpose == Purpose::Marketing {
                quiet = crate::quality::settings(&self.pool, tenant).await?.quiet_hours;
            }
            if *by == Channel::Whatsapp {
                window = crate::channels::gate::free_text_until(&self.pool, tenant, customer, template).await?;
            }
        }
        let hours = crate::sendtime::hours(&self.pool, tenant, customer, w.zone(root), channel, best.goal, now).await?;
        Ok(w.ends_best(root, now, &hours, |t| {
            quiet.as_ref().is_none_or(|q| q.until(profile, t).is_none()) && window.is_none_or(|end| t < end)
        }))
    }

    /// Whether the step's own wait, if any, is over.
    fn wait_over(&self, node: &Node, state: &State, profile: &Value, now: DateTime<Utc>) -> bool {
        match (node.wait.as_ref().filter(|w| !w.is_empty()), state.ready_at) {
            (None, _) => true,
            (Some(_), Some(t)) => t <= now,
            // Only known inside the step.
            (Some(w), None) if w.best_time.is_some() => false,
            (Some(w), None) => match w.ends(&root(state, profile), now) {
                Ends::At(t) => t <= now,
                Ends::NoDate(_) => true,
            },
        }
    }

    /// Hands the execution back until `at`. Waiting its turn is not a failure,
    /// so it does not count as an attempt.
    async fn put_off(&self, claim: &Claim, at: DateTime<Utc>, why: &str) -> crate::Result<()> {
        sqlx::query(
            "UPDATE executions SET wake_at=$3, last_error=$4, attempts=GREATEST(attempts-1, 0), lease_token=NULL, lease_until=NULL
             WHERE id=$1 AND lease_token=$2",
        )
        .bind(claim.id)
        .bind(claim.lease_token)
        .bind(at)
        .bind(why)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Makes the call a webhook step describes. Fails to retry later when
    /// the other side may come back; gives up as `Refused` when it will not.
    async fn call(&self, claim: &Claim, node: &Node, state: &State, profile: &Value) -> Result<Called, StepError> {
        let NodeKind::Webhook {
            url,
            method,
            headers,
            body,
            signing_secret,
            ..
        } = &node.kind
        else {
            return Err(StepError::Permanent("not a webhook step".into()));
        };
        let mut db = self.pool.acquire().await?;
        let restricted = privacy::restrictions(&mut db, claim.tenant_id, &claim.customer_id).await?;
        drop(db);
        if let Some(scope) = restricted
            .iter()
            .find(|s| privacy::stops_everything(s) || *s == "third_party_sharing")
        {
            return Ok(Called::Skipped(format!("processing is restricted: {scope}")));
        }
        let more = json!({"journey": {"id": claim.journey_id, "version": claim.version, "step": node.id, "execution_id": claim.id}});
        let data = crate::templates::Data {
            customer_id: &claim.customer_id,
            profile,
            event: state.event.as_ref().and_then(|e| e.get("data")).unwrap_or(&Value::Null),
            vars: &state.vars,
            more: &more,
        };
        let fill = |s: &str| crate::templates::render_plain(s, &data);
        let give_up = |why: String| {
            if claim.attempts >= MAX_ATTEMPTS {
                Ok(Called::Refused(why))
            } else {
                Err(StepError::Retry(why))
            }
        };
        let url = match fill(url).map(|u| reqwest::Url::parse(u.trim())) {
            Ok(Ok(u)) if ["https", "http"].contains(&u.scheme()) => u,
            Ok(_) => return Ok(Called::Refused("the address is not a web address".into())),
            Err(e) => return Ok(Called::Refused(format!("the address: {e}"))),
        };
        let body = match body {
            None => {
                json!({"customer_id": claim.customer_id, "event": data.event, "vars": state.vars, "journey": more["journey"]})
            }
            Some(b) => match fill_json(b, &fill) {
                Ok(b) => b,
                Err(e) => return Ok(Called::Refused(format!("the body: {e}"))),
            },
        };
        let text = body.to_string();
        let host = url.host_str().unwrap_or_default();
        let limit = settings(&self.pool, claim.tenant_id).await?.webhook_calls_per_minute;
        let key = format!("call:{}:{host}", claim.tenant_id);
        if let Some(wait) = crate::limits::take(&self.pool, &key, limit, self.clock.now()).await? {
            let why = format!("waiting: {host} gets at most {limit} calls a minute");
            return Ok(Called::Later(wait, why));
        }
        let timeout = std::time::Duration::from_secs(WEBHOOK_TIMEOUT_SECONDS);
        let client = if private_webhooks() {
            reqwest::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| StepError::Retry(e.to_string()))?
        } else {
            match crate::studio::check::public_client(&url, timeout).await {
                Ok(c) => c,
                Err(e) => return give_up(format!("{url}: {e}")),
            }
        };
        let method = match method {
            crate::graph::Method::Post => reqwest::Method::POST,
            crate::graph::Method::Put => reqwest::Method::PUT,
            crate::graph::Method::Patch => reqwest::Method::PATCH,
        };
        let mut request = client
            .request(method, url.clone())
            .header("content-type", "application/json")
            .header("user-agent", concat!("PyOutreach/", env!("CARGO_PKG_VERSION")))
            .header("idempotency-key", format!("{}:{}", claim.id, state.step_no));
        for (k, v) in headers {
            match fill(v) {
                Ok(v) => request = request.header(k.as_str(), v.replace(['\r', '\n'], "")),
                Err(e) => return Ok(Called::Refused(format!("header {k}: {e}"))),
            }
        }
        if let Some(name) = signing_secret {
            // A sandbox uses the secrets of the tenant it belongs to.
            let owner: Option<Uuid> = match self.scope.sandbox() {
                Some(id) => {
                    sqlx::query_scalar("SELECT tenant_id FROM sandboxes WHERE id=$1")
                        .bind(id)
                        .fetch_optional(&self.pool)
                        .await?
                }
                None => None,
            };
            let secret = match crate::secrets::read(owner.unwrap_or(claim.tenant_id), name) {
                Ok(s) => s,
                Err(e) => return Ok(Called::Refused(e)),
            };
            use hmac::Mac;
            let at = self.clock.now().timestamp();
            let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
            mac.update(format!("{at}.{text}").as_bytes());
            let sig: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
            request = request.header("x-pyoutreach-signature", format!("t={at},v1={sig}"));
        }
        let response = match request.body(text).send().await {
            Ok(r) => r,
            Err(e) => {
                return give_up(format!(
                    "{url}: {}",
                    if e.is_timeout() {
                        "no answer in time".into()
                    } else {
                        e.to_string()
                    }
                ))
            }
        };
        let status = response.status().as_u16();
        let answer = response.bytes().await.unwrap_or_default();
        match status {
            200..=299 => {
                let body = (answer.len() <= MAX_ANSWER)
                    .then(|| serde_json::from_slice(&answer).ok())
                    .flatten();
                Ok(Called::Answered { status, body })
            }
            408 | 425 | 429 | 500..=599 => give_up(format!("{url} answered {status}")),
            _ => Ok(Called::Refused(format!("{url} answered {status}"))),
        }
    }
}

/// Liquid in every string of a JSON body, each filled in on its own.
fn fill_json(v: &Value, fill: &dyn Fn(&str) -> Result<String, String>) -> Result<Value, String> {
    Ok(match v {
        Value::String(s) if s.contains("{{") || s.contains("{%") => Value::String(fill(s)?),
        Value::Array(a) => Value::Array(a.iter().map(|x| fill_json(x, fill)).collect::<Result<_, _>>()?),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| Ok((k.clone(), fill_json(x, fill)?)))
                .collect::<Result<_, String>>()?,
        ),
        other => other.clone(),
    })
}

/// Set PYOUTREACH_PRIVATE_WEBHOOKS=1 to let webhook steps call addresses on
/// your own network, such as PyReverseETL in the same cluster.
fn private_webhooks() -> bool {
    std::env::var("PYOUTREACH_PRIVATE_WEBHOOKS").as_deref() == Ok("1")
}

pub(crate) async fn unsubscribe(tx: &mut Tx<'_>, execution: Uuid) -> crate::Result<()> {
    sqlx::query("DELETE FROM event_subscriptions WHERE execution_id=$1")
        .bind(execution)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn record(
    tx: &mut Tx<'_>,
    execution: Uuid,
    step_no: i32,
    phase: &str,
    node: &Node,
    detail: &Value,
    now: DateTime<Utc>,
) -> Result<(), StepError> {
    // A wait may be looked at many times but is recorded once. A repeated
    // "done" would mean a step ran twice, so that must fail, not be ignored.
    let on_conflict = if phase == "waiting" {
        "ON CONFLICT DO NOTHING"
    } else {
        ""
    };
    sqlx::query(&format!(
        "INSERT INTO execution_steps (execution_id, step_no, phase, node_id, node_kind, detail, created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7) {on_conflict}"
    ))
    .bind(execution)
    .bind(step_no)
    .bind(phase)
    .bind(&node.id)
    .bind(node.kind.name())
    .bind(detail)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
