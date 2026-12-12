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
use uuid::Uuid;

use crate::clock::Clock;
use crate::condition::Context;
use crate::graph::{choose_branch, key_value, Graph, Node, NodeKind};
use crate::intake::{event_view, last_seq, lock_customer, stored_graph};
use crate::{audiences, Error, Tx};

pub const LEASE_SECONDS: i64 = 60;
/// Claims without progress before an execution is marked failed.
pub const MAX_ATTEMPTS: i32 = 8;
/// Backstop against a journey that loops for years.
const MAX_STEPS: i32 = 10_000;
/// Nodes run per claim before yielding to other executions.
const STEPS_PER_CLAIM: usize = 100;
const MESSAGE_LIFETIME_HOURS: i64 = 24;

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
}

enum Outcome {
    Advance {
        next: String,
        detail: Value,
        consumed: Option<(i64, Value)>,
        message: Option<(&'static str, String, &'static str)>,
    },
    Wait {
        deadline: DateTime<Utc>,
        events: BTreeSet<String>,
        detail: Value,
    },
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
        let claims = self.claim(limit).await?;
        let n = claims.len();
        // Separate tasks: one bad execution, even a panic, cannot hold up others.
        let tasks: Vec<_> = claims
            .into_iter()
            .map(|c| {
                let runner = self.clone();
                let id = c.id;
                (id, tokio::spawn(async move { runner.drive(c).await }))
            })
            .collect();
        for (execution, task) in tasks {
            if let Err(e) = task.await {
                tracing::error!(%execution, error = %e, "execution task crashed; it will be retried when its lease ends");
            }
        }
        Ok(n)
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
        if claim.attempts > MAX_ATTEMPTS {
            let last = claim.last_error.as_deref().unwrap_or("the worker stopped each time");
            return Err(StepError::Permanent(format!(
                "gave up after {MAX_ATTEMPTS} attempts: {last}"
            )));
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
        let profile = if node.kind.needs_profile() {
            self.profiles
                .profile(claim.tenant_id, &claim.customer_id)
                .await
                .map_err(|e| StepError::Retry(format!("customer profile unavailable: {e:#}")))?
        } else {
            Value::Null
        };

        let (mut tx, customer) = lock_customer(&self.pool, claim.tenant_id, &claim.customer_id).await?;
        let state: Option<State> = sqlx::query_as(
            "SELECT customer_id, current_node, instance_key, step_no, vars, event, node_seq, prev_node_seq, consumed_seq, deadline
             FROM executions WHERE id=$1 AND lease_token=$2 FOR UPDATE",
        )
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

        let now = self.clock.now();
        let mut mentioned = BTreeSet::new();
        node.kind.conditions().iter().for_each(|c| c.audiences(&mut mentioned));
        let audiences = audiences::memberships(&mut tx, claim.tenant_id, &customer, &mentioned).await?;
        let outcome = self
            .evaluate(&mut tx, claim, graph, node, &state, &profile, &audiences, now)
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
    ) -> Result<Outcome, StepError> {
        let go = |next: &str, detail: Value| Outcome::Advance {
            next: next.into(),
            detail,
            consumed: None,
            message: None,
        };
        let event_data = state.event.as_ref().and_then(|e| e.get("data")).unwrap_or(&Value::Null);
        Ok(match &node.kind {
            NodeKind::Delay { seconds, next } => {
                let deadline = state.deadline.unwrap_or(now + Duration::seconds(*seconds));
                if now >= deadline {
                    go(next, json!({"waited_until": deadline}))
                } else {
                    Outcome::Wait {
                        deadline,
                        events: BTreeSet::new(),
                        detail: json!({"until": deadline}),
                    }
                }
            }
            NodeKind::Condition {
                condition,
                if_true,
                if_false,
            } => {
                let trace = condition.evaluate(&Context {
                    profile,
                    event: event_data,
                    vars: &state.vars,
                    audiences,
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
            } => {
                let deadline = state.deadline.unwrap_or(now + Duration::seconds(*timeout_seconds));
                let events: BTreeSet<String> = branches.iter().map(|b| b.event_type.clone()).collect();
                // Looks back to when the previous step began, so a purchase
                // landing between "send" and "wait" counts; never reuses an
                // event. Arrival time decides, so a late worker cannot turn a
                // missed deadline into a match.
                let candidates: Vec<(i64, Uuid, String, DateTime<Utc>, Value)> = sqlx::query_as(
                    "SELECT seq, event_id, event_type, occurred_at, data FROM event_inbox
                     WHERE tenant_id=$1 AND customer_id=$2 AND event_type=ANY($3) AND seq > $4 AND received_at <= $5
                     ORDER BY seq",
                )
                .bind(claim.tenant_id)
                .bind(&state.customer_id)
                .bind(events.iter().cloned().collect::<Vec<_>>())
                .bind(state.prev_node_seq.max(state.consumed_seq))
                .bind(deadline)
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
                                now,
                            })
                        });
                        if trace.as_ref().is_none_or(|t| t.result) {
                            return Ok(Outcome::Advance {
                                next: b.next.clone(),
                                detail: json!({"matched": event_type, "event_id": id, "trace": trace}),
                                consumed: Some((seq, event_view(id, &event_type, occurred_at, &data))),
                                message: None,
                            });
                        }
                    }
                }
                if now >= deadline {
                    go(on_timeout, json!({"timed_out": true, "deadline": deadline}))
                } else {
                    let detail = json!({"events": &events, "until": deadline});
                    Outcome::Wait {
                        deadline,
                        events,
                        detail,
                    }
                }
            }
            NodeKind::Message {
                channel,
                template,
                purpose,
                next,
                ..
            } => Outcome::Advance {
                next: next.clone(),
                detail: json!({"channel": channel, "template": template}),
                consumed: None,
                message: Some((channel.as_str(), template.clone(), purpose.as_str())),
            },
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
            } => {
                detail["next"] = json!(next);
                record(tx, claim.id, state.step_no, "done", node, &detail, now).await?;
                if let Some((channel, template, purpose)) = message {
                    sqlx::query(
                        "INSERT INTO outbox_messages (id, tenant_id, execution_id, step_no, node_id, customer_id, channel,
                            template, context, status, next_attempt_at, expires_at, created_at, purpose, template_version, topic)
                         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'queued',$10,$11,$10,$14,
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
                    .bind(now + Duration::hours(MESSAGE_LIFETIME_HOURS))
                    .bind(claim.journey_id)
                    .bind(claim.version)
                    .bind(purpose)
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
                        consumed_seq=$5, event=$6, deadline=NULL, wake_at=$7, lease_until=$8, attempts=1, last_error=NULL,
                        updated_at=$7 WHERE id=$1",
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
            Outcome::Wait {
                deadline,
                events,
                detail,
            } => {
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
                        lease_token=NULL, lease_until=NULL, attempts=0, last_error=NULL WHERE id=$1",
                )
                .bind(claim.id)
                .bind(status)
                .bind(reason)
                .bind(now)
                .execute(&mut **tx)
                .await?;
                Ok(Step::Stopped)
            }
        }
    }

    async fn record_failure(&self, claim: &Claim, error: &str, permanent: bool) -> crate::Result<()> {
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        if !permanent {
            let delay = Duration::seconds(5 * (1 << claim.attempts.clamp(0, 9)));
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
