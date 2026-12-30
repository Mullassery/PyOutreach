//! Data-subject requests from PyDSR (`dsr-task.v1`), restrictions, and the
//! memory of who was erased.
//!
//! `POST /v1/dsr/tasks?tenant_id=` answers with PyDSR's outcomes, like the
//! other repositories in the stack:
//!
//! * `erasure`: everything about the person is deleted, and their id is kept
//!   as a fingerprint so a late event or a repeated sync is ignored. Visits
//!   that PyTagShield sent under their scrambled id go too, given its salt.
//! * `access`, `portability`: what is held, in `data`.
//! * `restriction` (Art. 18): journeys stop, nothing is sent, none starts.
//! * `objection` (Art. 21): no more marketing; transactional messages go on.
//! * `rectification`: PyCustomerHub does it. Without PyCustomerHub, values in
//!   the stored profile are corrected.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::intake::{check_id, lock_customer, Intake};
use crate::{audit, customers, Error, Result, Tx};

#[derive(Debug, Deserialize)]
pub struct Task {
    schema: String,
    task_id: String,
    request_id: String,
    request_type: String,
    subject_id: String,
    #[serde(default)]
    identifiers: BTreeMap<String, String>,
    #[serde(default)]
    scope: Vec<String>,
    #[serde(default)]
    rectification: serde_json::Map<String, Value>,
}

#[derive(Debug, Serialize)]
pub struct Answer {
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

fn answer(outcome: &'static str, detail: impl Into<String>) -> Answer {
    Answer {
        outcome,
        detail: Some(detail.into()),
        data: None,
    }
}

fn fingerprint(tenant: Uuid, id: &str) -> String {
    hex::encode(Sha256::digest(format!("pyoutreach-erased:{tenant}:{id}")))
}

pub async fn is_erased(db: &mut PgConnection, tenant: Uuid, id: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM erased_customers WHERE tenant_id=$1 AND fingerprint=$2)")
            .bind(tenant)
            .bind(fingerprint(tenant, id))
            .fetch_one(db)
            .await?,
    )
}

pub(crate) async fn remember_erased(tx: &mut Tx<'_>, tenant: Uuid, ids: &[String], now: DateTime<Utc>) -> Result<()> {
    let prints: Vec<String> = ids.iter().map(|id| fingerprint(tenant, id)).collect();
    sqlx::query("INSERT INTO erased_customers SELECT $1, f, $3 FROM unnest($2::text[]) f ON CONFLICT DO NOTHING")
        .bind(tenant)
        .bind(prints)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// What PyTagShield sends instead of this `distinct_id`: the same value as
/// `pytagshield_core::minimize::salted_hash`.
fn scramble(salt: &str, id: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(format!("{salt}\u{1f}{id}"))))
}

/// The scrambled forms of these ids. An email address may have been sent as
/// typed or in lower case.
fn scrambled<'a>(salt: &str, ids: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for id in ids.into_iter().map(str::trim) {
        // PyTagShield's own name for an event without an id is not a person,
        // and an id that is scrambled already is never scrambled again.
        if id.is_empty() || id == "_anonymous" || id.starts_with("sha256:") {
            continue;
        }
        out.insert(scramble(salt, id));
        if id.contains('@') {
            out.insert(scramble(salt, &id.to_lowercase()));
        }
    }
    out
}

/// Every id known to be this customer: merged ones, consent subjects, visitors.
pub(crate) async fn ids_of(db: &mut PgConnection, tenant: Uuid, customer: &str) -> Result<Vec<String>> {
    let mut ids: Vec<String> = sqlx::query_scalar(
        "SELECT alias_id FROM customer_aliases WHERE tenant_id=$1 AND customer_id=$2
         UNION SELECT subject_id FROM consent_state WHERE tenant_id=$1 AND customer_id=$2
         UNION SELECT anonymous_id FROM analytics_identities WHERE tenant_id=$1 AND customer_id=$2",
    )
    .bind(tenant)
    .bind(customer)
    .fetch_all(db)
    .await?;
    if !ids.iter().any(|id| id == customer) {
        ids.push(customer.to_string());
    }
    Ok(ids)
}

/// The scrambled ids PyTagShield may have sent for this customer, given what
/// `ids_of` found and the email address in a stored profile.
pub(crate) async fn scrambled_ids_of(
    db: &mut PgConnection,
    tenant: Uuid,
    salt: &str,
    customer: &str,
    ids: &[String],
) -> Result<BTreeSet<String>> {
    let emails: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT unnest(ARRAY[profile->>'email', profile #>> '{core/contact@1.0,email}'])
         FROM customers WHERE tenant_id=$1 AND customer_id=$2",
    )
    .bind(tenant)
    .bind(customer)
    .fetch_all(db)
    .await?;
    let emails = emails.iter().flatten();
    Ok(scrambled(salt, ids.iter().chain(emails).map(String::as_str)))
}

/// Those of these visitors that are not known to be someone other than
/// `person`. A browser can be shared.
pub(crate) async fn not_of_others(
    db: &mut PgConnection,
    tenant: Uuid,
    visitors: &BTreeSet<String>,
    person: &[String],
) -> Result<Vec<String>> {
    let visitors: Vec<&str> = visitors.iter().map(String::as_str).collect();
    Ok(sqlx::query_scalar(
        "SELECT v FROM unnest($2::text[]) v WHERE NOT EXISTS (SELECT 1 FROM analytics_identities i
            WHERE i.tenant_id=$1 AND i.anonymous_id=v AND i.customer_id <> ALL($3))",
    )
    .bind(tenant)
    .bind(visitors)
    .bind(person)
    .fetch_all(db)
    .await?)
}

/// The person came back: accept their data again.
pub async fn forget_erasure(intake: &Intake, tenant: Uuid, id: &str, actor: &str) -> Result<()> {
    let now = intake.clock.now();
    let mut prints = vec![fingerprint(tenant, id)];
    if let Some(salt) = &intake.tag_salt {
        prints.extend(scrambled(salt, [id]).iter().map(|s| fingerprint(tenant, s)));
    }
    let mut tx = intake.pool.begin().await?;
    let n = sqlx::query("DELETE FROM erased_customers WHERE tenant_id=$1 AND fingerprint=ANY($2)")
        .bind(tenant)
        .bind(prints)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(Error::NotFound("erasure"));
    }
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "customer.erasure_lifted",
        "customer",
        json!({}),
    )
    .await?;
    Ok(tx.commit().await?)
}

pub async fn restrictions(db: &mut PgConnection, tenant: Uuid, customer: &str) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT scope FROM processing_restrictions WHERE tenant_id=$1 AND customer_id=$2
         UNION SELECT 'archived' FROM customers WHERE tenant_id=$1 AND customer_id=$2 AND archived ORDER BY scope",
    )
    .bind(tenant)
    .bind(customer)
    .fetch_all(db)
    .await?)
}

/// `archived` comes from the customer record, not from a request.
pub(crate) fn stops_everything(scope: &str) -> bool {
    scope == "all" || scope == "archived"
}

/// Ends the customer's journeys and withdraws what is unsent.
pub(crate) async fn stop_journeys(
    tx: &mut Tx<'_>,
    tenant: Uuid,
    customer: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let active = "SELECT id FROM executions WHERE tenant_id=$1 AND customer_id=$2 AND finished_at IS NULL";
    for sql in [
        format!("DELETE FROM event_subscriptions WHERE execution_id IN ({active}) AND $3::timestamptz IS NOT NULL AND $4::text IS NOT NULL"),
        "UPDATE outbox_messages SET status='suppressed', finished_at=$3, lease_token=NULL, lease_until=NULL,
            detail=jsonb_build_object('reason', $4::text) WHERE tenant_id=$1 AND customer_id=$2 AND status='queued'"
            .into(),
        "UPDATE executions SET status='exited', exit_reason=$4, wake_at=NULL, lease_token=NULL,
            lease_until=NULL, finished_at=$3, updated_at=$3 WHERE tenant_id=$1 AND customer_id=$2 AND finished_at IS NULL"
            .into(),
    ] {
        sqlx::query(&sql).bind(tenant).bind(customer).bind(now).bind(reason).execute(&mut **tx).await?;
    }
    Ok(())
}

/// Scope `all` also ends the customer's journeys. The gate in `outbox` takes
/// the same customer lock, so nothing is sent after this returns.
pub async fn restrict(
    pool: &PgPool,
    tenant: Uuid,
    customer: &str,
    scopes: &[String],
    request_id: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    check_id("customer_id", customer)?;
    let (mut tx, customer) = lock_customer(pool, tenant, customer).await?;
    for scope in scopes {
        check_id("scope", scope)?;
        sqlx::query("INSERT INTO processing_restrictions VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING")
            .bind(tenant)
            .bind(&customer)
            .bind(scope)
            .bind(request_id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
    }
    if scopes.iter().any(|s| stops_everything(s)) {
        stop_journeys(&mut tx, tenant, &customer, "processing_restricted", now).await?;
    }
    Ok(tx.commit().await?)
}

pub async fn lift(
    pool: &PgPool,
    tenant: Uuid,
    customer: &str,
    scope: &str,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let (mut tx, customer) = lock_customer(pool, tenant, customer).await?;
    let n = sqlx::query("DELETE FROM processing_restrictions WHERE tenant_id=$1 AND customer_id=$2 AND scope=$3")
        .bind(tenant)
        .bind(&customer)
        .bind(scope)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(Error::NotFound("restriction"));
    }
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "restriction.lift",
        "customer",
        json!({"scope": scope}),
    )
    .await?;
    Ok(tx.commit().await?)
}

/// Consent and restrictions for one customer, for support staff.
pub async fn overview(pool: &PgPool, tenant: Uuid, customer: &str) -> Result<Value> {
    let (mut tx, id) = lock_customer(pool, tenant, customer).await?;
    let consent: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('subject_id', subject_id, 'record', record, 'latest_revision', latest_revision,
            'needs_reconciliation', needs_reconciliation, 'updated_at', updated_at)
         FROM consent_state WHERE tenant_id=$1 AND (customer_id=$2 OR (customer_id IS NULL AND subject_id=$2)) ORDER BY subject_id",
    )
    .bind(tenant)
    .bind(&id)
    .fetch_all(&mut *tx)
    .await?;
    let mut allowed = json!({});
    for channel in ["email", "sms", "push", "whatsapp"] {
        let local = crate::consent::check(&mut tx, tenant, &id, channel, "marketing", None, Utc::now()).await?;
        allowed[channel] = match local {
            crate::consent::Local::Allowed => json!("allowed"),
            crate::consent::Local::NoOpinion => json!("not_recorded_here"),
            crate::consent::Local::Blocked(why) => json!({"blocked": why}),
            crate::consent::Local::Hold(why) => json!({"held": why}),
        };
    }
    Ok(json!({
        "customer_id": id, "consent": consent, "marketing": allowed,
        "restrictions": restrictions(&mut tx, tenant, &id).await?,
        "erased": is_erased(&mut tx, tenant, customer).await?,
    }))
}

pub async fn handle(intake: &Intake, tenant: Uuid, task: &Task) -> Result<Answer> {
    if task.schema != "dsr-task.v1" {
        return Err(Error::Invalid("unsupported schema, expected dsr-task.v1".into()));
    }
    let now = intake.clock.now();
    let found = find(intake, tenant, task).await?;
    let result = match task.request_type.as_str() {
        // Does not depend on finding the person.
        "automated_decision_review" => answer("not_found", "no_automated_decisions"),
        // Never report "not found" for someone who could not be looked up.
        _ if found.unsearchable => answer("failed", "needs_profile_id"),
        "erasure" => {
            // Asked first: erasing the customer deletes these visits as well.
            let visitors = visitors_of(intake, tenant, &found).await?;
            let mut deleted = visited(&intake.pool, tenant, &visitors).await?;
            for id in &found.ids {
                deleted |= known(&intake.pool, tenant, id).await?;
                intake.erase_customer(tenant, id, "pydsr").await?;
            }
            for visitor in &found.visitors {
                intake.erase_customer(tenant, visitor, "pydsr").await?;
            }
            let mut tx = intake.pool.begin().await?;
            sqlx::query("DELETE FROM consent_state WHERE tenant_id=$1 AND subject_id=ANY($2)")
                .bind(tenant)
                .bind(&found.subjects)
                .execute(&mut *tx)
                .await?;
            remember_erased(&mut tx, tenant, &found.subjects, now).await?;
            tx.commit().await?;
            if deleted {
                answer("done", "erased")
            } else {
                answer("not_found", "tombstoned")
            }
        }
        "access" | "portability" => {
            let mut ids = found.ids.clone();
            ids.extend(visitors_of(intake, tenant, &found).await?);
            let data = export(&intake.pool, tenant, &ids).await?;
            let empty = data
                .as_object()
                .is_some_and(|o| o.values().all(|v| v.as_array().is_some_and(Vec::is_empty)));
            if empty {
                answer("not_found", "nothing_held")
            } else {
                Answer {
                    outcome: "done",
                    detail: None,
                    data: Some(data),
                }
            }
        }
        "rectification" => {
            let mut tx = intake.pool.begin().await?;
            let (mut held, mut missing) = (false, BTreeSet::new());
            for id in &found.ids {
                if customers::exists(&mut tx, tenant, id).await? {
                    held = true;
                    missing.extend(customers::correct(&mut tx, tenant, id, &task.rectification).await?);
                }
            }
            tx.commit().await?;
            match (held, missing.is_empty()) {
                (false, _) => answer("not_found", "no_profile_held"),
                (true, true) => answer("done", "corrected"),
                // The field names only, never the values.
                (true, false) => answer(
                    "failed",
                    format!("fields_not_held:{}", missing.into_iter().collect::<Vec<_>>().join("+")),
                ),
            }
        }
        // Recorded even for someone not seen yet, so a later sync respects it.
        kind @ ("restriction" | "objection") => {
            let scopes = match kind {
                "restriction" => vec!["all".to_string()],
                _ if task.scope.is_empty() => vec!["direct_marketing".to_string()],
                _ => task.scope.clone(),
            };
            for id in &found.ids {
                restrict(&intake.pool, tenant, id, &scopes, &task.request_id, now).await?;
            }
            answer("done", format!("{kind}:{}", scopes.join("+")))
        }
        _ => answer("failed", "unsupported_request_type"),
    };
    sqlx::query(
        "INSERT INTO dsr_task_log (tenant_id, request_id, task_id, request_type, outcome, detail, created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(tenant)
    .bind(&task.request_id)
    .bind(&task.task_id)
    .bind(&task.request_type)
    .bind(result.outcome)
    .bind(&result.detail)
    .bind(now)
    .execute(&intake.pool)
    .await?;
    Ok(result)
}

struct Found {
    ids: Vec<String>,
    subjects: Vec<String>,
    /// The scrambled ids PyTagShield may have sent for ids in the task.
    visitors: Vec<String>,
    /// Only identifiers such as an email address were given, and no stored
    /// profile has them.
    unsearchable: bool,
}

async fn find(intake: &Intake, tenant: Uuid, task: &Task) -> Result<Found> {
    let pool = &intake.pool;
    let given = |names: &[&str]| -> Vec<String> {
        let values = names.iter().filter_map(|n| task.identifiers.get(*n));
        values.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).collect()
    };
    let mut subjects = given(&["subject_id"]);
    subjects.push(task.subject_id.clone());
    for id in &subjects {
        check_id("subject_id", id)?;
    }
    let linked: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT customer_id FROM consent_state WHERE tenant_id=$1 AND subject_id=ANY($2) AND customer_id IS NOT NULL",
    )
    .bind(tenant)
    .bind(&subjects)
    .fetch_all(pool)
    .await?;
    let mut ids: BTreeSet<String> = given(&["profile_id", "customer_id"])
        .into_iter()
        .chain(linked)
        .collect();
    for field in ["email", "phone"] {
        for value in given(&[field]) {
            ids.extend(customers::find(pool, tenant, field, &value).await?);
        }
    }
    for s in &subjects {
        let erased = is_erased(&mut *pool.acquire().await?, tenant, s).await?;
        if erased || known(pool, tenant, s).await? {
            ids.insert(s.clone());
        }
    }
    if let Some(salt) = &intake.tag_salt {
        // Visits under the scrambled form of an id that names a person, not a
        // browser, can say which customer that person is.
        let names = given(&["profile_id", "customer_id", "email", "phone"]);
        let named: Vec<String> = scrambled(salt, names.iter().chain(&subjects).map(String::as_str))
            .into_iter()
            .collect();
        let linked: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT customer_id FROM analytics_identities WHERE tenant_id=$1 AND anonymous_id=ANY($2)",
        )
        .bind(tenant)
        .bind(named)
        .fetch_all(pool)
        .await?;
        ids.extend(linked);
    }
    let others = task.identifiers.keys().any(|k| k != "subject_id");
    let unsearchable = ids.is_empty() && others;
    if ids.is_empty() {
        // The subject id is all there is to go by, and it may be our id.
        ids.extend(subjects.iter().cloned());
    }
    let ids: Vec<String> = ids.into_iter().collect();
    let visitors = match &intake.tag_salt {
        Some(salt) => {
            let given = task.identifiers.values().chain(&subjects).map(String::as_str);
            not_of_others(&mut *pool.acquire().await?, tenant, &scrambled(salt, given), &ids).await?
        }
        None => vec![],
    };
    Ok(Found {
        ids,
        subjects,
        visitors,
        unsearchable,
    })
}

const HELD_IN: &[&str] = &[
    "executions",
    "archived_executions",
    "archived_audience_members",
    "event_inbox",
    "audience_members",
    "devices",
    "quarantine",
    "consent_state",
    "processing_restrictions",
    "customer_aliases",
    "customers",
    "channel_permissions",
    "topic_choices",
    "analytics_events",
    "suppressed_addresses",
    "conversations",
];

async fn known(pool: &PgPool, tenant: Uuid, id: &str) -> Result<bool> {
    let any: Vec<String> = HELD_IN
        .iter()
        .map(|t| format!("EXISTS (SELECT 1 FROM {t} WHERE tenant_id=$1 AND customer_id=$2)"))
        .collect();
    let alias = "EXISTS (SELECT 1 FROM customer_aliases WHERE tenant_id=$1 AND alias_id=$2)";
    Ok(sqlx::query_scalar(&format!("SELECT {} OR {alias}", any.join(" OR ")))
        .bind(tenant)
        .bind(id)
        .fetch_one(pool)
        .await?)
}

/// Every scrambled id that may be this person's: of the ids in the task, and
/// of those known for the customers it is about.
async fn visitors_of(intake: &Intake, tenant: Uuid, found: &Found) -> Result<Vec<String>> {
    let mut visitors = found.visitors.clone();
    if let Some(salt) = &intake.tag_salt {
        let mut db = intake.pool.acquire().await?;
        for id in &found.ids {
            let own = ids_of(&mut db, tenant, id).await?;
            let scrambled = scrambled_ids_of(&mut db, tenant, salt, id, &own).await?;
            visitors.extend(not_of_others(&mut db, tenant, &scrambled, &own).await?);
        }
    }
    Ok(visitors)
}

/// Whether visits are held under these ids that belong to no customer yet.
async fn visited(pool: &PgPool, tenant: Uuid, visitors: &[String]) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM analytics_events WHERE tenant_id=$1 AND anonymous_id=ANY($2) AND customer_id IS NULL)",
    )
    .bind(tenant)
    .bind(visitors)
    .fetch_one(pool)
    .await?)
}

async fn export(pool: &PgPool, tenant: Uuid, ids: &[String]) -> Result<Value> {
    let mut all: Vec<String> = sqlx::query_scalar(
        "SELECT customer_id FROM customer_aliases WHERE tenant_id=$1 AND alias_id=ANY($2)
         UNION SELECT alias_id FROM customer_aliases WHERE tenant_id=$1 AND customer_id=ANY($2)",
    )
    .bind(tenant)
    .bind(ids)
    .fetch_all(pool)
    .await?;
    all.extend_from_slice(ids);
    let mut out = json!({});
    for (name, sql) in [
        ("journeys", "SELECT jsonb_build_object('journey', j.name, 'version', e.version, 'status', e.status, 'started_at', e.created_at,
            'finished_at', e.finished_at, 'event', e.event, 'variables', e.vars) v
            FROM executions e JOIN journeys j ON j.id=e.journey_id WHERE e.tenant_id=$1 AND e.customer_id=ANY($2) ORDER BY e.created_at"),
        ("archived_journeys", "SELECT jsonb_build_object('journey', j.name, 'version', e.version, 'status', e.status, 'started_at', e.created_at,
            'finished_at', e.finished_at, 'event', e.event, 'variables', e.vars) v
            FROM archived_executions e JOIN journeys j ON j.id=e.journey_id WHERE e.tenant_id=$1 AND e.customer_id=ANY($2) ORDER BY e.created_at"),
        // Archived messages keep no content.
        ("archived_messages", "SELECT jsonb_build_object('channel', channel, 'purpose', purpose, 'template', template,
            'status', status, 'created_at', created_at, 'finished_at', finished_at) v
            FROM archived_messages WHERE tenant_id=$1 AND customer_id=ANY($2) ORDER BY created_at"),
        ("messages", "SELECT jsonb_build_object('channel', channel, 'purpose', purpose, 'template', template, 'content', rendered,
            'status', status, 'created_at', created_at, 'finished_at', finished_at) v
            FROM outbox_messages WHERE tenant_id=$1 AND customer_id=ANY($2) ORDER BY created_at"),
        ("events", "SELECT jsonb_build_object('event_type', event_type, 'occurred_at', occurred_at, 'data', data) v
            FROM event_inbox WHERE tenant_id=$1 AND customer_id=ANY($2) ORDER BY seq"),
        ("unprocessed", "SELECT jsonb_build_object('kind', kind, 'payload', payload, 'received_at', created_at) v
            FROM quarantine WHERE tenant_id=$1 AND customer_id=ANY($2) ORDER BY created_at"),
        ("audiences", "SELECT jsonb_build_object('audience', a.name, 'member', m.is_member, 'changed_at', m.changed_at) v
            FROM audience_members m JOIN audiences a USING (tenant_id, audience_id) WHERE m.tenant_id=$1 AND m.customer_id=ANY($2)
            UNION ALL SELECT jsonb_build_object('audience', a.name, 'member', m.is_member, 'changed_at', m.changed_at, 'archived', true)
            FROM archived_audience_members m JOIN audiences a USING (tenant_id, audience_id) WHERE m.tenant_id=$1 AND m.customer_id=ANY($2)"),
        // Device tokens are keys for sending to the device, so they stay out.
        ("devices", "SELECT jsonb_build_object('platform', platform, 'registered_at', created_at, 'last_seen_at', last_seen_at) v
            FROM devices WHERE tenant_id=$1 AND customer_id=ANY($2) ORDER BY created_at"),
        ("consent_records", "SELECT record v FROM consent_state WHERE tenant_id=$1 AND record IS NOT NULL
            AND (customer_id=ANY($2) OR subject_id=ANY($2))"),
        ("profile", "SELECT profile v FROM customers WHERE tenant_id=$1 AND customer_id=ANY($2)"),
        ("channel_permissions", "SELECT jsonb_build_object('channel', channel, 'allowed', allowed, 'source', source, 'decided_at', decided_at) v
            FROM channel_permissions WHERE tenant_id=$1 AND customer_id=ANY($2) ORDER BY channel"),
        ("suppressed_addresses", "SELECT jsonb_build_object('reason', reason, 'source', source, 'since', created_at) v
            FROM suppressed_addresses WHERE tenant_id=$1 AND customer_id=ANY($2) ORDER BY created_at"),
        ("topic_choices", "SELECT jsonb_build_object('topic', topic, 'wanted', wanted, 'source', source, 'decided_at', decided_at) v
            FROM topic_choices WHERE tenant_id=$1 AND customer_id=ANY($2) ORDER BY topic"),
        ("analytics", "SELECT jsonb_build_object('event', event_name, 'occurred_at', occurred_at, 'visitor_id', anonymous_id, 'source', source,
            'medium', medium, 'campaign', campaign_id, 'channel', channel, 'revenue', revenue, 'currency', currency, 'properties', properties) v
            FROM analytics_events WHERE tenant_id=$1
            AND (customer_id=ANY($2) OR (customer_id IS NULL AND anonymous_id=ANY($2))) ORDER BY occurred_at"),
        ("conversations", "SELECT jsonb_build_object('channel', c.channel, 'contact', c.contact, 'name', c.contact_name, 'summary', c.summary,
            'intent', c.intent, 'direction', m.direction, 'kind', m.kind, 'text', m.body, 'status', m.status, 'at', m.created_at) v
            FROM conversations c LEFT JOIN conversation_messages m ON m.conversation_id=c.id
            WHERE c.tenant_id=$1 AND c.customer_id=ANY($2) ORDER BY m.created_at"),
        ("asked_of_agents", "SELECT jsonb_build_object('agent', t.agent, 'question', t.question, 'with', t.input, 'answer', t.answer, 'at', t.created_at) v
            FROM agent_tasks t JOIN conversations c ON c.id=t.conversation_id
            WHERE t.tenant_id=$1 AND c.tenant_id=$1 AND c.customer_id=ANY($2) ORDER BY t.created_at"),
        ("restrictions", "SELECT jsonb_build_object('scope', scope, 'created_at', created_at) v
            FROM processing_restrictions WHERE tenant_id=$1 AND customer_id=ANY($2)"),
    ] {
        let rows: Vec<Value> = sqlx::query_scalar(sql).bind(tenant).bind(&all).fetch_all(pool).await?;
        out[name] = Value::Array(rows);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrambles_like_pytagshield() {
        // PyTagShield and PyCustomerHub check the same value.
        let known = "sha256:5dc19cef9c3a6b5dc52b25d32798a7f2cbceb056ce0ece2349b62a93305a0c6b";
        assert_eq!(scramble("testsalt", "u-42"), known);
        assert_eq!(scrambled("testsalt", [" u-42 ", "", "_anonymous", known]).len(), 1);
        assert_eq!(scrambled("testsalt", ["Ann@Example.com"]).len(), 2);
    }
}
