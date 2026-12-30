//! Squid-CRM's webhooks (envelope 1.0), for running without PyCustomerHub.
//!
//! * `person.*` keeps the customer's profile. The customer id is the Squid-CRM
//!   person id, and names, email and phone are stored where PyCustomerHub
//!   would put them, so templates work unchanged if it is added later.
//! * Archiving a person stops their journeys; deleting one erases them.
//! * `opportunity.*` is an event for the opportunity's point of contact.
//! * Companies, tasks and notes are not about one customer and are ignored.
//!
//! Squid-CRM sends changes without order and repeats them when unsure, so
//! every change is dated and every event has an id. It carries no consent:
//! permission must come from elsewhere.

use std::collections::HashMap;

use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::customers::{self, Change, Changed};
use crate::intake::{Event, Intake};
use crate::quality::Received;
use crate::{Error, Result};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Workspace {
    tenant_id: Uuid,
    secret: Option<String>,
    #[serde(default)]
    secrets: Vec<String>,
}

/// `{"<workspace id>": {"tenant_id": "...", "secrets": ["..."]}}`, the same
/// format as PyCustomerHub's `PYCUSTOMERHUB_SQUID_CRM_WORKSPACES`.
#[derive(Default)]
pub struct Workspaces(HashMap<Uuid, (Uuid, Vec<String>)>);

impl Workspaces {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let given: HashMap<Uuid, Workspace> = serde_json::from_str(raw)?;
        let mut out = HashMap::new();
        for (id, w) in given {
            let secrets: Vec<String> = w.secret.into_iter().chain(w.secrets).collect();
            anyhow::ensure!(
                !secrets.is_empty() && secrets.iter().all(|s| s.len() >= 16),
                "workspace {id} needs a secret of at least 16 characters"
            );
            out.insert(id, (w.tenant_id, secrets));
        }
        Ok(Workspaces(out))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    id: Uuid,
    #[serde(rename = "type")]
    kind: String,
    schema_version: String,
    occurred_at: DateTime<Utc>,
    data: Map<String, Value>,
}

/// A Squid-CRM webhook header: `x-squid-crm-<name>`, or the older
/// `x-squid-<name>` that Squid-CRM still sends beside it.
fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(format!("x-squid-crm-{name}"))
        .or_else(|| headers.get(format!("x-squid-{name}")))
        .and_then(|v| v.to_str().ok())
}

/// `None` when the signature is not valid for the workspace it names.
pub async fn receive(
    workspaces: &Workspaces,
    intake: &Intake,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Option<Value>> {
    let invalid = |m: &str| Error::Invalid(m.into());
    let signature = header(headers, "signature").unwrap_or_default();
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Named {
        workspace_id: Uuid,
    }
    let Ok(named) = serde_json::from_slice::<Named>(body) else {
        return Ok(None);
    };
    let Some((tenant, secrets)) = workspaces.0.get(&named.workspace_id) else {
        return Ok(None);
    };
    let given = hex::decode(signature.trim().strip_prefix("sha256=").unwrap_or_default()).unwrap_or_default();
    let signed = |secret: &String| {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
        mac.update(body);
        mac.verify_slice(&given).is_ok()
    };
    if !secrets.iter().any(signed) {
        return Ok(None);
    }
    // Not the parser's own message: it can quote the personal data it read.
    let e: Envelope =
        serde_json::from_slice(body).map_err(|_| invalid("the body is not a Squid-CRM webhook envelope"))?;
    if e.schema_version != "1.0" {
        return Err(invalid("unsupported schemaVersion, expected 1.0"));
    }
    // The headers are not signed: they must say what the signed body says.
    let workspace = named.workspace_id.to_string();
    for (name, signed) in [("workspace-id", workspace.as_str()), ("event-id", &e.id.to_string())] {
        if header(headers, name).is_some_and(|given| !given.trim().eq_ignore_ascii_case(signed)) {
            return Err(invalid(&format!(
                "header x-squid-crm-{name} does not match the signed envelope"
            )));
        }
    }
    match apply(intake, *tenant, &e).await {
        // Nothing the CRM could do about it by trying again.
        Err(Error::Erased) => Ok(Some(json!({"result": "erased"}))),
        other => other.map(Some),
    }
}

async fn apply(intake: &Intake, tenant: Uuid, e: &Envelope) -> Result<Value> {
    let ignored = |why: &str| Ok(json!({"result": "ignored", "reason": why}));
    let text = |k: &str| e.data.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let (object, action) = e.kind.split_once('.').unwrap_or_default();
    let now = intake.clock.now();
    let (customer, fields): (&str, &[&str]) = match object {
        "person" => {
            let id = text("id").ok_or_else(|| Error::Invalid("data.id is missing".into()))?;
            if action == "deleted" {
                intake.erase_customer(tenant, id, "squid-crm").await?;
                return Ok(json!({"result": "erased"}));
            }
            let archived = action == "soft_deleted";
            let change = Change {
                profile: (!archived).then(|| profile(&e.data)),
                changed_at: Some(e.occurred_at.min(now)),
                archived: Some(archived),
                ..Change::default()
            };
            if customers::change(&intake.pool, tenant, id, &change, now).await? == Changed::Stale {
                return Ok(json!({"result": "stale"}));
            }
            if archived {
                return Ok(json!({"result": "archived"}));
            }
            (id, &["id", "jobTitle", "companyId"])
        }
        "opportunity" => match text("pointOfContactId") {
            Some(id) if !matches!(action, "deleted" | "soft_deleted") => (
                id,
                &[
                    "id",
                    "name",
                    "amount",
                    "stage",
                    "closeDate",
                    "companyId",
                    "pointOfContactId",
                    "ownerId",
                ],
            ),
            _ => return ignored("no_point_of_contact"),
        },
        "automation" if action == "triggered" => return automation(intake, tenant, e).await,
        _ => return ignored("not_about_a_customer"),
    };
    let data: Map<String, Value> = fields
        .iter()
        .filter_map(|k| Some((k.to_string(), e.data.get(*k)?.clone())))
        .collect();
    let event = Event {
        event_id: e.id,
        event_type: e.kind.clone(),
        customer_id: customer.to_string(),
        occurred_at: e.occurred_at,
        data: Value::Object(data),
        batch_id: None,
    };
    let r: Received<_> = intake.receive(tenant, "squid-crm", event).await?;
    Ok(json!({"result": "applied", "event": r}))
}

/// A sales rule's own webhook. The event has the run's id, so a run that is
/// tried again, with a new envelope, still counts once.
async fn automation(intake: &Intake, tenant: Uuid, e: &Envelope) -> Result<Value> {
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let at = |k: &str| e.data.get(k).cloned().unwrap_or_default();
    let object = at("object").as_str().unwrap_or_default().to_lowercase();
    let customer = match object.as_str() {
        "person" | "people" => text(&at("id")),
        _ => text(&at("record")["pointOfContactId"]).or_else(|| text(&at("record")["personId"])),
    };
    let Some(customer) = customer else {
        return Ok(json!({"result": "ignored", "reason": "no_point_of_contact"}));
    };
    let event_id = match (text(&at("runId")), text(&at("ruleId"))) {
        (Some(run), rule) => {
            let name = format!("squid-crm:{tenant}:{}:{run}:{}", rule.unwrap_or_default(), at("id"));
            let hash = Sha256::digest(name);
            uuid::Builder::from_custom_bytes(hash[..16].try_into().expect("16 bytes")).into_uuid()
        }
        _ => e.id,
    };
    // Which rule and record, not the record itself, which can hold anything.
    let event = Event {
        event_id,
        event_type: e.kind.clone(),
        customer_id: customer,
        occurred_at: e.occurred_at,
        data: json!({"rule_id": at("ruleId"), "run_id": at("runId"), "object": object, "record_id": at("id")}),
        batch_id: None,
    };
    let r: Received<_> = intake.receive(tenant, "squid-crm", event).await?;
    Ok(json!({"result": "applied", "event": r}))
}

/// Squid-CRM may keep the calling code (`+49`) beside the number. Written as
/// one, `0170 1234567` is +49170...; a number that has its code stays.
fn phone(phones: &Value) -> Option<String> {
    let text = |k: &str| phones[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    let (number, code) = (text("primaryPhoneNumber")?, text("primaryPhoneCallingCode")?);
    let code = code.trim_start_matches(['+', '0']);
    if number.starts_with('+')
        || number.starts_with("00")
        || code.is_empty()
        || !code.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    // Italian numbers keep their zero.
    let rest = if code == "39" {
        number
    } else {
        number.strip_prefix('0').unwrap_or(number)
    };
    Some(format!("+{code} {rest}"))
}

/// The whole person comes every time, so what is absent has been cleared.
fn profile(data: &Map<String, Value>) -> Map<String, Value> {
    let mut data = Value::Object(data.clone());
    if let Some(phone) = phone(&data["phones"]) {
        data["phones"]["primaryPhoneNumber"] = json!(phone);
    }
    let pick = |fields: &[(&str, &str)]| {
        let found: Map<String, Value> = fields
            .iter()
            .filter_map(|(name, path)| {
                let v = data.pointer(path)?.as_str().map(str::trim).filter(|s| !s.is_empty())?;
                Some((name.to_string(), json!(v)))
            })
            .collect();
        if found.is_empty() {
            Value::Null
        } else {
            Value::Object(found)
        }
    };
    [
        (
            "core/contact@1.0",
            pick(&[
                ("email", "/emails/primaryEmail"),
                ("phone", "/phones/primaryPhoneNumber"),
            ]),
        ),
        (
            "core/person@1.0",
            pick(&[("first_name", "/name/firstName"), ("last_name", "/name/lastName")]),
        ),
        (
            "squid/person@1.0",
            pick(&[("job_title", "/jobTitle"), ("company_id", "/companyId")]),
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}
