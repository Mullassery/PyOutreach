//! Employees, and who each one is on Slack or Teams. PyOutreach keeps no staff
//! directory: this is only what is needed to know who asks.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::channels::Account;
use crate::intake::check_id;
use crate::{audit, Error, Result};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Employee {
    pub employee_id: String,
    pub name: String,
    pub email: Option<String>,
    pub active: bool,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}
const COLS: &str = "employee_id, name, email, active, updated_by, updated_at";

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Save {
    pub name: String,
    /// Their work address. Slack's profile with the same one is them.
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default = "yes")]
    pub active: bool,
}

pub async fn list(pool: &PgPool, tenant: Uuid) -> Result<Vec<Employee>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM employees WHERE tenant_id=$1 ORDER BY name, employee_id"
    ))
    .bind(tenant)
    .fetch_all(pool)
    .await?)
}

pub async fn save(
    pool: &PgPool,
    tenant: Uuid,
    id: &str,
    s: &Save,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Employee> {
    check_id("employee_id", id)?;
    let email = s.email.as_deref().map(str::trim).filter(|e| !e.is_empty());
    if s.name.trim().is_empty() || s.name.len() > 200 {
        return Err(Error::Invalid("name has 1 to 200 characters".into()));
    }
    if email.is_some_and(|e| e.len() > 254 || !e.contains('@')) {
        return Err(Error::Invalid("that is no email address".into()));
    }
    let mut tx = pool.begin().await?;
    let saved = sqlx::query_as(&format!(
        "INSERT INTO employees (tenant_id, employee_id, name, email, active, updated_by, updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7)
         ON CONFLICT (tenant_id, employee_id) DO UPDATE SET name=$3, email=$4, active=$5, updated_by=$6, updated_at=$7 RETURNING {COLS}"
    ))
    .bind(tenant)
    .bind(id)
    .bind(s.name.trim())
    .bind(email)
    .bind(s.active)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match e.as_database_error().is_some_and(|d| d.is_unique_violation()) {
        true => Error::Conflict("another employee has this address".into()),
        false => e.into(),
    })?;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "employee.save",
        id,
        json!({"active": s.active}),
    )
    .await?;
    tx.commit().await?;
    Ok(saved)
}

/// With what they wrote. Their customers' side, if they have one, stays: it
/// is somebody else's to erase.
pub async fn erase(pool: &PgPool, tenant: Uuid, id: &str, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    let found = sqlx::query("DELETE FROM employees WHERE tenant_id=$1 AND employee_id=$2")
        .bind(tenant)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if found.rows_affected() == 0 {
        return Err(Error::NotFound("employee"));
    }
    sqlx::query("DELETE FROM conversations WHERE tenant_id=$1 AND employee_id=$2")
        .bind(tenant)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, now, tenant, actor, "employee.erase", id, json!({})).await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Linked {
    pub account_id: Uuid,
    pub channel: String,
    pub person: String,
    pub employee_id: String,
    pub linked_by: String,
    pub linked_at: DateTime<Utc>,
}

pub async fn links(pool: &PgPool, tenant: Uuid) -> Result<Vec<Linked>> {
    Ok(sqlx::query_as(
        "SELECT l.account_id, a.channel, l.person, l.employee_id, l.linked_by, l.linked_at FROM employee_links l
         JOIN channel_accounts a ON a.id=l.account_id WHERE l.tenant_id=$1 ORDER BY l.employee_id, a.channel, l.person",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?)
}

/// `None` takes the link away. Earlier conversations follow it.
pub async fn link(
    pool: &PgPool,
    account: &Account,
    person: &str,
    employee: Option<&str>,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    if !account.for_employees() {
        return Err(Error::Invalid(format!(
            "{} is for customers: link the conversation to a customer instead",
            account.channel
        )));
    }
    let tenant = account.tenant_id;
    let mut tx = pool.begin().await?;
    match employee {
        Some(e) => {
            let known: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM employees WHERE tenant_id=$1 AND employee_id=$2)")
                    .bind(tenant)
                    .bind(e)
                    .fetch_one(&mut *tx)
                    .await?;
            if !known {
                return Err(Error::NotFound("employee"));
            }
            sqlx::query(
                "INSERT INTO employee_links VALUES ($1,$2,$3,$4,$5,$6)
                 ON CONFLICT (account_id, person) DO UPDATE SET employee_id=$4, linked_by=$5, linked_at=$6",
            )
            .bind(account.id)
            .bind(person)
            .bind(tenant)
            .bind(e)
            .bind(actor)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        None => {
            sqlx::query("DELETE FROM employee_links WHERE account_id=$1 AND person=$2")
                .bind(account.id)
                .bind(person)
                .execute(&mut *tx)
                .await?;
        }
    }
    sqlx::query("UPDATE conversations SET employee_id=$4 WHERE tenant_id=$1 AND phone_number_id=$2 AND thread->>'person'=$3 AND party='employee'")
        .bind(tenant)
        .bind(account.id.to_string())
        .bind(person)
        .bind(employee)
        .execute(&mut *tx)
        .await?;
    let detail = json!({"channel": account.channel, "employee_id": employee});
    audit(&mut tx, now, tenant, actor, "employee.link", person, detail).await?;
    tx.commit().await?;
    Ok(())
}

/// Who this is, if they are linked and still work here.
pub async fn who(pool: &PgPool, account: Uuid, person: &str) -> Result<Option<Employee>> {
    Ok(sqlx::query_as(
        "SELECT e.employee_id, e.name, e.email, e.active, e.updated_by, e.updated_at FROM employee_links l
         JOIN employees e USING (tenant_id, employee_id) WHERE l.account_id=$1 AND l.person=$2 AND e.active",
    )
    .bind(account)
    .bind(person)
    .fetch_optional(pool)
    .await?)
}

pub async fn with_email(pool: &PgPool, tenant: Uuid, email: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar(
            "SELECT employee_id FROM employees WHERE tenant_id=$1 AND lower(email)=lower($2) AND active",
        )
        .bind(tenant)
        .bind(email.trim())
        .fetch_optional(pool)
        .await?,
    )
}
