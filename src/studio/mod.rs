//! Email Studio: brands, reusable components, emails and their life from
//! draft to published version.
//!
//! An email has one working copy, its design. Publishing compiles it and
//! saves a new, immutable version in `templates`. Journeys keep the version
//! they were published with, so editing or publishing an email never
//! changes what a running journey sends.

pub mod check;
pub mod compile;
pub mod design;
pub mod html;
pub mod markup;
pub mod render;
pub mod routes;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use self::check::{Finding, Severity};
use self::compile::{compile, Brand, Compiled, Component, Library, VERSION};
use self::design::{Design, Section};
use crate::graph::{Channel, Issue};
use crate::templates::{self, Choice, NewTemplate, Published, Template};
use crate::{audit, Error, Result};

pub const STARTERS: &str = include_str!("starters.json");

/// Who is acting, and whether they may approve and publish.
pub struct Studio<'a> {
    pub pool: &'a PgPool,
    pub tenant: Uuid,
    pub actor: &'a str,
    pub now: DateTime<Utc>,
    pub approver: bool,
}

fn key_ok(key: &str) -> Result<()> {
    let good = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    if key.is_empty() || key.len() > 100 || !key.chars().all(good) {
        return Err(Error::Invalid(
            "a key is 1 to 100 letters, digits, '-', '_' or '.'".into(),
        ));
    }
    Ok(())
}

fn invalid(e: String) -> Error {
    Error::Invalid(e)
}

/// Studio emails change only through the studio, and with approval switched
/// on, nobody publishes email around it.
pub async fn direct_email_allowed(pool: &PgPool, tenant: Uuid, key: &str) -> Result<()> {
    let designed: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM email_designs WHERE tenant_id=$1 AND key=$2)")
            .bind(tenant)
            .bind(key)
            .fetch_one(pool)
            .await?;
    if designed {
        return Err(Error::Conflict(format!(
            "'{key}' is made in the Email Studio: publish it there"
        )));
    }
    if crate::quality::settings(pool, tenant).await?.require_email_approval {
        return Err(Error::Conflict(
            "email needs approval here: make it in the Email Studio".into(),
        ));
    }
    Ok(())
}

// ---- Brands ----

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct SavedBrand {
    pub key: String,
    #[sqlx(json)]
    #[serde(flatten)]
    pub config: Brand,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

impl Studio<'_> {
    pub async fn brands(&self) -> Result<Vec<SavedBrand>> {
        Ok(sqlx::query_as(
            "SELECT key, config, updated_by, updated_at FROM email_brands WHERE tenant_id=$1 ORDER BY key",
        )
        .bind(self.tenant)
        .fetch_all(self.pool)
        .await?)
    }

    async fn brand(&self, key: Option<&str>) -> Result<Brand> {
        let Some(key) = key else { return Ok(Brand::default()) };
        let found: Option<Value> = sqlx::query_scalar("SELECT config FROM email_brands WHERE tenant_id=$1 AND key=$2")
            .bind(self.tenant)
            .bind(key)
            .fetch_optional(self.pool)
            .await?;
        serde_json::from_value(found.ok_or(Error::NotFound("brand"))?).map_err(|e| invalid(e.to_string()))
    }

    /// Changes no published email: each keeps the brand as it was.
    pub async fn save_brand(&self, key: &str, b: &Brand) -> Result<SavedBrand> {
        key_ok(key)?;
        b.check().map_err(invalid)?;
        let mut tx = self.pool.begin().await?;
        let saved = sqlx::query_as(
            "INSERT INTO email_brands VALUES ($1,$2,$3,$4,$5) ON CONFLICT (tenant_id, key) DO UPDATE SET config=$3, updated_by=$4, updated_at=$5
             RETURNING key, config, updated_by, updated_at",
        )
        .bind(self.tenant)
        .bind(key)
        .bind(json!(b))
        .bind(self.actor)
        .bind(self.now)
        .fetch_one(&mut *tx)
        .await?;
        audit(&mut tx, self.now, self.tenant, self.actor, "brand.save", key, json!(b)).await?;
        tx.commit().await?;
        Ok(saved)
    }

    pub async fn remove_brand(&self, key: &str) -> Result<()> {
        let used: Vec<String> = sqlx::query_scalar(
            "SELECT key FROM email_designs WHERE tenant_id=$1 AND design->>'brand'=$2 AND archived_at IS NULL",
        )
        .bind(self.tenant)
        .bind(key)
        .fetch_all(self.pool)
        .await?;
        if !used.is_empty() {
            return Err(Error::Conflict(format!("emails use this brand: {}", used.join(", "))));
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM email_brands WHERE tenant_id=$1 AND key=$2")
            .bind(self.tenant)
            .bind(key)
            .execute(&mut *tx)
            .await?;
        audit(
            &mut tx,
            self.now,
            self.tenant,
            self.actor,
            "brand.remove",
            key,
            json!({}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

// ---- Components ----

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct SavedComponent {
    pub key: String,
    pub version: i32,
    #[sqlx(json)]
    #[serde(flatten)]
    pub config: Component,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct RollOut {
    /// Published again with the new version.
    pub published: Vec<String>,
    /// Not published: unpublished changes, waiting for approval, or problems.
    pub skipped: BTreeMap<String, String>,
}

impl Studio<'_> {
    /// The newest version of each.
    pub async fn components(&self) -> Result<Vec<SavedComponent>> {
        Ok(sqlx::query_as(
            "SELECT DISTINCT ON (key) key, version, config, created_by, created_at FROM email_components WHERE tenant_id=$1
             ORDER BY key, version DESC",
        )
        .bind(self.tenant)
        .fetch_all(self.pool)
        .await?)
    }

    pub async fn component(&self, key: &str, version: Option<i32>) -> Result<SavedComponent> {
        sqlx::query_as(
            "SELECT key, version, config, created_by, created_at FROM email_components WHERE tenant_id=$1 AND key=$2
             AND ($3::int IS NULL OR version=$3) ORDER BY version DESC LIMIT 1",
        )
        .bind(self.tenant)
        .bind(key)
        .bind(version)
        .fetch_optional(self.pool)
        .await?
        .ok_or(Error::NotFound("component"))
    }

    pub async fn component_versions(&self, key: &str) -> Result<Vec<SavedComponent>> {
        Ok(sqlx::query_as(
            "SELECT key, version, config, created_by, created_at FROM email_components WHERE tenant_id=$1 AND key=$2 ORDER BY version DESC",
        )
        .bind(self.tenant)
        .bind(key)
        .fetch_all(self.pool)
        .await?)
    }

    /// Every save is a new version; emails already published keep theirs.
    pub async fn save_component(&self, key: &str, mut c: Component) -> Result<SavedComponent> {
        key_ok(key)?;
        c.check().map_err(invalid)?;
        if let Some(b) = &c.brand {
            self.brand(Some(b)).await?;
        }
        if let Ok(old) = self.component(key, None).await {
            if old.config.section.locked && !self.approver {
                return Err(Error::Conflict(
                    "this component is locked: someone who may approve emails can change it".into(),
                ));
            }
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 3))")
            .bind(format!("{}:{key}", self.tenant))
            .execute(&mut *tx)
            .await?;
        let saved: SavedComponent = sqlx::query_as(
            "INSERT INTO email_components VALUES ($1,$2,(SELECT COALESCE(MAX(version),0)+1 FROM email_components WHERE tenant_id=$1 AND key=$2),$3,$4,$5)
             RETURNING key, version, config, created_by, created_at",
        )
        .bind(self.tenant)
        .bind(key)
        .bind(json!(c))
        .bind(self.actor)
        .bind(self.now)
        .fetch_one(&mut *tx)
        .await?;
        audit(
            &mut tx,
            self.now,
            self.tenant,
            self.actor,
            "component.save",
            key,
            json!({"version": saved.version}),
        )
        .await?;
        tx.commit().await?;
        Ok(saved)
    }

    /// The emails whose working copy uses it, and the published versions.
    pub async fn usage(&self, key: &str) -> Result<Value> {
        let drafts: Vec<String> = sqlx::query_scalar(
            "SELECT key FROM email_designs WHERE tenant_id=$1 AND archived_at IS NULL
               AND EXISTS (SELECT 1 FROM jsonb_array_elements(design->'sections') s WHERE s->>'component'=$2) ORDER BY key",
        )
        .bind(self.tenant)
        .bind(key)
        .fetch_all(self.pool)
        .await?;
        let published: Vec<(String, i32, i32)> = sqlx::query_as(
            "SELECT key, version, (studio->'components'->>$2)::int FROM templates WHERE tenant_id=$1 AND studio->'components' ? $2
             ORDER BY key, version",
        )
        .bind(self.tenant)
        .bind(key)
        .fetch_all(self.pool)
        .await?;
        let published: Vec<Value> = published
            .into_iter()
            .map(|(k, v, c)| json!({"email": k, "version": v, "component_version": c}))
            .collect();
        Ok(json!({"emails": drafts, "published": published}))
    }

    /// Publishes again every email that follows the newest version of this
    /// component and has nothing else unpublished.
    pub async fn roll_out(&self, key: &str) -> Result<RollOut> {
        let Value::Object(u) = self.usage(key).await? else {
            unreachable!("an object")
        };
        let mut out = RollOut {
            published: vec![],
            skipped: BTreeMap::new(),
        };
        for email in u["emails"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let e = self.email(email).await?;
            let follows = e
                .design
                .sections
                .iter()
                .any(|s| s.component.as_deref() == Some(key) && s.version.is_none());
            let why = if !follows {
                Some("it uses a fixed version")
            } else if e.state != "published" {
                Some("it has changes that are not published")
            } else {
                None
            };
            if let Some(why) = why {
                out.skipped.insert(email.into(), why.into());
                continue;
            }
            match self.publish(email, self.tenant).await {
                Ok(_) => out.published.push(email.into()),
                Err(e) => {
                    out.skipped.insert(email.into(), e.to_string());
                }
            }
        }
        Ok(out)
    }
}

// ---- Emails ----

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Email {
    pub key: String,
    pub name: String,
    #[sqlx(json)]
    pub design: Design,
    pub revision: i32,
    /// draft, in_review, approved or published.
    pub state: String,
    pub published_version: Option<i32>,
    pub submitted_by: Option<String>,
    pub reviewed_by: Option<String>,
    pub review_note: Option<String>,
    pub archived_at: Option<DateTime<Utc>>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

const EMAIL: &str = "key, name, design, revision, state, published_version, submitted_by, reviewed_by, review_note, archived_at, updated_by, updated_at";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewEmail {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub brand: Option<String>,
    /// One of these, or nothing for an empty email.
    #[serde(default)]
    pub starter: Option<String>,
    #[serde(default)]
    pub copy_of: Option<String>,
    /// An existing email template that was not made here.
    #[serde(default)]
    pub template: Option<String>,
    #[serde(default)]
    pub design: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    #[serde(default)]
    pub name: Option<String>,
    pub design: Value,
    /// Stops two people silently overwriting each other.
    pub expected_revision: i32,
}

#[derive(Debug, Serialize)]
pub struct PublishedEmail {
    pub key: String,
    pub version: i32,
    pub warnings: Vec<Finding>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Filter {
    pub state: Option<String>,
    #[serde(default)]
    pub archived: bool,
    pub brand: Option<String>,
    pub search: Option<String>,
}

impl Studio<'_> {
    pub async fn emails(&self, f: &Filter) -> Result<Vec<Email>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {EMAIL} FROM email_designs WHERE tenant_id=$1 AND (archived_at IS NOT NULL)=$2 AND ($3::text IS NULL OR state=$3)
               AND ($4::text IS NULL OR design->>'brand'=$4)
               AND ($5::text IS NULL OR strpos(lower(name || ' ' || key || ' ' || (design->>'subject')), lower($5)) > 0)
             ORDER BY updated_at DESC LIMIT 500"
        ))
        .bind(self.tenant)
        .bind(f.archived)
        .bind(&f.state)
        .bind(&f.brand)
        .bind(&f.search)
        .fetch_all(self.pool)
        .await?)
    }

    pub async fn email(&self, key: &str) -> Result<Email> {
        sqlx::query_as(&format!(
            "SELECT {EMAIL} FROM email_designs WHERE tenant_id=$1 AND key=$2"
        ))
        .bind(self.tenant)
        .bind(key)
        .fetch_optional(self.pool)
        .await?
        .ok_or(Error::NotFound("email"))
    }

    pub async fn create(&self, n: &NewEmail) -> Result<Email> {
        key_ok(&n.key)?;
        if n.name.trim().is_empty() {
            return Err(Error::Invalid("an email needs a name".into()));
        }
        let given = [
            n.starter.is_some(),
            n.copy_of.is_some(),
            n.template.is_some(),
            n.design.is_some(),
        ];
        if given.iter().filter(|g| **g).count() > 1 {
            return Err(Error::Invalid(
                "start from one of starter, copy_of, template or design".into(),
            ));
        }
        let mut d = if let Some(s) = &n.starter {
            let all: Value = serde_json::from_str(STARTERS).expect("starters are valid JSON");
            let found = all.as_array().into_iter().flatten().find(|x| x["key"] == json!(s));
            Design::parse(found.ok_or(Error::NotFound("starter"))?["design"].clone()).map_err(invalid)?
        } else if let Some(other) = &n.copy_of {
            let source = self.email(other).await?;
            let brand = source.design.brand.clone();
            if brand.is_some() && brand != n.brand && n.brand.is_some() && !self.brand(brand.as_deref()).await?.shared {
                return Err(Error::Conflict(
                    "that email's brand is not shared with other brands".into(),
                ));
            }
            source.design
        } else if let Some(t) = &n.template {
            let t = templates::get(self.pool, self.tenant, t, None).await?;
            if t.content.channel != Channel::Email {
                return Err(Error::Invalid("that template is not an email".into()));
            }
            Design {
                subject: t.content.subject.unwrap_or_default(),
                html: Some(t.content.body),
                text: t.content.text,
                ..Default::default()
            }
        } else if let Some(d) = &n.design {
            Design::parse(d.clone()).map_err(invalid)?
        } else {
            Design::default()
        };
        if n.brand.is_some() {
            d.brand = n.brand.clone();
        }
        // A new email of a brand starts with its header and footer.
        let brand = self.brand(d.brand.as_deref()).await?;
        if n.starter.is_some() || (n.copy_of.is_none() && n.template.is_none() && n.design.is_none()) {
            let part = |c: &Option<String>, id: &str| {
                c.as_ref().map(|c| Section {
                    id: id.into(),
                    component: Some(c.clone()),
                    ..Default::default()
                })
            };
            if let Some(h) = part(&brand.header, "brand_header") {
                d.sections.insert(0, h);
            }
            d.sections.extend(part(&brand.footer, "brand_footer"));
        }
        let mut tx = self.pool.begin().await?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM templates WHERE tenant_id=$1 AND key=$2)")
            .bind(self.tenant)
            .bind(&n.key)
            .fetch_one(&mut *tx)
            .await?;
        if exists && n.template.as_deref() != Some(n.key.as_str()) {
            return Err(Error::Conflict(format!(
                "a template called '{}' exists; to take it over, give it as 'template'",
                n.key
            )));
        }
        let e: Email = sqlx::query_as(&format!(
            "INSERT INTO email_designs (tenant_id, key, name, design, updated_by, updated_at) VALUES ($1,$2,$3,$4,$5,$6)
             ON CONFLICT DO NOTHING RETURNING {EMAIL}"
        ))
        .bind(self.tenant)
        .bind(&n.key)
        .bind(n.name.trim())
        .bind(json!(d))
        .bind(self.actor)
        .bind(self.now)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::Conflict(format!("an email called '{}' exists", n.key)))?;
        audit(
            &mut tx,
            self.now,
            self.tenant,
            self.actor,
            "email.create",
            &n.key,
            json!({"name": e.name}),
        )
        .await?;
        tx.commit().await?;
        Ok(e)
    }

    pub async fn save(&self, key: &str, c: &Change) -> Result<Email> {
        let mut d = Design::parse(c.design.clone()).map_err(invalid)?;
        let old = self.email(key).await?;
        if old.archived_at.is_some() {
            return Err(Error::Conflict("the email is archived: restore it first".into()));
        }
        if !self.approver {
            locked_unchanged(&old.design.sections, &d.sections)?;
        }
        if let Some(b) = &d.brand {
            self.brand(Some(b)).await?;
        }
        // Translations of blocks that no longer exist are dropped.
        let mut ids = BTreeSet::new();
        design::walk_blocks(&mut d.sections.clone(), &mut |b| {
            ids.insert(b.id().to_string());
        });
        for texts in d.translations.values_mut() {
            texts.retain(|k, _| k.split_once('.').is_none_or(|(id, _)| ids.contains(id)));
        }
        let name = c
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(&old.name);
        let changed = d != old.design;
        let mut tx = self.pool.begin().await?;
        let saved: Option<Email> = sqlx::query_as(&format!(
            "UPDATE email_designs SET design=$3, name=$4, revision=revision+1, updated_by=$5, updated_at=$6,
                state=CASE WHEN $8 THEN 'draft' ELSE state END,
                submitted_by=CASE WHEN $8 THEN NULL ELSE submitted_by END,
                reviewed_by=CASE WHEN $8 THEN NULL ELSE reviewed_by END
             WHERE tenant_id=$1 AND key=$2 AND revision=$7 RETURNING {EMAIL}"
        ))
        .bind(self.tenant)
        .bind(key)
        .bind(json!(d))
        .bind(name)
        .bind(self.actor)
        .bind(self.now)
        .bind(c.expected_revision)
        .bind(changed)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(saved) = saved else {
            return Err(Error::Conflict(format!(
                "the email changed: you edited revision {}, the latest is {}",
                c.expected_revision, old.revision
            )));
        };
        tx.commit().await?;
        Ok(saved)
    }

    async fn set_state(&self, key: &str, from: &[&str], to: &str, note: Option<&str>) -> Result<Email> {
        let e = self.email(key).await?;
        if e.archived_at.is_some() {
            return Err(Error::Conflict("the email is archived".into()));
        }
        if !from.contains(&e.state.as_str()) {
            return Err(Error::Conflict(format!(
                "the email is {}, so it cannot become {to}",
                e.state.replace('_', " ")
            )));
        }
        let mut tx = self.pool.begin().await?;
        let (submitted, reviewed) = match to {
            "in_review" => (Some(self.actor), None),
            "approved" => (e.submitted_by.as_deref(), Some(self.actor)),
            _ => (None, Some(self.actor)),
        };
        let e: Email = sqlx::query_as(&format!(
            "UPDATE email_designs SET state=$3, submitted_by=$4, reviewed_by=$5, review_note=$6, revision=revision+1, updated_at=$7
             WHERE tenant_id=$1 AND key=$2 RETURNING {EMAIL}"
        ))
        .bind(self.tenant)
        .bind(key)
        .bind(to)
        .bind(submitted)
        .bind(reviewed)
        .bind(note)
        .bind(self.now)
        .fetch_one(&mut *tx)
        .await?;
        audit(
            &mut tx,
            self.now,
            self.tenant,
            self.actor,
            &format!("email.{to}"),
            key,
            json!({"note": note}),
        )
        .await?;
        tx.commit().await?;
        Ok(e)
    }

    /// Asks for approval. Refused while it has errors.
    pub async fn submit(&self, key: &str) -> Result<Email> {
        let e = self.email(key).await?;
        self.build(&e.design).await?;
        self.set_state(key, &["draft"], "in_review", None).await
    }

    /// Someone other than whoever asked.
    pub async fn approve(&self, key: &str, note: Option<&str>) -> Result<Email> {
        let e = self.email(key).await?;
        if !self.approver {
            return Err(Error::Conflict("only someone who may approve emails can".into()));
        }
        if e.submitted_by.as_deref() == Some(self.actor) {
            return Err(Error::Conflict(
                "someone other than whoever asked for approval must give it".into(),
            ));
        }
        self.set_state(key, &["in_review"], "approved", note).await
    }

    pub async fn reject(&self, key: &str, note: &str) -> Result<Email> {
        if !self.approver {
            return Err(Error::Conflict("only someone who may approve emails can".into()));
        }
        if note.trim().is_empty() {
            return Err(Error::Invalid("say what to change".into()));
        }
        self.set_state(key, &["in_review", "approved"], "draft", Some(note))
            .await
    }

    pub async fn archive(&self, key: &str, archived: bool) -> Result<Email> {
        let mut tx = self.pool.begin().await?;
        let e: Email = sqlx::query_as(&format!(
            "UPDATE email_designs SET archived_at=CASE WHEN $3 THEN $4 END, updated_at=$4 WHERE tenant_id=$1 AND key=$2 RETURNING {EMAIL}"
        ))
        .bind(self.tenant)
        .bind(key)
        .bind(archived)
        .bind(self.now)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound("email"))?;
        let what = if archived { "email.archive" } else { "email.restore" };
        audit(&mut tx, self.now, self.tenant, self.actor, what, key, json!({})).await?;
        tx.commit().await?;
        Ok(e)
    }

    /// Makes a published version the working copy again.
    pub async fn restore(&self, key: &str, version: i32) -> Result<Email> {
        let t = templates::get(self.pool, self.tenant, key, Some(version)).await?;
        let design = t
            .studio
            .ok_or_else(|| Error::Conflict("that version was not made in the studio".into()))?
            .design;
        let e = self.email(key).await?;
        self.save(
            key,
            &Change {
                name: None,
                design,
                expected_revision: e.revision,
            },
        )
        .await
    }

    /// Ends an experiment: the winning variant becomes the email.
    pub async fn keep_variant(&self, key: &str, variant: &str) -> Result<Email> {
        let e = self.email(key).await?;
        let d = e.design.variant(variant).ok_or(Error::NotFound("variant"))?;
        self.save(
            key,
            &Change {
                name: None,
                design: json!(d),
                expected_revision: e.revision,
            },
        )
        .await
    }

    pub async fn versions(&self, key: &str) -> Result<Vec<Template>> {
        let rows: Vec<Template> = sqlx::query_as(
            "SELECT key, version, channel, subject, body, text, link, created_by, created_at, studio, whatsapp FROM templates
             WHERE tenant_id=$1 AND key=$2 ORDER BY version DESC",
        )
        .bind(self.tenant)
        .bind(key)
        .fetch_all(self.pool)
        .await?;
        Ok(rows)
    }

    /// The brand and components a design uses, as they are now.
    pub async fn library(&self, d: &Design) -> Result<(Library, BTreeMap<String, i32>)> {
        let brand = self.brand(d.brand.as_deref()).await?;
        let mut lib = Library {
            brand,
            components: Default::default(),
        };
        let mut used = BTreeMap::new();
        let sections = d.sections.iter().chain(
            d.experiment
                .iter()
                .flat_map(|e| &e.variants)
                .flat_map(|v| v.sections.iter().flatten()),
        );
        for s in sections {
            let Some(key) = &s.component else { continue };
            let c = match self.component(key, s.version).await {
                Ok(c) => c,
                Err(Error::NotFound(_)) => {
                    let which = s.version.map_or("any version".into(), |v| format!("version {v}"));
                    return Err(Error::Invalid(format!(
                        "{}: the component '{key}' has no {which}",
                        s.id
                    )));
                }
                Err(e) => return Err(e),
            };
            if let Some(owner) = c.config.brand.as_ref().filter(|b| Some(*b) != d.brand.as_ref()) {
                let shared = self.brand(Some(owner)).await.is_ok_and(|b| b.shared);
                if !shared {
                    return Err(Error::Invalid(format!(
                        "{}: '{key}' belongs to the brand '{owner}', which is not shared",
                        s.id
                    )));
                }
            }
            used.insert(key.clone(), c.version);
            lib.components.insert((key.clone(), s.version), c.config);
        }
        Ok((lib, used))
    }

    /// Every variant in every language, and what is wrong with each.
    pub async fn build(&self, d: &Design) -> Result<(Vec<Choice>, Vec<Finding>, BTreeMap<String, i32>)> {
        let (lib, used) = self.library(d).await?;
        let sender = crate::esp::get(self.pool, self.tenant).await?.is_some();
        let mut variants = vec![("A".to_string(), d.experiment.as_ref().map_or(100, |e| e.weight))];
        variants.extend(
            d.experiment
                .iter()
                .flat_map(|e| &e.variants)
                .map(|v| (v.name.clone(), v.weight)),
        );
        let languages = [String::new()].into_iter().chain(d.translations.keys().cloned());
        let (mut options, mut findings) = (vec![], BTreeSet::new());
        for language in languages {
            for (name, weight) in &variants {
                let one = d.variant(name).expect("listed above");
                let one = if language.is_empty() {
                    one
                } else {
                    one.translated(&language)
                };
                let c: Compiled = compile(&one, &lib, false).map_err(invalid)?;
                for mut f in check::check(&one, &c, &lib.brand, sender) {
                    let mut place = vec![];
                    if variants.len() > 1 {
                        place.push(format!("variant {name}"));
                    }
                    if !language.is_empty() {
                        place.push(language.clone());
                    }
                    if !place.is_empty() {
                        f.message = format!("{} ({})", f.message, place.join(", "));
                    }
                    findings.insert(f);
                }
                options.push(Choice {
                    variant: name.clone(),
                    weight: *weight,
                    language: language.clone(),
                    content: c,
                });
            }
        }
        let findings: Vec<Finding> = findings.into_iter().collect();
        let errors: Vec<Issue> = findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .map(|f| Issue {
                code: f.code,
                node: f.block.clone(),
                message: f.message.clone(),
            })
            .collect();
        if !errors.is_empty() {
            return Err(Error::Issues(errors));
        }
        Ok((options, findings, used))
    }

    /// A new version for journeys to use. `target` is this tenant, or a
    /// sandbox of it, where publishing is rehearsal and needs no approval.
    pub async fn publish(&self, key: &str, target: Uuid) -> Result<PublishedEmail> {
        let e = self.email(key).await?;
        let live = target == self.tenant;
        if e.archived_at.is_some() {
            return Err(Error::Conflict("the email is archived".into()));
        }
        if live && !self.approver {
            return Err(Error::Conflict(
                "only someone who may approve emails can publish".into(),
            ));
        }
        let approval = crate::quality::settings(self.pool, self.tenant)
            .await?
            .require_email_approval;
        if live && approval && !["approved", "published"].contains(&e.state.as_str()) {
            return Err(Error::Conflict(
                "this email needs approval before it is published".into(),
            ));
        }
        let (options, findings, components) = self.build(&e.design).await?;
        let first = &options[0].content;
        let t = NewTemplate {
            channel: Channel::Email,
            subject: Some(first.subject.clone()),
            body: first.html.clone(),
            text: Some(first.text.clone()),
            link: None,
        };
        let studio = Published {
            design: json!(e.design),
            brand: e.design.brand.clone(),
            compiler: VERSION,
            components,
            options,
        };
        let mut tx = self.pool.begin().await?;
        // Nobody may change it between reading and publishing it.
        let now_revision: i32 =
            sqlx::query_scalar("SELECT revision FROM email_designs WHERE tenant_id=$1 AND key=$2 FOR UPDATE")
                .bind(self.tenant)
                .bind(key)
                .fetch_one(&mut *tx)
                .await?;
        if now_revision != e.revision {
            return Err(Error::Conflict(
                "the email changed while it was being published; try again".into(),
            ));
        }
        let saved = templates::save_in(
            &mut tx,
            target,
            key,
            &t,
            templates::Extra::Studio(&studio),
            self.actor,
            self.now,
        )
        .await?;
        if live {
            sqlx::query(
                "UPDATE email_designs SET state='published', published_version=$3 WHERE tenant_id=$1 AND key=$2",
            )
            .bind(self.tenant)
            .bind(key)
            .bind(saved.version)
            .execute(&mut *tx)
            .await?;
        }
        let detail = json!({"version": saved.version, "sandbox": (!live).then_some(target)});
        audit(&mut tx, self.now, self.tenant, self.actor, "email.publish", key, detail).await?;
        tx.commit().await?;
        let warnings = findings
            .into_iter()
            .filter(|f| f.severity == Severity::Warning)
            .collect();
        Ok(PublishedEmail {
            key: key.into(),
            version: saved.version,
            warnings,
        })
    }
}

/// Locked sections stay as they were, and stay locked.
fn locked_unchanged(old: &[Section], new: &[Section]) -> Result<()> {
    for s in old.iter().filter(|s| s.locked) {
        if new.iter().find(|n| n.id == s.id) != Some(s) {
            let name = if s.name.is_empty() { &s.id } else { &s.name };
            return Err(Error::Conflict(format!(
                "'{name}' is locked: someone who may approve emails can change or remove it"
            )));
        }
    }
    Ok(())
}

// ---- Media ----

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Asset {
    pub id: Uuid,
    pub name: String,
    pub media_type: String,
    pub size: i32,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

pub const MAX_ASSET: usize = 5 * 1024 * 1024;

/// By its first bytes: what it says it is does not count.
pub fn media_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

impl Studio<'_> {
    pub async fn assets(&self) -> Result<Vec<Asset>> {
        Ok(sqlx::query_as(
            "SELECT id, name, media_type, octet_length(bytes) AS size, created_by, created_at FROM email_assets WHERE tenant_id=$1
             ORDER BY created_at DESC LIMIT 1000",
        )
        .bind(self.tenant)
        .fetch_all(self.pool)
        .await?)
    }

    pub async fn upload(&self, name: &str, bytes: &[u8]) -> Result<Asset> {
        let kind = media_type(bytes).ok_or_else(|| Error::Invalid("send a PNG, JPEG, GIF or WebP image".into()))?;
        if bytes.len() > MAX_ASSET {
            return Err(Error::Invalid("an image may be at most 5 MB".into()));
        }
        let name: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '-'
                }
            })
            .take(100)
            .collect();
        let name = if name.trim_matches(['-', '.']).is_empty() {
            "image".into()
        } else {
            name
        };
        let mut tx = self.pool.begin().await?;
        let a: Asset = sqlx::query_as(
            "INSERT INTO email_assets VALUES ($1,$2,$3,$4,$5,$6,$7)
             RETURNING id, name, media_type, octet_length(bytes) AS size, created_by, created_at",
        )
        .bind(Uuid::new_v4())
        .bind(self.tenant)
        .bind(&name)
        .bind(kind)
        .bind(bytes)
        .bind(self.actor)
        .bind(self.now)
        .fetch_one(&mut *tx)
        .await?;
        audit(
            &mut tx,
            self.now,
            self.tenant,
            self.actor,
            "asset.upload",
            &a.id.to_string(),
            json!({"name": name}),
        )
        .await?;
        tx.commit().await?;
        Ok(a)
    }

    /// Refused while an email uses it, since sent email would show a gap.
    pub async fn remove_asset(&self, id: Uuid, force: bool) -> Result<()> {
        let mark = format!("/v1/media/{id}/");
        let used: Vec<String> = sqlx::query_scalar(
            "SELECT key FROM email_designs WHERE tenant_id=$1 AND strpos(design::text, $2) > 0
             UNION SELECT key FROM templates WHERE tenant_id=$1 AND strpos(body, $2) > 0",
        )
        .bind(self.tenant)
        .bind(&mark)
        .fetch_all(self.pool)
        .await?;
        if !used.is_empty() && !force {
            return Err(Error::Conflict(format!(
                "used by {}; add ?force=true to delete it anyway",
                used.join(", ")
            )));
        }
        let mut tx = self.pool.begin().await?;
        let n = sqlx::query("DELETE FROM email_assets WHERE tenant_id=$1 AND id=$2")
            .bind(self.tenant)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n == 0 {
            return Err(Error::NotFound("image"));
        }
        audit(
            &mut tx,
            self.now,
            self.tenant,
            self.actor,
            "asset.remove",
            &id.to_string(),
            json!({"used_by": used}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

pub async fn asset_bytes(pool: &PgPool, id: Uuid) -> Result<(String, Vec<u8>)> {
    sqlx::query_as("SELECT media_type, bytes FROM email_assets WHERE id=$1")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::NotFound("image"))
}

/// What can be put into an email: fields seen in profiles and events.
pub async fn fields(pool: &PgPool, tenant: Uuid) -> Result<Value> {
    let profiles: Vec<Value> =
        sqlx::query_scalar("SELECT profile FROM customers WHERE tenant_id=$1 ORDER BY updated_at DESC LIMIT 200")
            .bind(tenant)
            .fetch_all(pool)
            .await?;
    let mut customer = BTreeSet::new();
    for p in &profiles {
        if let Value::Object(o) = templates::customer("", p) {
            customer.extend(
                o.into_iter()
                    .filter(|(_, v)| !v.is_object())
                    .map(|(k, _)| format!("customer.{k}")),
            );
        }
    }
    let events: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT event_type, array_agg(DISTINCT k ORDER BY k) FROM (
            SELECT event_type, jsonb_object_keys(data) k FROM (SELECT event_type, data FROM event_inbox WHERE tenant_id=$1
                ORDER BY received_at DESC LIMIT 2000) e WHERE jsonb_typeof(data)='object') x GROUP BY 1 ORDER BY 1",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    let audiences: Vec<(String, String)> = sqlx::query_as(
        "SELECT audience_id, name FROM audiences WHERE tenant_id=$1 AND retired_at IS NULL ORDER BY name",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    let events: BTreeMap<String, Vec<String>> = events
        .into_iter()
        .map(|(t, keys)| (t, keys.into_iter().map(|k| format!("event.{k}")).collect()))
        .collect();
    Ok(json!({
        "customer": customer,
        "events": events,
        "journey": ["journey.name", "journey.step", "journey.version", "campaign.name"],
        "links": ["unsubscribe_url", "preferences_url"],
        "audiences": audiences.into_iter().map(|(id, name)| json!({"id": id, "name": name})).collect::<Vec<_>>(),
    }))
}
