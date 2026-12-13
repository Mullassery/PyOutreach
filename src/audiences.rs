//! Audiences as journeys see them. PyCustomerHub defines and evaluates
//! audiences; PyOutreach keeps their last known membership, plus lists that
//! were uploaded here. Any number of journeys can start from, or test for,
//! the same audience.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, Utc};
use futures::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::intake::{stored_graph, AudienceChange, AudienceOutcome, Intake};
use crate::quality::check_customer_id;
use crate::runner::unsubscribe;
use crate::{audit, Error, Result, Tx};

pub const MAX_IMPORT_ROWS: usize = 50_000;
/// A replacement list that removes more than this share needs confirming.
const MAX_UNCONFIRMED_REMOVAL: f64 = 0.5;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Audience {
    pub audience_id: String,
    pub name: String,
    pub origin: String,
    pub retired_at: Option<DateTime<Utc>>,
    /// Its members are set aside until it is restored. See `archive`.
    pub archived_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub members: i64,
    /// Published journeys that start from it or test for it.
    #[sqlx(skip)]
    pub used_by: Vec<JourneyRef>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct JourneyRef {
    pub id: Uuid,
    pub name: String,
}

pub async fn list(pool: &PgPool, tenant: Uuid) -> Result<Vec<Audience>> {
    let mut audiences: Vec<Audience> = sqlx::query_as(
        "SELECT a.audience_id, a.name, a.origin, a.retired_at, a.archived_at, a.created_at,
            (SELECT count(*) FROM audience_members m WHERE m.tenant_id=a.tenant_id AND m.audience_id=a.audience_id AND m.is_member)
            + (SELECT count(*) FROM archived_audience_members m WHERE m.tenant_id=a.tenant_id AND m.audience_id=a.audience_id
                AND m.is_member) AS members
         FROM audiences a WHERE a.tenant_id=$1 ORDER BY a.name, a.audience_id",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    let mut usage = usage(pool, tenant).await?;
    for a in &mut audiences {
        a.used_by = usage.remove(&a.audience_id).unwrap_or_default();
    }
    Ok(audiences)
}

pub async fn get(pool: &PgPool, tenant: Uuid, id: &str) -> Result<Audience> {
    list(pool, tenant)
        .await?
        .into_iter()
        .find(|a| a.audience_id == id)
        .ok_or(Error::NotFound("audience"))
}

async fn usage(pool: &PgPool, tenant: Uuid) -> Result<BTreeMap<String, Vec<JourneyRef>>> {
    let rows: Vec<(Uuid, String, Value)> = sqlx::query_as(
        "SELECT j.id, j.name, v.graph FROM journeys j JOIN journey_versions v ON v.journey_id=j.id AND v.version=j.published_version
         WHERE j.tenant_id=$1 ORDER BY j.name",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    let mut out = BTreeMap::<String, Vec<JourneyRef>>::new();
    for (id, name, graph) in rows {
        for a in stored_graph(graph)?.audiences() {
            out.entry(a).or_default().push(JourneyRef { id, name: name.clone() });
        }
    }
    Ok(out)
}

/// Which of these audiences the customer is in now. Retired ones never count.
pub(crate) async fn memberships(
    tx: &mut Tx<'_>,
    tenant: Uuid,
    customer: &str,
    of: &BTreeSet<String>,
) -> Result<HashSet<String>> {
    if of.is_empty() {
        return Ok(HashSet::new());
    }
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT m.audience_id FROM audience_members m JOIN audiences a USING (tenant_id, audience_id)
         WHERE m.tenant_id=$1 AND m.customer_id=$2 AND m.audience_id=ANY($3) AND m.is_member AND a.retired_at IS NULL",
    )
    .bind(tenant)
    .bind(customer)
    .bind(of.iter().cloned().collect::<Vec<_>>())
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .collect())
}

/// Adds the audience if it is new. Returns false when it is retired.
pub(crate) async fn register(
    tx: &mut Tx<'_>,
    tenant: Uuid,
    id: &str,
    name: &str,
    origin: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    sqlx::query("INSERT INTO audiences (tenant_id, audience_id, name, origin, created_at) VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING")
        .bind(tenant)
        .bind(id)
        .bind(name)
        .bind(origin)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    // FOR SHARE: retiring waits for changes in flight, and they for it.
    Ok(
        sqlx::query_scalar("SELECT retired_at IS NULL FROM audiences WHERE tenant_id=$1 AND audience_id=$2 FOR SHARE")
            .bind(tenant)
            .bind(id)
            .fetch_one(&mut **tx)
            .await?,
    )
}

pub async fn rename(pool: &PgPool, tenant: Uuid, id: &str, name: &str) -> Result<Audience> {
    if name.trim().is_empty() {
        return Err(Error::Invalid("an audience needs a name".into()));
    }
    sqlx::query("UPDATE audiences SET name=$3 WHERE tenant_id=$1 AND audience_id=$2")
        .bind(tenant)
        .bind(id)
        .bind(name.trim())
        .execute(pool)
        .await?;
    get(pool, tenant, id).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Retire {
    /// Retire it even though published journeys use it.
    pub force: bool,
    /// Also stop customers who are in a journey because of this audience.
    pub cancel_executions: bool,
}

/// After this nothing enters through the audience, changes to it are ignored,
/// and conditions treat it as empty. Membership is kept, so reactivating does
/// not look like everyone joining again.
pub async fn retire(
    pool: &PgPool,
    tenant: Uuid,
    id: &str,
    how: &Retire,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Value> {
    let audience = get(pool, tenant, id).await?;
    if !audience.used_by.is_empty() && !how.force {
        let names: Vec<_> = audience.used_by.iter().map(|j| j.name.as_str()).collect();
        return Err(Error::Conflict(format!(
            "published journeys still use this audience: {}. Unpublish them, or retire with force",
            names.join(", ")
        )));
    }
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE audiences SET retired_at=COALESCE(retired_at,$3) WHERE tenant_id=$1 AND audience_id=$2")
        .bind(tenant)
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let mut cancelled = 0;
    if how.cancel_executions {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE executions e SET status='cancelled', exit_reason='audience_retired', finished_at=$3, updated_at=$3,
                wake_at=NULL, paused_from=NULL, lease_token=NULL, lease_until=NULL
             FROM journey_versions v WHERE v.journey_id=e.journey_id AND v.version=e.version AND v.trigger_kind='audience_entered'
               AND v.trigger_key=$2 AND e.tenant_id=$1 AND e.finished_at IS NULL RETURNING e.id",
        )
        .bind(tenant)
        .bind(id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        for id in &ids {
            unsubscribe(&mut tx, *id).await?;
        }
        sqlx::query(
            "UPDATE outbox_messages SET status='cancelled', finished_at=$2, lease_token=NULL, lease_until=NULL,
             detail='{\"reason\":\"audience_retired\"}' WHERE execution_id=ANY($1) AND status='queued'",
        )
        .bind(&ids)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        cancelled = ids.len();
    }
    let result = json!({"audience_id": id, "retired": true, "executions_cancelled": cancelled, "journeys_affected": audience.used_by});
    audit(&mut tx, now, tenant, actor, "audience.retire", id, result.clone()).await?;
    tx.commit().await?;
    Ok(result)
}

/// An archived audience gets its members back first.
pub async fn reactivate(pool: &PgPool, tenant: Uuid, id: &str, actor: &str, now: DateTime<Utc>) -> Result<Audience> {
    let mut tx = pool.begin().await?;
    crate::archive::restore_members(&mut tx, tenant, id).await?;
    sqlx::query("UPDATE audiences SET retired_at=NULL WHERE tenant_id=$1 AND audience_id=$2")
        .bind(tenant)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, now, tenant, actor, "audience.reactivate", id, json!({})).await?;
    tx.commit().await?;
    get(pool, tenant, id).await
}

// ---- Import ----

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Add these customers; nobody is removed.
    #[default]
    Add,
    /// The list is the whole audience; anyone missing leaves it.
    Replace,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    pub audience_id: String,
    pub name: Option<String>,
    #[serde(default)]
    pub mode: Mode,
    /// Report what would happen and change nothing.
    #[serde(default)]
    pub dry_run: bool,
    /// Off by default, so uploading a list never messages anyone by surprise.
    #[serde(default)]
    pub start_journeys: bool,
    /// Import the good rows even though others are unusable.
    #[serde(default)]
    pub skip_invalid: bool,
    /// Accept a replacement that removes more than half of the audience.
    #[serde(default)]
    pub confirm_removals: bool,
    #[serde(default)]
    pub customer_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ImportReport {
    pub audience_id: String,
    pub dry_run: bool,
    pub rows: usize,
    pub duplicates: usize,
    pub invalid: usize,
    /// The first 100 unusable rows. Rows count from 1.
    pub invalid_rows: Vec<Value>,
    pub to_add: usize,
    pub to_remove: usize,
    pub already_members: usize,
    pub journeys_started: usize,
    /// Pass to `POST /v1/batches/:id/cancel` to undo what this started.
    pub batch_id: Option<String>,
}

/// Reads the customer column of a CSV: `customer_id` or `profile_id`.
pub fn read_csv(raw: &[u8]) -> Result<Vec<String>> {
    let bad = |e: csv::Error| Error::Invalid(format!("the CSV is not readable: {e}"));
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(raw);
    let headers = reader.headers().map_err(bad)?.clone();
    let column = headers
        .iter()
        .position(|h| ["customer_id", "profile_id"].contains(&h.trim().to_lowercase().as_str()))
        .ok_or_else(|| Error::Invalid("the CSV needs a 'customer_id' or 'profile_id' column".into()))?;
    reader
        .records()
        .map(|r| Ok(r.map_err(bad)?.get(column).unwrap_or_default().trim().to_string()))
        .collect()
}

impl Intake {
    pub async fn import_audience(&self, tenant: Uuid, import: Import, actor: &str) -> Result<ImportReport> {
        let id = import.audience_id.as_str();
        if id.trim() != id || id.is_empty() || id.len() > 256 {
            return Err(Error::Invalid(
                "audience_id must be 1 to 256 characters without spaces around it".into(),
            ));
        }
        let rows = import.customer_ids.len();
        if rows == 0 || rows > MAX_IMPORT_ROWS {
            return Err(Error::Invalid(format!(
                "send 1 to {MAX_IMPORT_ROWS} customers per import, not {rows}"
            )));
        }
        let existing: Option<(String, bool)> = sqlx::query_as(
            "SELECT origin, retired_at IS NOT NULL FROM audiences WHERE tenant_id=$1 AND audience_id=$2",
        )
        .bind(tenant)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        match existing {
            Some((origin, _)) if origin == "sync" => {
                return Err(Error::Conflict(
                    "this audience is synced from PyCustomerHub, so the next sync would undo an import; use another audience_id".into(),
                ))
            }
            Some((_, true)) => return Err(Error::Conflict("this audience is retired; reactivate it first".into())),
            _ => {}
        }

        let mut invalid = vec![];
        let mut wanted = BTreeSet::new();
        for (i, c) in import.customer_ids.iter().enumerate() {
            let mut p = vec![];
            check_customer_id(c, &mut p);
            match p.pop() {
                Some(p) => invalid.push(json!({"row": i + 1, "problem": p.message})),
                None => {
                    wanted.insert(c.clone());
                }
            }
        }
        let duplicates = rows - invalid.len() - wanted.len();
        // Imported ids may belong to profiles that were merged since.
        let aliases: Vec<(String, String)> = sqlx::query_as(
            "SELECT alias_id, customer_id FROM customer_aliases WHERE tenant_id=$1 AND alias_id=ANY($2)",
        )
        .bind(tenant)
        .bind(wanted.iter().cloned().collect::<Vec<_>>())
        .fetch_all(&self.pool)
        .await?;
        for (alias, survivor) in aliases {
            wanted.remove(&alias);
            wanted.insert(survivor);
        }
        let current: BTreeSet<String> = sqlx::query_scalar::<_, String>(
            "SELECT customer_id FROM audience_members WHERE tenant_id=$1 AND audience_id=$2 AND is_member",
        )
        .bind(tenant)
        .bind(id)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .collect();
        let add: Vec<String> = wanted.difference(&current).cloned().collect();
        let remove: Vec<String> = match import.mode {
            Mode::Add => vec![],
            Mode::Replace => current.difference(&wanted).cloned().collect(),
        };
        let mut report = ImportReport {
            audience_id: id.into(),
            dry_run: import.dry_run,
            rows,
            duplicates,
            invalid: invalid.len(),
            to_add: add.len(),
            to_remove: remove.len(),
            already_members: wanted.len() - add.len(),
            journeys_started: 0,
            batch_id: None,
            invalid_rows: invalid.into_iter().take(100).collect(),
        };
        if import.dry_run {
            return Ok(report);
        }
        if report.invalid > 0 && !import.skip_invalid {
            return Err(Error::Invalid(format!(
                "{} of {rows} rows are unusable, so nothing was imported; the first is row {}: {}. Run with dry_run to list them, or set skip_invalid",
                report.invalid,
                report.invalid_rows[0]["row"],
                report.invalid_rows[0]["problem"].as_str().unwrap_or_default(),
            )));
        }
        if remove.len() as f64 > current.len() as f64 * MAX_UNCONFIRMED_REMOVAL && !import.confirm_removals {
            return Err(Error::Conflict(format!(
                "this would remove {} of {} members, so nothing was imported; set confirm_removals if that is intended",
                remove.len(),
                current.len()
            )));
        }

        let now = self.clock.now();
        let batch = format!("import:{}", Uuid::new_v4());
        let mut tx = self.pool.begin().await?;
        register(&mut tx, tenant, id, import.name.as_deref().unwrap_or(id), "import", now).await?;
        let detail = json!({"audience_id": id, "mode": import.mode, "rows": rows, "add": add.len(), "remove": remove.len(),
            "start_journeys": import.start_journeys});
        audit(&mut tx, now, tenant, actor, "audience.import", &batch, detail).await?;
        tx.commit().await?;
        // One transaction per customer, like any other change. If this is cut
        // short, importing the same list again finishes the job.
        let changes = add
            .into_iter()
            .map(|c| (c, true))
            .chain(remove.into_iter().map(|c| (c, false)));
        report.journeys_started = futures::stream::iter(changes.map(|(customer, entered)| {
            let change = AudienceChange {
                audience_id: id.into(),
                customer_id: customer,
                entered,
                occurred_at: now,
                seed: !import.start_journeys,
                batch_id: Some(batch.clone()),
            };
            self.audience_change(tenant, change)
        }))
        .buffer_unordered(8)
        .try_fold(0, |n, outcome| async move {
            Ok(match outcome {
                AudienceOutcome::Changed(r) => n + r.started(),
                _ => n,
            })
        })
        .await?;
        report.batch_id = Some(batch);
        Ok(report)
    }
}
