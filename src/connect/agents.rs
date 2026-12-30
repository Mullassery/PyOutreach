//! AI agents of other makers: which there are, what each may do, and every
//! question they were given. An agent only answers. Whether its answer is sent
//! is decided in `channels::auto`, as for our own assistant, and none of them
//! can reach a customer, consent or the CRM through this.

use std::time::Duration as Wait;

use chrono::{DateTime, Duration, Utc};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::protocols::{self, Link, Said, Step};
use super::usage;
use crate::channels::{conversations, WhatsApp};
use crate::outbox::SendError;
use crate::{audit, limits, secrets, Error, Result};

/// Longer than the longest single request to an agent.
const LEASE_SECONDS: i64 = 180;
const MAX_QUESTION: usize = 20_000;
const MAX_ANSWER: usize = 20_000;
/// An agent that asks an agent that asks an agent.
const MAX_DEPTH: i32 = 3;
/// Questions of one agent to others.
const PER_MINUTE: i32 = 60;

fn yes() -> bool {
    true
}
fn nothing() -> Value {
    json!({})
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Save {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `a2a`, `mcp`, `langgraph`, `crewai`, `chat_completions`, `http` or `lookup`.
    pub protocol: String,
    pub url: String,
    /// Environment variable with its key, assigned to the tenant.
    #[serde(default)]
    pub secret_env: Option<String>,
    /// What this protocol needs; and `deadline_seconds`, 120 if left out.
    #[serde(default = "nothing")]
    pub config: Value,
    /// Whose questions it may see: `customer`, `employee`. Nobody's, if empty.
    #[serde(default)]
    pub parties: Vec<String>,
    /// Its answers may go out without a person, within the rules for that.
    #[serde(default)]
    pub may_answer: bool,
    /// It also gets the last messages of the conversation.
    #[serde(default)]
    pub sees_history: bool,
    /// Other agents may ask it through us.
    #[serde(default)]
    pub open_to_agents: bool,
    #[serde(default = "yes")]
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Agent {
    #[serde(skip)]
    pub tenant_id: Uuid,
    pub key: String,
    pub name: String,
    pub description: String,
    pub protocol: String,
    pub url: String,
    pub secret_env: Option<String>,
    pub config: Value,
    pub parties: Vec<String>,
    pub may_answer: bool,
    pub sees_history: bool,
    pub open_to_agents: bool,
    pub active: bool,
    /// What it said about itself when it was last checked.
    pub found: Value,
    pub status: String,
    pub issue: Option<String>,
    pub checked_at: Option<DateTime<Utc>>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}
const COLS: &str =
    "tenant_id, key, name, description, protocol, url, secret_env, config, parties, may_answer, sees_history,
    open_to_agents, active, found, status, issue, checked_at, updated_by, updated_at";

impl Agent {
    pub fn url(&self) -> Result<reqwest::Url, String> {
        reqwest::Url::parse(&self.url).map_err(|e| format!("the agent's address: {e}"))
    }
    pub fn secret(&self) -> Result<Option<String>, String> {
        let Some(name) = &self.secret_env else { return Ok(None) };
        let name = name
            .strip_prefix(secrets::PREFIX)
            .ok_or_else(|| format!("secret_env must start with {}", secrets::PREFIX))?;
        secrets::read(self.tenant_id, name).map(Some)
    }
    fn link(&self) -> Result<&'static dyn Link, String> {
        protocols::of(&self.protocol)
            .ok_or_else(|| "protocol is a2a, mcp, langgraph, crewai, chat_completions, http or lookup".to_string())
    }
    fn deadline(&self) -> i64 {
        self.config["deadline_seconds"].as_i64().unwrap_or(120)
    }

    fn check(&self) -> Result<(), String> {
        let link = self.link()?;
        let key_fine = (1..=60).contains(&self.key.len())
            && self
                .key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c));
        if !key_fine {
            return Err("an agent's key has lowercase letters, digits, - and _".into());
        }
        if self.name.trim().is_empty() || self.name.len() > 200 || self.description.len() > 2000 {
            return Err("name has 1 to 200 characters, and the description at most 2000".into());
        }
        let url = self.url()?;
        if !["https", "http"].contains(&url.scheme()) || !url.username().is_empty() || url.password().is_some() {
            return Err("url must be a web address without a name or password in it; use secret_env".into());
        }
        self.secret()?;
        if self
            .parties
            .iter()
            .any(|p| !["customer", "employee"].contains(&p.as_str()))
        {
            return Err("parties are customer and employee".into());
        }
        if self.protocol == "lookup" && self.parties.iter().any(|p| p == "customer") {
            return Err("a lookup reads internal systems, so it is not for customers".into());
        }
        if !self.config["deadline_seconds"].is_null() && !(5..=86_400).contains(&self.deadline()) {
            return Err("config.deadline_seconds is 5 to 86400".into());
        }
        if self.config.to_string().len() > 50_000 {
            return Err("config is too long".into());
        }
        link.check(&self.config)
    }
}

pub async fn list(pool: &PgPool, tenant: Uuid) -> Result<Vec<Agent>> {
    Ok(
        sqlx::query_as(&format!("SELECT {COLS} FROM agents WHERE tenant_id=$1 ORDER BY key"))
            .bind(tenant)
            .fetch_all(pool)
            .await?,
    )
}

pub async fn get(pool: &PgPool, tenant: Uuid, key: &str) -> Result<Agent> {
    sqlx::query_as(&format!("SELECT {COLS} FROM agents WHERE tenant_id=$1 AND key=$2"))
        .bind(tenant)
        .bind(key)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::NotFound("agent"))
}

pub async fn save(pool: &PgPool, tenant: Uuid, key: &str, s: Save, actor: &str, now: DateTime<Utc>) -> Result<Agent> {
    let a = Agent {
        tenant_id: tenant,
        key: key.into(),
        name: s.name.trim().into(),
        description: s.description,
        protocol: s.protocol,
        url: s.url.trim().into(),
        secret_env: s.secret_env,
        config: s.config,
        parties: s.parties,
        may_answer: s.may_answer,
        sees_history: s.sees_history,
        open_to_agents: s.open_to_agents,
        active: s.active,
        found: json!({}),
        status: "unchecked".into(),
        issue: None,
        checked_at: None,
        updated_by: actor.into(),
        updated_at: now,
    };
    a.check().map_err(Error::Invalid)?;
    let mut tx = pool.begin().await?;
    let saved = sqlx::query_as(&format!(
        "INSERT INTO agents (tenant_id, key, name, description, protocol, url, secret_env, config, parties, may_answer, sees_history,
            open_to_agents, active, updated_by, updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)
         ON CONFLICT (tenant_id, key) DO UPDATE SET name=$3, description=$4, protocol=$5, url=$6, secret_env=$7, config=$8, parties=$9,
            may_answer=$10, sees_history=$11, open_to_agents=$12, active=$13, updated_by=$14, updated_at=$15, status='unchecked', issue=NULL,
            found=CASE WHEN agents.url=$6 AND agents.protocol=$5 THEN agents.found ELSE '{{}}' END RETURNING {COLS}"
    ))
    .bind(tenant)
    .bind(key)
    .bind(&a.name)
    .bind(&a.description)
    .bind(&a.protocol)
    .bind(&a.url)
    .bind(&a.secret_env)
    .bind(&a.config)
    .bind(&a.parties)
    .bind(a.may_answer)
    .bind(a.sees_history)
    .bind(a.open_to_agents)
    .bind(a.active)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    let detail = json!({"protocol": a.protocol, "parties": a.parties, "may_answer": a.may_answer, "sees_history": a.sees_history,
        "open_to_agents": a.open_to_agents, "active": a.active});
    audit(&mut tx, now, tenant, actor, "agent.save", key, detail).await?;
    tx.commit().await?;
    Ok(saved)
}

pub async fn remove(pool: &PgPool, tenant: Uuid, key: &str, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let used: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM channel_accounts WHERE tenant_id=$1 AND config #>> '{assistant,auto,agent}'=$2)
             OR EXISTS (SELECT 1 FROM whatsapp_accounts WHERE tenant_id=$1 AND config #>> '{assistant,auto,agent}'=$2)",
    )
    .bind(tenant)
    .bind(key)
    .fetch_one(pool)
    .await?;
    if used {
        return Err(Error::Conflict(
            "a channel is answered by this agent; change that first".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    let gone = sqlx::query("DELETE FROM agents WHERE tenant_id=$1 AND key=$2")
        .bind(tenant)
        .bind(key)
        .execute(&mut *tx)
        .await?;
    if gone.rows_affected() == 0 {
        return Err(Error::NotFound("agent"));
    }
    audit(&mut tx, now, tenant, actor, "agent.remove", key, json!({})).await?;
    tx.commit().await?;
    Ok(())
}

// ---- Questions ----

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Task {
    pub id: Uuid,
    #[serde(skip)]
    pub tenant_id: Uuid,
    pub agent: String,
    pub conversation_id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    #[serde(skip)]
    pub depth: i32,
    pub asked_as: String,
    pub asked_by: Option<String>,
    pub question: String,
    #[serde(skip)]
    pub input: Value,
    /// `queued`, `working`, `done`, `failed` or `cancelled`.
    pub state: String,
    #[serde(skip)]
    pub remote_id: Option<String>,
    pub answer: Option<String>,
    pub needs_person: bool,
    pub reason: Option<String>,
    pub error: Option<String>,
    #[serde(skip)]
    pub attempts: i32,
    #[serde(skip)]
    pub deadline_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}
const TASK: &str = "id, tenant_id, agent, conversation_id, parent_id, depth, asked_as, asked_by, question, input, state, remote_id, answer,
    needs_person, reason, error, attempts, deadline_at, created_at, finished_at";

/// Who asks. What each may ask is decided here and nowhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum As<'a> {
    Customer,
    Employee(Option<&'a str>),
    /// By the name of its API key.
    Agent(&'a str),
    Staff(&'a str),
}
impl As<'_> {
    fn parts(&self) -> (&'static str, Option<&str>) {
        match self {
            As::Customer => ("customer", None),
            As::Employee(e) => ("employee", *e),
            As::Agent(k) => ("agent", Some(k)),
            As::Staff(k) => ("staff", Some(k)),
        }
    }
}

pub struct Question<'a> {
    pub agent: &'a str,
    pub who: As<'a>,
    pub text: String,
    pub input: Value,
    pub conversation: Option<Uuid>,
    /// The question it was working on when it asked this one.
    pub parent: Option<Uuid>,
    /// The same key again is the same question.
    pub key: String,
}

pub async fn ask(pool: &PgPool, tenant: Uuid, q: Question<'_>, now: DateTime<Utc>) -> Result<Task> {
    let (asked_as, asked_by) = q.who.parts();
    let text = q.text.trim().replace('\0', "");
    if text.is_empty() || text.chars().count() > MAX_QUESTION {
        return Err(Error::Invalid(format!("a question has 1 to {MAX_QUESTION} characters")));
    }
    if q.key.is_empty() || q.key.len() > 300 {
        return Err(Error::Invalid("the key of a request has 1 to 200 characters".into()));
    }
    // Nobody gets somebody else's answer by using their key.
    let key = format!("{asked_as}:{}:{}:{}", asked_by.unwrap_or_default(), q.agent, q.key);
    let again: Option<Task> = sqlx::query_as(&format!(
        "SELECT {TASK} FROM agent_tasks WHERE tenant_id=$1 AND request_key=$2"
    ))
    .bind(tenant)
    .bind(&key)
    .fetch_optional(pool)
    .await?;
    if let Some(t) = again {
        // For a conversation the key is a message of ours, so it is the same.
        if matches!(q.who, As::Agent(_) | As::Staff(_)) && t.question != text {
            return Err(Error::Conflict("this request id was used for another question".into()));
        }
        return Ok(t);
    }
    let a = get(pool, tenant, q.agent).await?;
    let may = match q.who {
        As::Staff(_) => true,
        // To an agent, one it may not ask does not exist.
        As::Agent(_) if !a.open_to_agents || !a.active => return Err(Error::NotFound("agent")),
        As::Agent(_) => true,
        As::Customer | As::Employee(_) => a.parties.iter().any(|p| p == asked_as),
    };
    if !may {
        return Err(Error::Conflict(format!(
            "the agent '{}' is not for questions of a {asked_as}",
            a.key
        )));
    }
    if !a.active {
        return Err(Error::Conflict(format!("the agent '{}' is switched off", a.key)));
    }
    let depth = match q.parent {
        None => 0,
        Some(p) => {
            let found: Option<i32> =
                sqlx::query_scalar("SELECT depth FROM agent_tasks WHERE tenant_id=$1 AND id=$2 AND state='working'")
                    .bind(tenant)
                    .bind(p)
                    .fetch_optional(pool)
                    .await?;
            found.ok_or_else(|| Error::Invalid("parent_task_id is no question that is being worked on".into()))? + 1
        }
    };
    if depth >= MAX_DEPTH {
        return Err(Error::Conflict(format!(
            "at most {MAX_DEPTH} agents can ask each other in a row"
        )));
    }
    if let As::Agent(k) = q.who {
        if let Some(wait) = limits::take(pool, &format!("agent-asks:{tenant}:{k}"), PER_MINUTE, now).await? {
            return Err(Error::TooMany(wait.num_seconds().max(1)));
        }
    }
    if let Some(why) = usage::full(pool, tenant, "agent_tasks", now).await? {
        return Err(Error::Conflict(why));
    }
    let made: Option<Task> = sqlx::query_as(&format!(
        "INSERT INTO agent_tasks (id, tenant_id, agent, conversation_id, parent_id, depth, asked_as, asked_by, request_key, question, input,
            next_at, deadline_at, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$12)
         ON CONFLICT (tenant_id, request_key) DO UPDATE SET request_key=EXCLUDED.request_key RETURNING {TASK}"
    ))
    .bind(Uuid::new_v4())
    .bind(tenant)
    .bind(&a.key)
    .bind(q.conversation)
    .bind(q.parent)
    .bind(depth)
    .bind(asked_as)
    .bind(asked_by)
    .bind(&key)
    .bind(text)
    .bind(q.input)
    .bind(now)
    .bind(now + Duration::seconds(a.deadline()))
    .fetch_optional(pool)
    .await?;
    made.ok_or(Error::NotFound("agent task"))
}

/// To an agent, only what it asked itself.
pub async fn task(pool: &PgPool, tenant: Uuid, id: Uuid, asked_by: Option<&str>) -> Result<Task> {
    sqlx::query_as(&format!(
        "SELECT {TASK} FROM agent_tasks WHERE tenant_id=$1 AND id=$2 AND ($3::text IS NULL OR (asked_as='agent' AND asked_by=$3))"
    ))
    .bind(tenant)
    .bind(id)
    .bind(asked_by)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::NotFound("agent task"))
}

#[derive(Debug, Default, Deserialize)]
pub struct Which {
    pub agent: Option<String>,
    pub state: Option<String>,
    pub limit: Option<i64>,
}

pub async fn tasks(pool: &PgPool, tenant: Uuid, w: &Which) -> Result<Vec<Task>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {TASK} FROM agent_tasks WHERE tenant_id=$1 AND ($2::text IS NULL OR agent=$2) AND ($3::text IS NULL OR state=$3)
         ORDER BY created_at DESC, id LIMIT $4"
    ))
    .bind(tenant)
    .bind(&w.agent)
    .bind(&w.state)
    .bind(w.limit.unwrap_or(50).clamp(1, 200))
    .fetch_all(pool)
    .await?)
}

impl WhatsApp {
    /// Asks the agent what it can do, which also shows whether it is there.
    pub async fn check_agent(&self, tenant: Uuid, key: &str) -> Result<Agent> {
        let a = get(self.pool(), tenant, key).await?;
        let found = match a.link() {
            Ok(l) => l.discover(&self.connect, &a).await.map_err(|f| f.to_string()),
            Err(e) => Err(e),
        };
        let (found, issue) = match found {
            Ok(f) => (Some(f), None),
            Err(e) => (None, Some(e)),
        };
        Ok(sqlx::query_as(&format!(
            "UPDATE agents SET status=CASE WHEN $3::text IS NULL THEN 'connected' ELSE 'error' END, issue=$3, found=COALESCE($4, found), checked_at=$5
             WHERE tenant_id=$1 AND key=$2 RETURNING {COLS}"
        ))
        .bind(tenant)
        .bind(key)
        .bind(issue)
        .bind(found)
        .bind(self.now())
        .fetch_one(self.pool())
        .await?)
    }

    pub async fn cancel_task(&self, tenant: Uuid, id: Uuid, asked_by: Option<&str>) -> Result<Task> {
        let t = task(self.pool(), tenant, id, asked_by).await?;
        let stopped = sqlx::query(
            "UPDATE agent_tasks SET state='cancelled', next_at=NULL, finished_at=$2 WHERE id=$1 AND state IN ('queued','working')",
        )
        .bind(id)
        .bind(self.now())
        .execute(self.pool())
        .await?;
        if stopped.rows_affected() == 0 {
            return Err(Error::Conflict(format!("it is already {}", t.state)));
        }
        self.call_off(&t).await;
        task(self.pool(), tenant, id, asked_by).await
    }

    /// Only a courtesy to the agent.
    async fn call_off(&self, t: &Task) {
        let Some(remote) = &t.remote_id else { return };
        let Ok(a) = get(self.pool(), t.tenant_id, &t.agent).await else {
            return;
        };
        if let Ok(l) = a.link() {
            if let Err(e) = l.cancel(&self.connect, &a, t, remote).await {
                tracing::info!(task = %t.id, error = %e, "the agent was not told to stop");
            }
        }
    }

    pub async fn ask_agents(&self, limit: i64) -> Result<usize> {
        let now = self.now();
        let due: Vec<Task> = sqlx::query_as(&format!(
            "UPDATE agent_tasks SET next_at=$2 WHERE id IN (SELECT id FROM agent_tasks WHERE next_at <= $1 ORDER BY next_at LIMIT $3
                FOR UPDATE SKIP LOCKED) RETURNING {TASK}"
        ))
        .bind(now)
        .bind(now + Duration::seconds(LEASE_SECONDS))
        .bind(limit)
        .fetch_all(self.pool())
        .await?;
        let n = due.len();
        futures::stream::iter(due)
            .for_each_concurrent(8, |t| async move {
                if let Err(e) = self.advance(&t).await {
                    tracing::error!(task = %t.id, error = %e, "could not take a question to an agent further");
                }
            })
            .await;
        Ok(n)
    }

    async fn advance(&self, t: &Task) -> Result<()> {
        let (pool, now) = (self.pool(), self.now());
        let a = match get(pool, t.tenant_id, &t.agent).await {
            Ok(a) if a.active => a,
            Ok(_) | Err(Error::NotFound(_)) => {
                return self
                    .finish(t, Err("the agent was removed or switched off".into()))
                    .await
            }
            Err(e) => return Err(e),
        };
        let link = match a.link() {
            Ok(l) => l,
            Err(e) => return self.finish(t, Err(e)).await,
        };
        if now >= t.deadline_at {
            self.call_off(t).await;
            let why = t.error.clone().unwrap_or_else(|| "it took too long".into());
            return self.finish(t, Err(format!("no answer in time: {why}"))).await;
        }
        let step = match &t.remote_id {
            Some(r) => link.look(&self.connect, &a, t, r).await,
            None => {
                // Whoever was asking is gone, and it may have been asked.
                if t.state == "working" && !link.repeatable() {
                    return self
                        .finish(t, Err("interrupted; it may have worked on it".into()))
                        .await;
                }
                // A restriction set since then still counts.
                if let Some(c) = t.conversation_id {
                    let c = conversations::get(pool, t.tenant_id, c).await?;
                    match conversations::may_share(pool, t.tenant_id, &c).await {
                        Ok(()) => {}
                        Err(Error::Conflict(why)) => return self.finish(t, Err(why)).await,
                        Err(e) => return Err(e),
                    }
                }
                let ours = sqlx::query("UPDATE agent_tasks SET state='working', attempts=attempts+1 WHERE id=$1 AND state IN ('queued','working')")
                    .bind(t.id)
                    .execute(pool)
                    .await?;
                if ours.rows_affected() == 0 {
                    return Ok(()); // Cancelled meanwhile.
                }
                link.ask(&self.connect, &a, t).await
            }
        };
        let f = match step {
            Ok(Step::Done(s)) => {
                self.well(&a, None).await?;
                return self.finish(t, Ok(s)).await;
            }
            Ok(Step::Failed(e)) => return self.finish(t, Err(e)).await,
            Ok(Step::Working(remote)) => {
                // Often at first, then less.
                let age = (now - t.created_at).num_seconds();
                return self
                    .later(
                        t,
                        "working",
                        Some(&remote),
                        None,
                        Duration::seconds((age / 10).clamp(1, 30)),
                    )
                    .await;
            }
            Err(f) => f,
        };
        if f.issue {
            self.well(&a, Some(&f.to_string())).await?;
        }
        let why = f.to_string();
        let wait = f.hold.unwrap_or_else(|| Duration::seconds(2 << t.attempts.clamp(0, 5)));
        match (f.kind, &t.remote_id) {
            // Looking again never does harm.
            (SendError::NotAccepted(_) | SendError::NoAnswer(_), Some(r)) => {
                self.later(t, "working", Some(r), Some(&why), wait).await
            }
            (SendError::NotAccepted(_), None) => self.later(t, "queued", None, Some(&why), wait).await,
            (SendError::NoAnswer(_), None) if link.repeatable() && t.attempts < 2 => {
                self.later(t, "queued", None, Some(&why), wait).await
            }
            _ => self.finish(t, Err(why)).await,
        }
    }

    async fn well(&self, a: &Agent, issue: Option<&str>) -> Result<()> {
        sqlx::query(
            "UPDATE agents SET status=CASE WHEN $3::text IS NULL THEN 'connected' ELSE 'error' END, issue=$3 WHERE tenant_id=$1 AND key=$2
                AND (issue IS DISTINCT FROM $3 OR status='unchecked')",
        )
        .bind(a.tenant_id)
        .bind(&a.key)
        .bind(issue)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn later(
        &self,
        t: &Task,
        state: &str,
        remote: Option<&str>,
        why: Option<&str>,
        wait: Duration,
    ) -> Result<()> {
        let now = self.now();
        sqlx::query(
            "UPDATE agent_tasks SET state=$2, remote_id=COALESCE($3, remote_id), error=$4, next_at=LEAST($5, GREATEST(deadline_at, $6))
             WHERE id=$1 AND state IN ('queued','working')",
        )
        .bind(t.id)
        .bind(state)
        .bind(remote)
        .bind(why)
        .bind(now + wait)
        .bind(now)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn finish(&self, t: &Task, how: Result<Said, String>) -> Result<()> {
        let now = self.now();
        let cut = |s: &str| s.replace('\0', "").trim().chars().take(MAX_ANSWER).collect::<String>();
        let answered = how.is_ok();
        let (said, error) = match how {
            Ok(s) => (s, None),
            Err(e) => (Said::default(), Some(cut(&e))),
        };
        let mut tx = self.pool().begin().await?;
        let ours = sqlx::query(
            "UPDATE agent_tasks SET state=CASE WHEN $2 THEN 'done' ELSE 'failed' END, answer=$3, needs_person=$4, reason=NULLIF($5, ''), error=$6,
                next_at=NULL, finished_at=$7 WHERE id=$1 AND state IN ('queued','working')",
        )
        .bind(t.id)
        .bind(answered)
        .bind(answered.then(|| cut(&said.text)))
        .bind(said.needs_person)
        .bind(cut(&said.reason))
        .bind(&error)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if ours.rows_affected() > 0 {
            if answered {
                sqlx::query("SELECT count_usage($1,$2,'agent_tasks',$3)")
                    .bind(t.tenant_id)
                    .bind(now)
                    .bind(&t.agent)
                    .execute(&mut *tx)
                    .await?;
            }
            // Whoever waits for it looks now.
            sqlx::query("UPDATE conversations SET auto_due_at=$2 WHERE id=$1 AND auto_due_at IS NOT NULL")
                .bind(t.conversation_id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if let Some(e) = error {
            tracing::warn!(task = %t.id, agent = %t.agent, error = %e, "an agent did not answer");
        }
        Ok(())
    }

    /// For those who wait on the line. After `patience` it may still be working.
    pub async fn wait_for(&self, tenant: Uuid, id: Uuid, asked_by: Option<&str>, patience: Wait) -> Result<Task> {
        let until = std::time::Instant::now() + patience;
        loop {
            let t = task(self.pool(), tenant, id, asked_by).await?;
            if !["queued", "working"].contains(&t.state.as_str()) || std::time::Instant::now() >= until {
                return Ok(t);
            }
            tokio::time::sleep(Wait::from_millis(300)).await;
        }
    }
}
