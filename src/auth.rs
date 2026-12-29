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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Admin,
    /// Data pipelines: may only send events and audience changes.
    Ingest,
    ReadOnly,
    /// People who answer customers: reads everything, and answers, assigns and
    /// closes conversations and decides on agents' drafts.
    Inbox,
    /// Software agents: may only use `/v1/mcp`, where nothing sends.
    AiAgent,
    /// Reads everything and edits email in the studio, but cannot approve,
    /// publish, or change brands.
    Designer,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caller {
    pub name: String,
    pub tenant_id: Uuid,
    pub role: Role,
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
}

/// Keys are held and looked up by SHA-256, so a lookup's timing says nothing
/// useful about the key.
#[derive(Clone)]
pub struct Keys(HashMap<[u8; 32], Caller>);

impl Keys {
    /// `{"<key>": {"name": "...", "tenant_id": "...", "role": "admin|ingest|read_only|designer|inbox|ai_agent"}}`
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let keys: HashMap<String, Caller> = serde_json::from_str(raw)?;
        anyhow::ensure!(!keys.is_empty(), "no API keys are configured");
        anyhow::ensure!(
            keys.keys().all(|k| k.len() >= 16),
            "API keys must be at least 16 characters"
        );
        Ok(Keys(keys.into_iter().map(|(k, v)| (digest(&k), v)).collect()))
    }

    /// Names of those who can answer this tenant's conversations.
    pub fn team(&self, tenant: Uuid) -> Vec<String> {
        let people = self
            .0
            .values()
            .filter(|c| c.tenant_id == tenant && matches!(c.role, Role::Admin | Role::Inbox));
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
                "/v1/mcp",
            ];
            request.method() == Method::GET || answering.iter().any(|a| path.starts_with(a))
        }
        Role::AiAgent => path == "/v1/mcp" || (path == "/v1/me" && request.method() == Method::GET),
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
    request.extensions_mut().insert(caller);
    next.run(request).await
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
