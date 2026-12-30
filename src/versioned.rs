//! `/api/v1/engagement/`: the same routes, answering as
//! schemas/shared/response.v1.json. `/api/v1/engagement/campaigns/1` is
//! `/v1/campaigns/1`. Access is decided by the route itself, as ever.
//!
//! Only here: a limit per key, and `Idempotency-Key` on every POST.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use crate::auth::Tenant;

const PREFIX: &str = "/api/v1/engagement";
const MAX_BODY: usize = 16 * 1024 * 1024;
const MINUTE: Duration = Duration::from_secs(60);
/// A request that takes longer has died with its process.
const STALE_MINUTES: i32 = 10;

type Windows = HashMap<Vec<u8>, (Instant, u32)>;

#[derive(Clone)]
struct Api {
    inner: Router,
    pool: PgPool,
    per_minute: u32,
    calls: Arc<Mutex<Windows>>,
}

/// `inner`, and beside it the versioned API. `per_minute` 0 is no limit.
pub fn beside(inner: Router, pool: PgPool, per_minute: u32) -> Router {
    let api = Api {
        inner,
        pool,
        per_minute,
        calls: Arc::default(),
    };
    // Not a route: its path parameters would reach the route it asks.
    Router::new().fallback(either).with_state(api)
}

async fn either(State(api): State<Api>, request: Request) -> Response {
    let ours = request
        .uri()
        .path()
        .strip_prefix(PREFIX)
        .is_some_and(|rest| rest.starts_with('/'));
    if ours {
        return serve(api, request).await;
    }
    match api.inner.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

pub fn limit_from_env() -> u32 {
    std::env::var("PYOUTREACH_RATE_LIMIT_PER_MINUTE")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(1200)
}

struct Answer {
    status: StatusCode,
    body: Value,
    tenant: Option<Uuid>,
}

impl Answer {
    fn error(status: StatusCode, message: &str) -> Self {
        Answer {
            status,
            body: json!({"error": message}),
            tenant: None,
        }
    }
}

async fn serve(api: Api, request: Request) -> Response {
    let id = request
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| (1..=100).contains(&v.len()))
        .map_or_else(|| Uuid::new_v4().to_string(), str::to_string);
    let caller = Sha256::digest(
        request
            .headers()
            .get(header::AUTHORIZATION)
            .map_or(&b""[..], HeaderValue::as_bytes),
    )
    .to_vec();
    if !api.within_limit(&caller) {
        let refused = Answer::error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many requests: try again in a minute",
        );
        let mut response = enveloped(refused, &id);
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        return response;
    }
    let key = match key(request.method(), request.headers()) {
        Ok(key) => key,
        Err(message) => return enveloped(Answer::error(StatusCode::BAD_REQUEST, message), &id),
    };
    let Some(key) = key else {
        return match api.ask(request, &id).await {
            Ok(answer) => enveloped(answer, &id),
            Err(other) => *other,
        };
    };
    match api.once(request, &id, &caller, &key).await {
        Ok(response) => response,
        Err(e) => {
            tracing::error!("could not look up an Idempotency-Key: {e}");
            let unknown = Answer::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "not run, because it could not be told whether it ran before",
            );
            enveloped(unknown, &id)
        }
    }
}

fn key(method: &Method, headers: &HeaderMap) -> Result<Option<String>, &'static str> {
    if method != Method::POST {
        return Ok(None);
    }
    match headers.get("idempotency-key").map(HeaderValue::to_str) {
        None => Ok(None),
        Some(Ok(key)) if (1..=200).contains(&key.len()) => Ok(Some(key.to_string())),
        Some(_) => Err("Idempotency-Key has 1 to 200 characters"),
    }
}

impl Api {
    fn within_limit(&self, caller: &[u8]) -> bool {
        if self.per_minute == 0 {
            return true;
        }
        let mut calls = self.calls.lock().expect("not poisoned");
        if calls.len() > 10_000 {
            calls.retain(|_, (since, _)| since.elapsed() < MINUTE);
        }
        let window = calls.entry(caller.to_vec()).or_insert((Instant::now(), 0));
        if window.0.elapsed() >= MINUTE {
            *window = (Instant::now(), 0);
        }
        window.1 += 1;
        window.1 <= self.per_minute
    }

    /// Asks the route itself. `Err` is an answer that is no JSON, as it is.
    async fn ask(&self, mut request: Request, id: &str) -> Result<Answer, Box<Response>> {
        let rest = request
            .uri()
            .path_and_query()
            .map_or("", |p| p.as_str())
            .strip_prefix(PREFIX)
            .unwrap_or_default();
        let path = match rest.strip_prefix("/messages") {
            Some(more) if more.is_empty() || more.starts_with('?') => format!("/v1/message-outcomes{more}"),
            _ => format!("/v1{rest}"),
        };
        // Signed by others, or opened from a message: not for an API key.
        let bad = || Answer::error(StatusCode::NOT_FOUND, "no such address");
        if [
            "/webhooks/",
            "/hooks/",
            "/t/",
            "/client/",
            "/dsr/",
            "/mcp",
            "/connect/",
            "/conversations/live",
        ]
        .iter()
        .any(|p| rest.starts_with(p))
        {
            return Ok(bad());
        }
        let Ok(uri) = path.parse::<Uri>() else {
            return Ok(bad());
        };
        *request.uri_mut() = uri;
        if let Ok(value) = HeaderValue::from_str(id) {
            request.headers_mut().insert("x-request-id", value);
        }
        let response = match self.inner.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let (parts, body) = response.into_parts();
        let is_json = parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json"));
        if parts.status.is_success() && !is_json && parts.headers.contains_key(header::CONTENT_TYPE) {
            return Err(Box::new(Response::from_parts(parts, body)));
        }
        let bytes = to_bytes(body, MAX_BODY).await.unwrap_or_default();
        let body = if is_json {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        } else {
            // What axum says about a body it could not read.
            json!({"error": String::from_utf8_lossy(&bytes)})
        };
        Ok(Answer {
            status: parts.status,
            body: if bytes.is_empty() { Value::Null } else { body },
            tenant: parts.extensions.get::<Tenant>().map(|t| t.0),
        })
    }

    /// The same key again gives the first answer, and runs nothing.
    async fn once(&self, request: Request, id: &str, caller: &[u8], key: &str) -> Result<Response, sqlx::Error> {
        let (parts, body) = request.into_parts();
        let body: Bytes = match to_bytes(body, MAX_BODY).await {
            Ok(body) => body,
            Err(_) => {
                let refused = Answer::error(StatusCode::PAYLOAD_TOO_LARGE, "the body is too large");
                return Ok(enveloped(refused, id));
            }
        };
        let mut asked = Sha256::new();
        asked.update(parts.uri.to_string());
        asked.update([0]);
        asked.update(parts.headers.get("x-sandbox").map_or(&b""[..], HeaderValue::as_bytes));
        asked.update([0]);
        asked.update(&body);
        let asked = asked.finalize().to_vec();

        sqlx::query("DELETE FROM api_requests WHERE created_at < now() - interval '1 day' OR (status IS NULL AND created_at < now() - make_interval(mins => $1))")
            .bind(STALE_MINUTES)
            .execute(&self.pool)
            .await?;
        let ours = sqlx::query(
            "INSERT INTO api_requests (caller, request_key, asked) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(caller)
        .bind(key)
        .bind(&asked)
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1;
        if !ours {
            let before: Option<(Vec<u8>, Option<i32>, Option<Value>)> =
                sqlx::query_as("SELECT asked, status, answer FROM api_requests WHERE caller = $1 AND request_key = $2")
                    .bind(caller)
                    .bind(key)
                    .fetch_optional(&self.pool)
                    .await?;
            let conflict = |m: &str| Ok(enveloped(Answer::error(StatusCode::CONFLICT, m), id));
            return match before {
                Some((same, Some(status), Some(answer))) if same == asked => {
                    let status = u16::try_from(status)
                        .ok()
                        .and_then(|s| StatusCode::from_u16(s).ok())
                        .unwrap_or(StatusCode::OK);
                    Ok((status, Json(answer)).into_response())
                }
                Some((other, ..)) if other != asked => conflict("this Idempotency-Key was used for another request"),
                _ => conflict("the first request with this Idempotency-Key is still running"),
            };
        }
        let answer = self.ask(Request::from_parts(parts, Body::from(body)), id).await;
        let (status, envelope) = match answer {
            // Worth another try, so not remembered.
            Ok(a) if a.status.is_server_error() || a.status == StatusCode::TOO_MANY_REQUESTS => {
                self.forget(caller, key).await?;
                return Ok(enveloped(a, id));
            }
            Ok(a) => (a.status, envelope(a, id)),
            Err(other) => {
                self.forget(caller, key).await?;
                return Ok(*other);
            }
        };
        // It did happen, whatever becomes of this note about it.
        let noted =
            sqlx::query("UPDATE api_requests SET status = $3, answer = $4 WHERE caller = $1 AND request_key = $2")
                .bind(caller)
                .bind(key)
                .bind(i32::from(status.as_u16()))
                .bind(&envelope)
                .execute(&self.pool)
                .await;
        if let Err(e) = noted {
            tracing::error!("could not keep the answer to an Idempotency-Key: {e}");
        }
        Ok((shown(status), Json(envelope)).into_response())
    }

    async fn forget(&self, caller: &[u8], key: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM api_requests WHERE caller = $1 AND request_key = $2")
            .bind(caller)
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// An envelope is a body, which 204 may not have.
fn shown(status: StatusCode) -> StatusCode {
    if status == StatusCode::NO_CONTENT {
        StatusCode::OK
    } else {
        status
    }
}

fn enveloped(answer: Answer, id: &str) -> Response {
    let status = shown(answer.status);
    (status, Json(envelope(answer, id))).into_response()
}

fn envelope(answer: Answer, id: &str) -> Value {
    let meta = json!({"request_id": id, "tenant_id": answer.tenant, "api_version": "v1"});
    if answer.status.is_success() {
        return json!({"success": true, "data": answer.body, "meta": meta, "error": null});
    }
    let mut body = answer.body;
    let message = match body.get("error") {
        Some(Value::String(m)) if !m.is_empty() => m.clone(),
        _ => answer.status.to_string(),
    };
    let code = code(answer.status, &message);
    let details = body.as_object_mut().and_then(|rest| {
        rest.remove("error");
        (!rest.is_empty()).then(|| json!(rest))
    });
    json!({"success": false, "data": null, "meta": meta,
           "error": {"code": code, "message": message, "details": details}})
}

fn code(status: StatusCode, message: &str) -> &'static str {
    match status.as_u16() {
        401 => "AUTHENTICATION_REQUIRED",
        403 if message.contains("tenant") => "TENANT_ACCESS_DENIED",
        403 => "PERMISSION_DENIED",
        404 | 405 | 410 => "RESOURCE_NOT_FOUND",
        409 if message.contains("Idempotency-Key") => "IDEMPOTENCY_CONFLICT",
        409 => "CONFLICT",
        429 => "RATE_LIMIT_EXCEEDED",
        502..=504 => "DEPENDENCY_UNAVAILABLE",
        400..=499 => "VALIDATION_FAILED",
        _ => "INTERNAL_ERROR",
    }
}
