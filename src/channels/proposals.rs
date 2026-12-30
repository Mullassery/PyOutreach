//! What AI agents want to do. An agent can only put a proposal here; a
//! person approves it, and then it goes the same way as if that person had
//! written it, with every check made again at that moment.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::campaigns::{self, NewCampaign};
use super::replies::{self, NewReply};
use super::{conversations, WhatsApp};
use crate::auth::{Caller, Role};
use crate::journeys::Journeys;
use crate::{audit, Error, Result};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Proposal {
    pub id: Uuid,
    /// `reply` or `campaign`.
    pub kind: String,
    pub conversation_id: Option<Uuid>,
    pub body: Value,
    pub reason: Option<String>,
    /// `pending`, `approved` or `rejected`.
    pub status: String,
    pub proposed_by: String,
    pub created_at: DateTime<Utc>,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    /// The message or campaign that came of it.
    pub result_id: Option<Uuid>,
}

const COLS: &str =
    "id, kind, conversation_id, body, reason, status, proposed_by, created_at, decided_by, decided_at, result_id";
/// An agent that runs wild fills nobody's list.
const MAX_PENDING: i64 = 200;

pub enum Wish {
    Reply(Uuid, Box<NewReply>),
    Campaign(Box<NewCampaign>),
}

pub async fn add(
    pool: &PgPool,
    tenant: Uuid,
    wish: Wish,
    reason: Option<&str>,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Proposal> {
    let (kind, conversation, body) = match &wish {
        Wish::Reply(id, r) => {
            replies::check(&r.content).map_err(Error::Invalid)?;
            conversations::get(pool, tenant, *id).await?;
            (
                "reply",
                Some(*id),
                json!({"content": r.content, "reply_to": r.reply_to}),
            )
        }
        Wish::Campaign(c) => ("campaign", None, json!(c)),
    };
    let mut tx = pool.begin().await?;
    // A newer draft for the same conversation takes the place of the last.
    sqlx::query(
        "UPDATE agent_proposals SET status='rejected', decided_by='system', decided_at=$4
         WHERE tenant_id=$1 AND conversation_id=$2 AND proposed_by=$3 AND status='pending'",
    )
    .bind(tenant)
    .bind(conversation)
    .bind(actor)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let waiting: i64 =
        sqlx::query_scalar("SELECT count(*) FROM agent_proposals WHERE tenant_id=$1 AND status='pending'")
            .bind(tenant)
            .fetch_one(&mut *tx)
            .await?;
    if waiting >= MAX_PENDING {
        return Err(Error::Conflict(
            "too many proposals are waiting for a person already".into(),
        ));
    }
    let p: Proposal = sqlx::query_as(&format!(
        "INSERT INTO agent_proposals (id, tenant_id, kind, conversation_id, body, reason, proposed_by, created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING {COLS}"
    ))
    .bind(Uuid::new_v4())
    .bind(tenant)
    .bind(kind)
    .bind(conversation)
    .bind(body)
    .bind(reason.map(|r| r.chars().take(1000).collect::<String>()))
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "proposal.add",
        &p.id.to_string(),
        json!({"kind": kind}),
    )
    .await?;
    tx.commit().await?;
    Ok(p)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Which {
    pub status: Option<String>,
    pub conversation_id: Option<Uuid>,
    #[serde(rename = "sandbox")]
    _sandbox: Option<Uuid>,
}

pub async fn list(pool: &PgPool, tenant: Uuid, w: &Which, party: Option<&str>) -> Result<Vec<Proposal>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM agent_proposals WHERE tenant_id=$1 AND ($2::text IS NULL OR status=$2)
            AND ($3::uuid IS NULL OR conversation_id=$3)
            AND ($4::text IS NULL OR COALESCE((SELECT c.party FROM conversations c WHERE c.id=conversation_id), 'customer')=$4) ORDER BY created_at DESC LIMIT 200"
    ))
    .bind(tenant)
    .bind(&w.status)
    .bind(w.conversation_id)
    .bind(party)
    .fetch_all(pool)
    .await?)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approve {
    /// For a reply: the text as the person changed it.
    #[serde(default)]
    pub reply: Option<NewReply>,
}

impl WhatsApp {
    /// `decided` is `None` to turn it down.
    pub async fn decide(&self, j: &Journeys<'_>, by: &Caller, id: Uuid, decided: Option<&Approve>) -> Result<Proposal> {
        let mut tx = self.pool().begin().await?;
        // Locked, so that two people cannot both approve it.
        let p: Proposal = sqlx::query_as(&format!(
            "SELECT {COLS} FROM agent_proposals WHERE tenant_id=$1 AND id=$2
                AND ($3::text IS NULL OR COALESCE((SELECT c.party FROM conversations c WHERE c.id=conversation_id), 'customer')=$3) FOR UPDATE"
        ))
        .bind(j.tenant)
        .bind(id)
        .bind(by.party())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound("proposal"))?;
        if p.status != "pending" {
            return Err(Error::Conflict(format!("this proposal was {} already", p.status)));
        }
        let key = format!("proposal:{id}");
        let unreadable = |_| Error::Invalid("the proposal is not readable".into());
        let result = match (decided, p.conversation_id) {
            (None, _) => None,
            (Some(a), Some(conversation)) => {
                let reply = match &a.reply {
                    Some(r) => r.clone(),
                    None => serde_json::from_value(p.body.clone()).map_err(unreadable)?,
                };
                Some(
                    self.reply_in(&mut tx, j.tenant, conversation, &reply, Some(&key), j.actor)
                        .await?
                        .id,
                )
            }
            (Some(_), None) => {
                if by.role != Role::Admin {
                    return Err(Error::Conflict("only an administrator can approve a campaign".into()));
                }
                let c: NewCampaign = serde_json::from_value(p.body.clone()).map_err(unreadable)?;
                Some(campaigns::create_in(&mut tx, j, &c, Some(&key)).await?)
            }
        };
        let p: Proposal = sqlx::query_as(&format!(
            "UPDATE agent_proposals SET status=$2, decided_by=$3, decided_at=$4, result_id=$5 WHERE id=$1 RETURNING {COLS}"
        ))
        .bind(id)
        .bind(if decided.is_some() { "approved" } else { "rejected" })
        .bind(j.actor)
        .bind(j.now)
        .bind(result)
        .fetch_one(&mut *tx)
        .await?;
        let action = if decided.is_some() {
            "proposal.approve"
        } else {
            "proposal.reject"
        };
        audit(
            &mut tx,
            j.now,
            j.tenant,
            j.actor,
            action,
            &id.to_string(),
            json!({"proposed_by": p.proposed_by}),
        )
        .await?;
        tx.commit().await?;
        Ok(p)
    }
}
