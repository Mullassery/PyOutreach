//! Journey definitions. A draft is freely editable; publishing validates it
//! and freezes a copy. Exactly one version accepts new customers, and an
//! execution stays on the version it entered.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::graph::{Graph, Issue};
use crate::{audit, Error, Result, Tx};

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Journey {
    pub id: Uuid,
    pub name: String,
    pub draft: Value,
    pub draft_revision: i32,
    pub published_version: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Being archived: takes nobody new, and is archived once nobody is in it.
    pub archive_requested_at: Option<DateTime<Utc>>,
    /// Hidden from the list and read-only until restored. See `archive`.
    pub archived_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Version {
    pub version: i32,
    pub graph: Value,
    /// Template versions fixed at publishing.
    pub template_versions: Value,
    pub published_by: String,
    pub published_at: DateTime<Utc>,
}

const COLS: &str =
    "id, name, draft, draft_revision, published_version, created_at, updated_at, archive_requested_at, archived_at";

pub struct Journeys<'a> {
    pub pool: &'a PgPool,
    pub tenant: Uuid,
    pub actor: &'a str,
    pub now: DateTime<Utc>,
}

fn name_taken(e: sqlx::Error) -> Error {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            Error::Conflict("a journey with this name already exists".into())
        }
        _ => e.into(),
    }
}

impl Journeys<'_> {
    pub async fn create(&self, name: &str, draft: &Value) -> Result<Journey> {
        let mut tx = self.pool.begin().await?;
        let j = self.create_in(&mut tx, name, draft).await?;
        tx.commit().await?;
        Ok(j)
    }

    pub(crate) async fn create_in(&self, tx: &mut Tx<'_>, name: &str, draft: &Value) -> Result<Journey> {
        if name.trim().is_empty() {
            return Err(Error::Invalid("a journey needs a name".into()));
        }
        sqlx::query_as(&format!(
            "INSERT INTO journeys (id, tenant_id, name, draft, created_at, updated_at)
             VALUES ($1,$2,$3,$4,$5,$5) RETURNING {COLS}"
        ))
        .bind(Uuid::new_v4())
        .bind(self.tenant)
        .bind(name.trim())
        .bind(draft)
        .bind(self.now)
        .fetch_one(&mut **tx)
        .await
        .map_err(name_taken)
    }

    /// Journeys in use, or with `archived` only the archived ones and those
    /// being archived.
    pub async fn list_some(&self, archived: bool) -> Result<Vec<Journey>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {COLS} FROM journeys WHERE tenant_id=$1 AND (archive_requested_at IS NOT NULL) = $2 ORDER BY name"
        ))
        .bind(self.tenant)
        .bind(archived)
        .fetch_all(self.pool)
        .await?)
    }

    pub async fn list(&self) -> Result<Vec<Journey>> {
        self.list_some(false).await
    }

    fn refuse_archived(j: &Journey) -> Result<()> {
        if j.archive_requested_at.is_some() {
            return Err(Error::Conflict("this journey is archived; restore it first".into()));
        }
        Ok(())
    }

    pub async fn get(&self, id: Uuid) -> Result<Journey> {
        sqlx::query_as(&format!("SELECT {COLS} FROM journeys WHERE tenant_id=$1 AND id=$2"))
            .bind(self.tenant)
            .bind(id)
            .fetch_optional(self.pool)
            .await?
            .ok_or(Error::NotFound("journey"))
    }

    /// `expected_revision` stops two editors silently overwriting each other.
    pub async fn save_draft(&self, id: Uuid, draft: &Value, expected_revision: i32) -> Result<Journey> {
        Self::refuse_archived(&self.get(id).await?)?;
        let saved = sqlx::query_as(&format!(
            "UPDATE journeys SET draft=$3, draft_revision=draft_revision+1, updated_at=$5
             WHERE tenant_id=$1 AND id=$2 AND draft_revision=$4 AND archive_requested_at IS NULL RETURNING {COLS}"
        ))
        .bind(self.tenant)
        .bind(id)
        .bind(draft)
        .bind(expected_revision)
        .bind(self.now)
        .fetch_optional(self.pool)
        .await?;
        match saved {
            Some(j) => Ok(j),
            None => {
                let current = self.get(id).await?.draft_revision;
                Err(Error::Conflict(format!(
                    "the draft changed: you edited revision {expected_revision}, the latest is {current}"
                )))
            }
        }
    }

    pub async fn duplicate(&self, id: Uuid, name: &str) -> Result<Journey> {
        let source = self.get(id).await?;
        self.create(name, &source.draft).await
    }

    pub async fn publish(&self, id: Uuid) -> Result<Version> {
        Self::refuse_archived(&self.get(id).await?)?;
        if crate::quality::settings(self.pool, self.tenant).await?.require_sandbox {
            return Err(Error::Conflict(
                "live journeys must be rehearsed here: copy this one to a sandbox and promote it".into(),
            ));
        }
        let mut tx = self.pool.begin().await?;
        let version = self.publish_in(&mut tx, id).await?;
        tx.commit().await?;
        Ok(version)
    }

    /// Problems that depend on what else exists, and the template versions to fix.
    async fn resolve(&self, tx: &mut Tx<'_>, graph: &Graph) -> Result<(Vec<Issue>, Value)> {
        let mut issues = vec![];
        let mut versions = json!({});
        for (topic, nodes) in graph.topics() {
            let live: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM topics WHERE tenant_id=$1 AND key=$2 AND retired_at IS NULL)",
            )
            .bind(self.tenant)
            .bind(topic)
            .fetch_one(&mut **tx)
            .await?;
            if !live {
                for node in nodes {
                    issues.push(Issue {
                        code: "topic",
                        node: Some(node.to_string()),
                        message: format!("there is no topic called '{topic}'"),
                    });
                }
            }
        }
        // An archived email is kept for the record, not for new sends.
        let archived: Vec<String> = sqlx::query_scalar(
            "SELECT key FROM email_designs WHERE tenant_id=$1 AND key = ANY($2) AND archived_at IS NOT NULL",
        )
        .bind(self.tenant)
        .bind(graph.templates().keys().map(|k| k.to_string()).collect::<Vec<_>>())
        .fetch_all(&mut **tx)
        .await?;
        for (key, uses) in graph.templates() {
            if archived.iter().any(|a| a == key) {
                for (node, _) in uses {
                    issues.push(Issue {
                        code: "template",
                        node: Some(node.to_string()),
                        message: format!(
                            "the email '{key}' is archived; restore it in the Email Studio or choose another"
                        ),
                    });
                }
            }
        }
        for (key, uses) in graph.templates() {
            let latest: Option<(i32, String)> = sqlx::query_as(
                "SELECT version, channel FROM templates WHERE tenant_id=$1 AND key=$2 ORDER BY version DESC LIMIT 1",
            )
            .bind(self.tenant)
            .bind(key)
            .fetch_optional(&mut **tx)
            .await?;
            for (node, channel) in uses {
                let message = match &latest {
                    None => format!("there is no template called '{key}'"),
                    Some((_, c)) if c != channel.as_str() => {
                        format!("template '{key}' is for {c}, but this step sends {}", channel.as_str())
                    }
                    Some((version, _)) => {
                        versions[key] = json!(version);
                        continue;
                    }
                };
                issues.push(Issue {
                    code: "template",
                    node: Some(node.into()),
                    message,
                });
            }
        }
        self.resolve_whatsapp(tx, graph, &mut issues).await?;
        let retired: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM audiences WHERE tenant_id=$1 AND audience_id=ANY($2) AND retired_at IS NOT NULL FOR SHARE",
        )
        .bind(self.tenant)
        .bind(graph.audiences().into_iter().collect::<Vec<_>>())
        .fetch_all(&mut **tx)
        .await?;
        for name in retired {
            let message = format!("the audience '{name}' is retired");
            issues.push(Issue {
                code: "audience",
                node: None,
                message,
            });
        }
        Ok((issues, versions))
    }

    /// Templates tied to Meta's must be approved there and fit the purpose.
    async fn resolve_whatsapp(&self, tx: &mut Tx<'_>, graph: &Graph, issues: &mut Vec<Issue>) -> Result<()> {
        for n in &graph.nodes {
            let crate::graph::NodeKind::Message { template, purpose, .. } = &n.kind else {
                continue;
            };
            // Sandboxes have no number, so there is nothing to compare with.
            let at_meta: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT t.whatsapp->>'name', m.status, m.category FROM (SELECT whatsapp FROM templates WHERE tenant_id=$1 AND key=$2
                    ORDER BY version DESC LIMIT 1) t JOIN whatsapp_accounts a ON a.tenant_id=$1 AND a.main
                 LEFT JOIN whatsapp_templates m ON m.tenant_id=$1 AND m.name=t.whatsapp->>'name' AND m.language=t.whatsapp->>'language'
                 WHERE t.whatsapp IS NOT NULL AND t.whatsapp <> 'null'",
            )
            .bind(self.tenant)
            .bind(template)
            .fetch_optional(&mut **tx)
            .await?;
            let message = match at_meta {
                None => continue,
                Some((name, None, _)) => format!("Meta no longer has the template '{name}'"),
                Some((name, Some(status), _)) if status != "APPROVED" => {
                    format!("the template '{name}' is {} at Meta", status.to_lowercase())
                }
                Some((name, _, Some(category)))
                    if category == "MARKETING" && *purpose == crate::graph::Purpose::Transactional =>
                {
                    format!("Meta counts the template '{name}' as marketing, so this step's purpose must be marketing")
                }
                _ => continue,
            };
            issues.push(Issue {
                code: "template",
                node: Some(n.id.clone()),
                message,
            });
        }
        Ok(())
    }

    /// Everything wrong with a draft, without publishing it.
    pub async fn check(&self, draft: &Value) -> Result<(Vec<Issue>, Vec<String>)> {
        let graph = match Graph::parse_and_validate(draft) {
            Ok(g) => g,
            Err(issues) => return Ok((issues, vec![])),
        };
        let mut tx = self.pool.begin().await?;
        let (issues, _) = self.resolve(&mut tx, &graph).await?;
        tx.rollback().await?;
        Ok((issues, self.warnings(&graph).await?))
    }

    /// Not wrong, but worth a look: things this journey waits for that have
    /// never been seen here, usually a misspelt name or a missing integration.
    pub async fn warnings(&self, graph: &Graph) -> Result<Vec<String>> {
        let unseen_events: Vec<String> = sqlx::query_scalar(
            "SELECT t FROM unnest($2::text[]) t WHERE t NOT LIKE 'audience.%' AND t NOT LIKE 'push.%' AND t NOT LIKE 'whatsapp.%'
               AND NOT EXISTS (SELECT 1 FROM event_contracts c WHERE c.tenant_id=$1 AND c.event_type=t)
               AND NOT EXISTS (SELECT 1 FROM event_inbox e WHERE e.tenant_id=$1 AND e.event_type=t)",
        )
        .bind(self.tenant)
        .bind(graph.event_types().into_iter().collect::<Vec<_>>())
        .fetch_all(self.pool)
        .await?;
        let unseen_audiences: Vec<String> = sqlx::query_scalar(
            "SELECT t FROM unnest($2::text[]) t WHERE NOT EXISTS (SELECT 1 FROM audiences a WHERE a.tenant_id=$1 AND a.audience_id=t)",
        )
        .bind(self.tenant)
        .bind(graph.audiences().into_iter().collect::<Vec<_>>())
        .fetch_all(self.pool)
        .await?;
        let everyone = matches!(
            &graph.trigger,
            crate::graph::Trigger::Schedule { audience_id: None, .. }
        );
        let nobody = everyone
            && !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM customers WHERE tenant_id=$1 AND NOT archived)",
            )
            .bind(self.tenant)
            .fetch_one(self.pool)
            .await?;
        let nobody = nobody.then(|| {
            "no customers are stored here, so a schedule for everyone reaches nobody: with PyCustomerHub, choose an audience"
                .to_string()
        });
        Ok(unseen_events
            .into_iter()
            .map(|t| format!("no '{t}' event has ever arrived and it has no contract"))
            .chain(
                unseen_audiences
                    .into_iter()
                    .map(|t| format!("audience '{t}' has never been synced or imported")),
            )
            .chain(nobody)
            .collect())
    }

    pub(crate) async fn publish_in(&self, tx: &mut Tx<'_>, id: Uuid) -> Result<Version> {
        // Serialises publishes, so version numbers and the live pointer agree.
        let draft: Value = sqlx::query_scalar("SELECT draft FROM journeys WHERE tenant_id=$1 AND id=$2 FOR UPDATE")
            .bind(self.tenant)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Error::NotFound("journey"))?;
        let graph = Graph::parse_and_validate(&draft).map_err(Error::Issues)?;
        let (mut issues, template_versions) = self.resolve(tx, &graph).await?;
        if let crate::graph::Trigger::JourneyFinished { journey_id: after, .. } = &graph.trigger {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM journeys WHERE tenant_id=$1 AND id=$2)")
                    .bind(self.tenant)
                    .bind(after)
                    .fetch_one(&mut **tx)
                    .await?;
            let message = if *after == id {
                Some("a journey cannot start when it finishes itself")
            } else if !exists {
                Some("there is no such journey to follow")
            } else {
                None
            };
            if let Some(m) = message {
                issues.push(Issue {
                    code: "trigger",
                    node: None,
                    message: m.into(),
                });
            }
        }
        if !issues.is_empty() {
            return Err(Error::Issues(issues));
        }
        let (kind, key) = graph.trigger.index();
        let version: Version = sqlx::query_as(
            "INSERT INTO journey_versions (journey_id, version, tenant_id, graph, trigger_kind, trigger_key, published_by, published_at, template_versions)
             VALUES ($1, (SELECT COALESCE(MAX(version),0)+1 FROM journey_versions WHERE journey_id=$1), $2,$3,$4,$5,$6,$7,$8)
             RETURNING version, graph, template_versions, published_by, published_at",
        )
        .bind(id)
        .bind(self.tenant)
        .bind(&draft)
        .bind(kind)
        .bind(key)
        .bind(self.actor)
        .bind(self.now)
        .bind(template_versions)
        .fetch_one(&mut **tx)
        .await?;
        // An archive that started meanwhile wins: nothing goes live.
        let live = sqlx::query(
            "UPDATE journeys SET published_version=$2, updated_at=$3 WHERE id=$1 AND archive_requested_at IS NULL",
        )
        .bind(id)
        .bind(version.version)
        .bind(self.now)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if live == 0 {
            return Err(Error::Conflict("this journey is archived; restore it first".into()));
        }
        crate::schedules::publish(tx, self.tenant, id, version.version, &graph, self.now).await?;
        let detail = json!({"version": version.version});
        audit(
            tx,
            self.now,
            self.tenant,
            self.actor,
            "journey.publish",
            &id.to_string(),
            detail,
        )
        .await?;
        Ok(version)
    }

    /// Stops new entries. Customers already in the journey carry on.
    pub async fn unpublish(&self, id: Uuid) -> Result<Journey> {
        let mut tx = self.pool.begin().await?;
        let j: Journey = sqlx::query_as(&format!(
            "UPDATE journeys SET published_version=NULL, updated_at=$3 WHERE tenant_id=$1 AND id=$2 RETURNING {COLS}"
        ))
        .bind(self.tenant)
        .bind(id)
        .bind(self.now)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound("journey"))?;
        crate::schedules::pause(&mut tx, id, self.now).await?;
        audit(
            &mut tx,
            self.now,
            self.tenant,
            self.actor,
            "journey.unpublish",
            &id.to_string(),
            json!({}),
        )
        .await?;
        tx.commit().await?;
        Ok(j)
    }

    pub async fn versions(&self, id: Uuid) -> Result<Vec<Version>> {
        self.get(id).await?;
        Ok(sqlx::query_as(
            "SELECT version, graph, template_versions, published_by, published_at FROM journey_versions WHERE journey_id=$1 ORDER BY version DESC",
        )
        .bind(id)
        .fetch_all(self.pool)
        .await?)
    }
}
