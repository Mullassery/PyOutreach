//! PyConsent in PyOutreach: the consent ledger, and what it says about a
//! message. The consent platform decides; this keeps a copy and obeys it.
//!
//! PyCustomerHub is asked as well when it is configured, and the stricter
//! answer wins (see `outbox`). Without it, `customers` holds permission for
//! the channels PyConsent has no purpose for.

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::Sha256;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::canonical::{self, evaluate, parse_record, Context, Decision, Outcome, Policy, TAXONOMY};
use crate::intake::check_id;
use crate::privacy;
use crate::{customers, Error, Result};

/// `t=<unix>,v1=<hex HMAC-SHA256 of "<t>." + body>`: the signature both
/// PyConsent (`Consent-Signature`) and PyDSR (`X-DSR-Signature`) use.
pub fn verify_signature(secret: &str, header: &str, body: &[u8], now: i64) -> bool {
    let parts = header.split_once(',').and_then(|(t, v)| {
        let t = t.strip_prefix("t=")?;
        Some((t, t.parse::<i64>().ok()?, hex::decode(v.strip_prefix("v1=")?).ok()?))
    });
    let Some((text, t, given)) = parts else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(text.as_bytes());
    mac.update(b".");
    mac.update(body);
    !secret.is_empty() && now.abs_diff(t) <= 300 && mac.verify_slice(&given).is_ok()
}

/// `consent-event.v1`. Full validation of the record is `parse_record`'s.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsentEvent {
    schema: String,
    event_id: String,
    event_type: String,
    #[allow(dead_code)]
    consent_id: String,
    subject_id: String,
    consent_revision: i64,
    policy_version: String,
    effective_at: DateTime<Utc>,
    #[allow(dead_code)]
    source: String,
    proof_reference: Option<String>,
    changes: Option<Changes>,
    #[serde(default)]
    purposes: Option<Vec<String>>,
    record: Option<Value>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Changes {
    #[serde(default)]
    purposes: Map<String, Value>,
    #[serde(default)]
    vendors: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Applied {
    Applied,
    Duplicate,
    /// Older than what is known.
    Stale,
    /// A revision was skipped: marketing is held until a full record comes.
    Gap,
    /// A change to a record never received. Held likewise.
    NoBase,
    /// This person was erased, so nothing was stored.
    Erased,
}

#[derive(Debug, Serialize)]
pub struct Outcomes {
    pub status: Applied,
    pub revision: i64,
    pub needs_reconciliation: bool,
    /// Which customer this decides for. Null until the subject is linked.
    pub customer_id: Option<String>,
}

#[derive(sqlx::FromRow, Default)]
struct State {
    customer_id: Option<String>,
    record: Option<Value>,
    latest_revision: i64,
    needs_reconciliation: bool,
}

fn invalid(e: impl std::fmt::Display) -> Error {
    Error::Invalid(e.to_string())
}
fn consent_purposes() -> impl Iterator<Item = &'static str> {
    TAXONOMY
        .iter()
        .filter(|(_, basis)| *basis == "consent")
        .map(|(p, _)| *p)
}

/// Applies a change in revision order, exactly as PyConsent's `ConsentLedger`
/// does; tests/integration/test_privacy.py compares the two.
pub async fn apply(pool: &PgPool, tenant: Uuid, raw: &Value, now: DateTime<Utc>) -> Result<Outcomes> {
    let e: ConsentEvent = serde_json::from_value(raw.clone()).map_err(invalid)?;
    if e.schema != "consent-event.v1" {
        return Err(invalid("unsupported schema, expected consent-event.v1"));
    }
    if e.consent_revision < 1 {
        return Err(invalid("consent_revision must be at least 1"));
    }
    check_id("event_id", &e.event_id)?;
    check_id("subject_id", &e.subject_id)?;
    let known = |p: &String| canonical::legal_basis(p).is_some();
    match e.event_type.as_str() {
        "consent.created" | "consent.reconciled" => {
            let r = parse_record(e.record.as_ref().unwrap_or(&Value::Null)).map_err(invalid)?;
            if (r.subject_id.as_str(), r.consent_revision) != (e.subject_id.as_str(), e.consent_revision) {
                return Err(invalid(
                    "the record's subject_id and consent_revision must match the event",
                ));
            }
        }
        "consent.updated" => {
            let c = e
                .changes
                .as_ref()
                .ok_or_else(|| invalid("consent.updated needs changes"))?;
            if c.purposes.is_empty() && c.vendors.is_empty() {
                return Err(invalid("consent.updated needs changes"));
            }
            if let Some(p) = c.purposes.keys().find(|p| !known(p)) {
                return Err(invalid(format!("unknown purpose '{p}'")));
            }
        }
        "consent.withdrawn" => {
            if let Some(p) = e.purposes.iter().flatten().find(|p| !known(p)) {
                return Err(invalid(format!("unknown purpose '{p}'")));
            }
        }
        "consent.expired" => {}
        other => return Err(invalid(format!("unknown event type '{other}'"))),
    }
    let event_id = e.event_id.clone();
    let subject = e.subject_id.clone();
    store(pool, tenant, &subject, Some(&event_id), None, now, |s| step(s, &e)).await
}

type Next = (Applied, Option<(Option<Value>, i64, bool)>);

fn step(s: &State, e: &ConsentEvent) -> Result<Next> {
    let revision = e.consent_revision;
    if let Some(record) = &e.record {
        if e.event_type == "consent.created" || e.event_type == "consent.reconciled" {
            return Ok(full_record(s, record, revision));
        }
    }
    if revision <= s.latest_revision {
        return Ok((Applied::Stale, None));
    }
    let Some(held) = &s.record else {
        return Ok((Applied::NoBase, Some((None, revision, true))));
    };
    let gap = held["consent_revision"].as_i64() != Some(revision - 1);
    let mut r = held.clone();
    let set = |r: &mut Value, field: &str, values: &Map<String, Value>| {
        if !r[field].is_object() {
            r[field] = json!({});
        }
        values.iter().for_each(|(k, v)| r[field][k] = v.clone());
    };
    r["consent_revision"] = json!(revision);
    if let Some(p) = &e.proof_reference {
        r["proof_reference"] = json!(p);
    }
    let drop_withdrawn = |r: &mut Value| r.as_object_mut().and_then(|o| o.remove("withdrawn_at"));
    match (e.event_type.as_str(), &e.changes) {
        // A withdrawal takes effect at once, even across a gap.
        ("consent.withdrawn", _) => {
            let named = e.purposes.clone().unwrap_or_default();
            let all = || consent_purposes().map(String::from);
            let targets: Vec<String> = if named.is_empty() { all().collect() } else { named };
            set(
                &mut r,
                "purposes",
                &targets.iter().map(|p| (p.clone(), json!("denied"))).collect(),
            );
            if all().all(|p| targets.contains(&p)) {
                r["status"] = json!("withdrawn");
                r["withdrawn_at"] = json!(e.effective_at);
            }
            let before = parse_record(held).map_err(invalid)?.effective_at;
            r["effective_at"] = json!(e.effective_at.max(before));
            return Ok((Applied::Applied, Some((Some(r), revision, gap))));
        }
        _ if gap => return Ok((Applied::Gap, Some((Some(held.clone()), revision, true)))),
        ("consent.updated", Some(c)) => {
            set(&mut r, "purposes", &c.purposes);
            set(&mut r, "vendors", &c.vendors);
            r["status"] = json!("active");
            drop_withdrawn(&mut r);
            r["policy_version"] = json!(e.policy_version);
        }
        _ => r["status"] = json!("expired"),
    }
    r["effective_at"] = json!(e.effective_at);
    // Never store what could not be read back: the gate would then hold
    // every message without saying why.
    parse_record(&r).map_err(invalid)?;
    Ok((Applied::Applied, Some((Some(r), revision, false))))
}

fn full_record(s: &State, record: &Value, revision: i64) -> Next {
    let held = s.record.as_ref().and_then(|r| r["consent_revision"].as_i64());
    if revision < s.latest_revision || held.is_some_and(|h| revision <= h) {
        return (Applied::Stale, None);
    }
    (Applied::Applied, Some((Some(record.clone()), revision, false)))
}

/// Stores a full record for a customer and links its subject to them.
pub async fn put_record(
    pool: &PgPool,
    tenant: Uuid,
    customer: &str,
    record: &Value,
    now: DateTime<Utc>,
) -> Result<Outcomes> {
    check_id("customer_id", customer)?;
    let r = parse_record(record).map_err(invalid)?;
    store(pool, tenant, &r.subject_id, None, Some(customer), now, |s| {
        let same = s
            .record
            .as_ref()
            .is_some_and(|h| parse_record(h).ok().as_ref() == Some(&r));
        Ok(if same {
            (Applied::Duplicate, None)
        } else {
            full_record(s, record, r.consent_revision)
        })
    })
    .await
}

/// Says which customer a consent platform's subject is.
pub async fn link(pool: &PgPool, tenant: Uuid, subject: &str, customer: &str, now: DateTime<Utc>) -> Result<Outcomes> {
    check_id("customer_id", customer)?;
    check_id("subject_id", subject)?;
    store(pool, tenant, subject, None, Some(customer), now, |_| {
        Ok((Applied::Applied, None))
    })
    .await
}

async fn store(
    pool: &PgPool,
    tenant: Uuid,
    subject: &str,
    event_id: Option<&str>,
    customer: Option<&str>,
    now: DateTime<Utc>,
    decide: impl FnOnce(&State) -> Result<Next>,
) -> Result<Outcomes> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 4))")
        .bind(format!("{tenant}:{subject}"))
        .execute(&mut *tx)
        .await?;
    let erased = privacy::is_erased(&mut tx, tenant, subject).await?
        || match customer {
            Some(c) => privacy::is_erased(&mut tx, tenant, c).await?,
            None => false,
        };
    if erased {
        return Ok(Outcomes {
            status: Applied::Erased,
            revision: 0,
            needs_reconciliation: false,
            customer_id: None,
        });
    }
    let mut s: State = sqlx::query_as(
        "SELECT customer_id, record, latest_revision, needs_reconciliation FROM consent_state
         WHERE tenant_id=$1 AND subject_id=$2",
    )
    .bind(tenant)
    .bind(subject)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or_default();
    if let Some(c) = customer {
        // Follow a merge, so the link is to the profile that still exists.
        let c: String = sqlx::query_scalar(
            "SELECT COALESCE((SELECT customer_id FROM customer_aliases WHERE tenant_id=$1 AND alias_id=$2), $2)",
        )
        .bind(tenant)
        .bind(c)
        .fetch_one(&mut *tx)
        .await?;
        if s.customer_id.as_ref().is_some_and(|linked| *linked != c) {
            return Err(Error::Conflict(
                "this consent subject is linked to another customer".into(),
            ));
        }
        s.customer_id = Some(c);
    }
    let first_time = match event_id {
        None => true,
        Some(id) => {
            sqlx::query("INSERT INTO consent_events_seen VALUES ($1,$2,$3) ON CONFLICT DO NOTHING")
                .bind(tenant)
                .bind(id)
                .bind(now)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                == 1
        }
    };
    let (status, next) = if first_time {
        decide(&s)?
    } else {
        (Applied::Duplicate, None)
    };
    if let Some((record, revision, needs)) = next {
        (s.record, s.latest_revision, s.needs_reconciliation) = (record, revision, needs);
    }
    sqlx::query(
        "INSERT INTO consent_state VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT (tenant_id, subject_id)
         DO UPDATE SET customer_id=$3, record=$4, latest_revision=$5, needs_reconciliation=$6, updated_at=$7",
    )
    .bind(tenant)
    .bind(subject)
    .bind(&s.customer_id)
    .bind(&s.record)
    .bind(s.latest_revision)
    .bind(s.needs_reconciliation)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Outcomes {
        status,
        revision: s.latest_revision,
        needs_reconciliation: s.needs_reconciliation,
        customer_id: s.customer_id,
    })
}

/// What PyOutreach's own records say about one message.
#[derive(Debug, PartialEq)]
pub enum Local {
    Allowed,
    /// No record decides this. Only PyCustomerHub can still allow it.
    NoOpinion,
    Blocked(Value),
    /// The record may be out of date. Wait for the current one.
    Hold(Value),
}

/// PyCustomerHub's action names, which restriction scopes may also use.
pub fn action(channel: &str, purpose: &str) -> String {
    match purpose {
        "transactional" => "TRANSACTIONAL".into(),
        _ => format!("{}_MARKETING", channel.to_uppercase()),
    }
}

pub async fn check(
    db: &mut PgConnection,
    tenant: Uuid,
    customer: &str,
    channel: &str,
    purpose: &str,
    topic: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Local> {
    let marketing = purpose != "transactional";
    let action = action(channel, purpose);
    let blocking = privacy::restrictions(db, tenant, customer)
        .await?
        .into_iter()
        .find(|scope| {
            privacy::stops_everything(scope) || (marketing && scope == "direct_marketing") || *scope == action
        });
    if let Some(scope) = blocking {
        return Ok(Local::Blocked(
            json!([{"kind": "processing_restricted", "scope": scope}]),
        ));
    }
    if !marketing {
        return Ok(Local::Allowed);
    }
    if let Some(topic) = topic {
        if let Some(why) = crate::preferences::declined(&mut *db, tenant, customer, topic).await? {
            return Ok(Local::Blocked(
                json!([{"kind": "topic", "topic": topic, "reason": why}]),
            ));
        }
    }
    // Without a link, the subject may simply be named like the customer.
    let states: Vec<(Option<Value>, i64, bool)> = sqlx::query_as(
        "SELECT record, latest_revision, needs_reconciliation FROM consent_state
         WHERE tenant_id=$1 AND (customer_id=$2 OR (customer_id IS NULL AND subject_id=$2))",
    )
    .bind(tenant)
    .bind(customer)
    .fetch_all(&mut *db)
    .await?;
    let mut verdict = Local::NoOpinion;
    for (raw, latest, incomplete) in states {
        let reason = |d: &Decision| json!([{"kind": "pyconsent", "outcome": d.outcome, "reason": d.reason}]);
        let Some(raw) = raw.filter(|r| !r.is_null()) else {
            verdict = Local::Hold(json!([{"kind": "pyconsent", "reason": "waiting_for_full_record"}]));
            continue;
        };
        let record = parse_record(&raw).map_err(invalid)?;
        let ctx = Context {
            now,
            fetched_at: None,
            latest_known_revision: incomplete.then_some(latest),
        };
        // PyConsent names one purpose for messages. For the other channels a
        // record can only forbid; permission comes from PyCustomerHub or `customers`.
        let named = channel == "email";
        let d = evaluate(Some(&record), "marketing_email", None, &Policy::default(), ctx);
        match d.outcome {
            Outcome::Deny if named || d.reason == "withdrawn" => return Ok(Local::Blocked(reason(&d))),
            Outcome::RequireRevalidation => verdict = Local::Hold(reason(&d)),
            Outcome::Unknown if named => return Ok(Local::Blocked(reason(&d))),
            Outcome::Allow | Outcome::Restrict if named && verdict == Local::NoOpinion => verdict = Local::Allowed,
            _ => {}
        }
    }
    // A refusal stands whatever the records say; a permission only fills in
    // where they say nothing.
    match customers::permission(db, tenant, customer, channel).await? {
        Some((false, source)) => return Ok(Local::Blocked(json!([{"kind": "channel_refused", "source": source}]))),
        Some((true, _)) if verdict == Local::NoOpinion => verdict = Local::Allowed,
        _ => {}
    }
    Ok(verdict)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_match_pydsr_and_pyconsent() {
        // From pydsr.sign(b"shared-secret", b'{"a":1}', timestamp=1000).
        let h = "t=1000,v1=3e5d5dac3cdd1fe2aa15cde4037099d2f050940a00bc8441faff6a4c578ff645";
        let ok = |secret, header, body: &[u8], now| verify_signature(secret, header, body, now);
        assert!(ok("shared-secret", h, br#"{"a":1}"#, 1300));
        assert!(!ok("shared-secret", h, br#"{"a":1}"#, 1301));
        assert!(!ok("shared-secret", h, br#"{"a":2}"#, 1000));
        assert!(!ok("other", h, br#"{"a":1}"#, 1000));
        assert!(!ok("", h, br#"{"a":1}"#, 1000));
        assert!(!ok("shared-secret", "garbage", b"", 1000));
    }
}
