//! API keys. The tenant always comes from the key, never from the request,
//! so no route can forget to check it.

use std::collections::HashMap;

use axum::extract::{FromRequestParts, Query, Request, State};
use axum::http::{request::Parts, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::clock::Clock;
use crate::sandbox::{self, Sandbox};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Admin,
    /// Data pipelines: may only send events and audience changes.
    Ingest,
    ReadOnly,
    /// People who answer customers: reads everything, and answers, assigns and
    /// closes conversations and decides on agents' drafts.
    Inbox,
    /// People who answer colleagues on Slack and Teams, and see only that.
    Helpdesk,
    /// Software agents: may only use `/v1/mcp` and `/v1/a2a`, where nothing sends.
    AiAgent,
    /// Reads everything and edits email in the studio, but cannot approve,
    /// publish, or change brands.
    Designer,
    /// A key with `permissions` instead of a role.
    #[default]
    #[serde(skip_deserializing)]
    Scoped,
}

/// None of them includes another, except that an administrator may do
/// everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Permission {
    /// Looks at everything, and changes nothing.
    #[serde(rename = "engagement.read")]
    Read,
    /// Writes to people: campaigns, journeys that are published, conversations.
    /// Never their consent, and it approves no agent's proposal.
    #[serde(rename = "engagement.execute")]
    Execute,
    #[serde(rename = "engagement.admin")]
    Admin,
}

/// Whom an answer is about, for the versioned API.
#[derive(Debug, Clone, Copy)]
pub struct Tenant(pub Uuid);

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caller {
    pub name: String,
    pub tenant_id: Uuid,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub permissions: Vec<Permission>,
    /// Set when the request is about a sandbox; `tenant_id` is then the
    /// sandbox's, so every route works there unchanged.
    #[serde(skip)]
    pub sandbox: Option<Sandbox>,
    #[serde(skip)]
    home: Option<Uuid>,
}

impl Caller {
    pub fn clock(&self) -> Clock {
        self.sandbox.as_ref().map(Sandbox::clock).unwrap_or_default()
    }
    pub fn home_tenant(&self) -> Uuid {
        self.home.unwrap_or(self.tenant_id)
    }
    /// Whose conversations: `customer`, `employee`, or `None` for both.
    pub fn party(&self) -> Option<&'static str> {
        match self.role {
            Role::Admin => None,
            Role::Helpdesk => Some("employee"),
            _ => Some("customer"),
        }
    }
    /// Whether an agent with this key may propose and note things, not only look.
    pub fn may_propose(&self) -> bool {
        self.role != Role::Scoped || self.permissions.contains(&Permission::Execute)
    }
    pub fn may_look(&self) -> bool {
        self.role != Role::Scoped || self.permissions.contains(&Permission::Read)
    }
}

/// Keys are held and looked up by SHA-256, so a lookup's timing says nothing
/// useful about the key.
#[derive(Clone)]
pub struct Keys(HashMap<[u8; 32], Caller>);

impl Keys {
    /// `{"<key>": {"name": "...", "tenant_id": "...", "role": "admin|ingest|read_only|designer|inbox|helpdesk|ai_agent"}}`,
    /// or `"permissions": ["engagement.read", "engagement.execute", "engagement.admin"]` instead of the role.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let mut keys: HashMap<String, Caller> = serde_json::from_str(raw)?;
        anyhow::ensure!(!keys.is_empty(), "no API keys are configured");
        anyhow::ensure!(
            keys.keys().all(|k| k.len() >= 16),
            "API keys must be at least 16 characters"
        );
        for c in keys.values_mut() {
            anyhow::ensure!(
                (c.role == Role::Scoped) != c.permissions.is_empty(),
                "the key '{}' needs either a role or permissions",
                c.name
            );
            if c.permissions.contains(&Permission::Admin) {
                c.role = Role::Admin;
            }
        }
        Ok(Keys(keys.into_iter().map(|(k, v)| (digest(&k), v)).collect()))
    }

    /// Names of those who can answer this tenant's conversations.
    pub fn team(&self, tenant: Uuid) -> Vec<String> {
        let people = self.0.values().filter(|c| c.tenant_id == tenant).filter(|c| {
            matches!(c.role, Role::Admin | Role::Inbox | Role::Helpdesk) || c.permissions.contains(&Permission::Execute)
        });
        let mut names: Vec<String> = people.map(|c| c.name.clone()).collect();
        names.sort();
        names.dedup();
        names
    }
}

fn digest(key: &str) -> [u8; 32] {
    Sha256::digest(key.as_bytes()).into()
}

#[derive(Deserialize)]
struct SandboxParam {
    sandbox: Option<Uuid>,
}

/// `X-Sandbox: <id>`, or `?sandbox=<id>` for senders that cannot set headers.
/// Something unreadable is an error: it must never fall through to live.
fn wanted_sandbox(request: &Request) -> Result<Option<Uuid>, ()> {
    if let Some(h) = request.headers().get("x-sandbox") {
        return h
            .to_str()
            .ok()
            .and_then(|s| Uuid::parse_str(s).ok())
            .map(Some)
            .ok_or(());
    }
    Query::<SandboxParam>::try_from_uri(request.uri())
        .map(|q| q.0.sandbox)
        .map_err(|_| ())
}

pub async fn require(State((keys, pool)): State<(Keys, PgPool)>, mut request: Request, next: Next) -> Response {
    let caller = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(|k| keys.0.get(&digest(k.trim())).cloned());
    let Some(mut caller) = caller else {
        return deny(
            StatusCode::UNAUTHORIZED,
            "send a valid API key as 'Authorization: Bearer <key>'",
        );
    };
    let path = request.uri().path();
    let allowed = match caller.role {
        Role::Admin => true,
        Role::ReadOnly => request.method() == Method::GET,
        Role::Designer => {
            let approving = ["/approve", "/reject", "/publish", "/roll-out", "/keep-variant"]
                .iter()
                .any(|a| path.ends_with(a));
            request.method() == Method::GET
                || (path.starts_with("/v1/studio/") && !path.starts_with("/v1/studio/brands") && !approving)
        }
        Role::Inbox => {
            let answering = [
                "/v1/conversations/",
                "/v1/proposals/",
                "/v1/channels/whatsapp/media",
                "/v1/quick-replies/",
                "/v1/mcp",
                "/v1/a2a",
            ];
            request.method() == Method::GET || answering.iter().any(|a| path.starts_with(a))
        }
        Role::Helpdesk => {
            let own = |all: &[&str]| all.iter().any(|a| path.starts_with(a));
            own(&["/v1/conversations", "/v1/proposals", "/v1/quick-replies"])
                || (request.method() == Method::GET && (path == "/v1/me" || own(&["/v1/employees"])))
        }
        Role::AiAgent => {
            path == "/v1/mcp" || path == "/v1/a2a" || (path == "/v1/me" && request.method() == Method::GET)
        }
        Role::Scoped => {
            let has = |p| caller.permissions.contains(&p);
            path == "/v1/me"
                || path == "/v1/mcp"
                || path == "/v1/a2a"
                || (request.method() == Method::GET && has(Permission::Read))
                || (request.method() != Method::GET && has(Permission::Execute) && writes_to_people(path))
        }
        Role::Ingest => {
            request.method() == Method::POST
                && (["/v1/events", "/v1/analytics/events"].contains(&path) || path.starts_with("/v1/sources/"))
                || (request.method() == Method::PUT
                    && (path == "/v1/products" || path.starts_with("/v1/customers/") && path.ends_with("/preferences")))
        }
    };
    if !allowed {
        return deny(StatusCode::FORBIDDEN, "this API key's role does not allow that");
    }
    match wanted_sandbox(&request) {
        Err(()) => return deny(StatusCode::BAD_REQUEST, "the sandbox id is not valid"),
        Ok(None) => {}
        Ok(Some(_)) if path.starts_with("/v1/sandboxes") => {
            return deny(
                StatusCode::BAD_REQUEST,
                "manage sandboxes without naming one in the header",
            )
        }
        Ok(Some(id)) => match sandbox::get(&pool, caller.tenant_id, id).await {
            Ok(s) => {
                caller.home = Some(caller.tenant_id);
                caller.tenant_id = s.id;
                caller.sandbox = Some(s);
            }
            Err(e) => return e.into_response(),
        },
    }
    // One conversation, whatever is done with it.
    let one = path
        .strip_prefix("/v1/conversations/")
        .and_then(|p| p.split('/').next()?.parse::<Uuid>().ok());
    if let (Some(party), Some(id)) = (caller.party(), one) {
        let other = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM conversations WHERE tenant_id=$1 AND id=$2 AND party<>$3)",
        )
        .bind(caller.tenant_id)
        .bind(id)
        .bind(party)
        .fetch_one(&pool)
        .await;
        match other {
            Ok(false) => {}
            Ok(true) => return deny(StatusCode::NOT_FOUND, "conversation not found"),
            Err(e) => return crate::Error::from(e).into_response(),
        }
    }
    let tenant = Tenant(caller.tenant_id);
    request.extensions_mut().insert(caller);
    let mut response = next.run(request).await;
    response.extensions_mut().insert(tenant);
    response
}

/// What `engagement.execute` is for. Anything new is not, until it is added.
fn writes_to_people(path: &str) -> bool {
    let running = |rest: &str| rest.ends_with("/trigger");
    [
        "/v1/campaigns",
        "/v1/conversations/",
        "/v1/executions/",
        "/v1/messages/resend",
        "/v1/channels/whatsapp/media",
    ]
    .iter()
    .any(|p| path.starts_with(p))
        || path == "/v1/events"
        || path.strip_prefix("/v1/journeys/").is_some_and(running)
}

fn deny(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

#[async_trait::async_trait]
impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Response> {
        parts
            .extensions
            .get::<Caller>()
            .cloned()
            .ok_or_else(|| deny(StatusCode::UNAUTHORIZED, "not authenticated"))
    }
}
