//! How much each tenant used, by month, and what the operator allows. Numbers
//! for an invoice; there are no payments here.
//!
//! `messages` counts what was sent on every channel, `assistant` the looks
//! Claude took, `agent_tasks` the questions other agents answered.

use std::collections::HashMap;

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{Error, Result};

/// `{"<tenant id>" or "*": {"messages": 10000, "assistant": 500, "agent_tasks": 1000}}`
pub const LIMITS: &str = "PYOUTREACH_MONTHLY_LIMITS";
const KINDS: [&str; 3] = ["messages", "assistant", "agent_tasks"];

type Limits = HashMap<String, HashMap<String, i64>>;

fn parse(raw: Option<String>) -> Result<Limits, String> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(Limits::new());
    };
    let bad = || format!(r#"{LIMITS} is not valid: it must be like {{"*": {{"messages": 10000}}}}"#);
    let all: Limits = serde_json::from_str(&raw).map_err(|_| bad())?;
    let fine = |(who, l): (&String, &HashMap<String, i64>)| {
        (who == "*" || Uuid::parse_str(who).is_ok()) && l.iter().all(|(k, n)| KINDS.contains(&k.as_str()) && *n >= 0)
    };
    if all.iter().all(fine) {
        Ok(all)
    } else {
        Err(bad())
    }
}

/// Read at startup too, so a typing mistake does not lift a limit unnoticed.
pub fn check() -> Result<(), String> {
    parse(std::env::var(LIMITS).ok()).map(|_| ())
}

fn limit(tenant: Uuid, kind: &str) -> Result<Option<i64>, String> {
    let all = parse(std::env::var(LIMITS).ok())?;
    let of = |who: &str| all.get(who).and_then(|l| l.get(kind)).copied();
    Ok(of(&tenant.to_string()).or_else(|| of("*")))
}

fn month(now: DateTime<Utc>) -> NaiveDate {
    now.date_naive().with_day(1).expect("every month has a first day")
}

/// `Some` says why there is no room for one more. Several at once can go a
/// little over: it is no fence, it keeps a bill from running away.
pub async fn full(pool: &PgPool, tenant: Uuid, kind: &str, now: DateTime<Utc>) -> Result<Option<String>> {
    let Some(limit) = limit(tenant, kind).map_err(Error::Conflict)? else {
        return Ok(None);
    };
    let used: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(n), 0)::bigint FROM usage_counts WHERE tenant_id=$1 AND month=$2 AND kind=$3",
    )
    .bind(tenant)
    .bind(month(now))
    .bind(kind)
    .fetch_one(pool)
    .await?;
    let what = kind.replace('_', " ");
    Ok((used >= limit).then(|| format!("this month's limit of {limit} {what} is used up")))
}

pub async fn count(pool: &PgPool, tenant: Uuid, kind: &str, what: &str, now: DateTime<Utc>) -> Result<()> {
    sqlx::query("SELECT count_usage($1,$2,$3,$4)")
        .bind(tenant)
        .bind(now)
        .bind(kind)
        .bind(what)
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(Serialize, sqlx::FromRow)]
struct Row {
    month: NaiveDate,
    kind: String,
    what: String,
    n: i64,
}

/// The last twelve months, and this month's limits.
pub async fn report(pool: &PgPool, tenant: Uuid, now: DateTime<Utc>) -> Result<Value> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT month, kind, what, n FROM usage_counts WHERE tenant_id=$1 AND month > $2::date - interval '12 months' ORDER BY month DESC, kind, what",
    )
    .bind(tenant)
    .bind(month(now))
    .fetch_all(pool)
    .await?;
    let mut limits = json!({});
    for k in KINDS {
        limits[k] = json!(limit(tenant, k).map_err(Error::Conflict)?);
    }
    Ok(json!({"usage": rows, "monthly_limits": limits}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mistake_in_the_limits_is_noticed() {
        let p = |s: &str| parse(Some(s.into()));
        assert!(p("").unwrap().is_empty() && parse(None).unwrap().is_empty());
        assert_eq!(p(r#"{"*": {"messages": 5}}"#).unwrap()["*"]["messages"], 5);
        for bad in [
            r#"{"*": {"mesages": 5}}"#,
            r#"{"shop": {"messages": 5}}"#,
            r#"{"*": {"messages": -1}}"#,
            "5",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }
}
