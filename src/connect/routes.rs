//! HTTP for other channels, employees, agents and usage. See docs/CONNECT.md.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use tower_http::cors::{Any, CorsLayer};
use uuid::Uuid;

use super::adapters::Heard;
use super::agents::{self, Agent, As, Question, Task, Which};
use super::channels::{self, Account};
use super::{a2a, people, usage};
use crate::api::{only_live, App};
use crate::auth::{Caller, Role};
use crate::{limits, push, Error, Result};

type Reply<T> = Result<Json<T>, Error>;

/// Messages a minute from one person on a page, and new visitors on one page.
const CHAT_PER_MINUTE: i32 = 20;
const VISITORS_PER_MINUTE: i32 = 120;
const CHAT_LONGEST: usize = 4000;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/v1/channels/accounts", get(accounts).post(add_account))
        .route(
            "/v1/channels/accounts/:id",
            get(account).put(change_account).delete(remove_account),
        )
        .route("/v1/channels/accounts/:id/check", post(check_account))
        .route("/v1/channels/accounts/:id/people/:person", put(link))
        .route("/v1/employees", get(employees))
        .route("/v1/employees/links", get(links))
        .route("/v1/employees/:id", put(save_employee).delete(erase_employee))
        .route("/v1/agents", get(list_agents))
        .route("/v1/agents/:key", get(agent).put(save_agent).delete(remove_agent))
        .route("/v1/agents/:key/check", post(check_agent))
        .route("/v1/agents/:key/ask", post(ask_agent))
        .route("/v1/agent-tasks", get(tasks))
        .route("/v1/agent-tasks/:id", get(task))
        .route("/v1/agent-tasks/:id/cancel", post(cancel))
        .route("/v1/usage", get(used))
        .route("/v1/a2a", post(agent2agent))
}

pub fn public() -> Router<App> {
    let chat = Router::new()
        .route("/v1/client/chat/:account", get(chat_messages).post(chat_say))
        .route("/v1/client/chat/:account/visitor", post(visitor))
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods([Method::GET, Method::POST])
                .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]),
        );
    Router::new()
        .route(
            "/v1/webhooks/channels/:account",
            get(verify).post(hook).layer(DefaultBodyLimit::max(1 << 20)),
        )
        .route("/.well-known/agent-card.json", get(card))
        .merge(chat)
}

fn key(h: &HeaderMap) -> String {
    h.get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .filter(|k| (1..=200).contains(&k.len()))
        .map_or_else(|| Uuid::new_v4().to_string(), String::from)
}

// ---- Channels ----

fn shown(a: Account) -> Value {
    let path = format!("/v1/webhooks/channels/{}", a.id);
    let mut v = json!(a);
    if a.channel != "web_chat" {
        v["webhook_path"] = json!(path);
    }
    v
}

async fn accounts(State(app): State<App>, c: Caller) -> Reply<Vec<Value>> {
    let all = channels::list(&app.pool, c.tenant_id).await?;
    Ok(Json(all.into_iter().map(shown).collect()))
}
async fn account(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Value> {
    Ok(Json(shown(channels::get(&app.pool, c.tenant_id, id).await?)))
}
async fn save(app: &App, c: &Caller, id: Option<Uuid>, b: channels::Save) -> Result<Value> {
    only_live(c)?;
    let a = channels::save(&app.pool, c.tenant_id, id, b, &c.name, Utc::now()).await?;
    // Tells at once whether the keys are right.
    Ok(shown(app.whatsapp(c.clock()).check_channel(c.tenant_id, a.id).await?))
}
async fn add_account(State(app): State<App>, c: Caller, Json(b): Json<channels::Save>) -> Result<Response> {
    Ok((StatusCode::CREATED, Json(save(&app, &c, None, b).await?)).into_response())
}
async fn change_account(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    Json(b): Json<channels::Save>,
) -> Reply<Value> {
    Ok(Json(save(&app, &c, Some(id), b).await?))
}
async fn remove_account(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<StatusCode> {
    channels::remove(&app.pool, c.tenant_id, id, &c.name, Utc::now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn check_account(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Value> {
    Ok(Json(shown(
        app.whatsapp(c.clock()).check_channel(c.tenant_id, id).await?,
    )))
}

fn refused() -> Response {
    let body = json!({"error": "unknown account, or the signature is not right"});
    (StatusCode::UNAUTHORIZED, Json(body)).into_response()
}
async fn hook(State(app): State<App>, Path(id): Path<Uuid>, headers: HeaderMap, body: Bytes) -> Result<Response> {
    let wa = app.whatsapp(Default::default());
    Ok(match wa.channel_hook(id, &headers, &body).await? {
        Some(answer) => Json(answer).into_response(),
        None => refused(),
    })
}
/// Meta asks once, when the address is entered in its dashboard.
async fn verify(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Result<Response> {
    use sha2::{Digest, Sha256};
    let expected = channels::verify_token(&app.pool, id).await?;
    let given = q.get("hub.verify_token").map(Sha256::digest);
    if expected.is_none()
        || expected.map(Sha256::digest) != given
        || q.get("hub.mode").map(String::as_str) != Some("subscribe")
    {
        return Ok(refused());
    }
    let plain = [
        (header::CONTENT_TYPE, "text/plain"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((plain, q.get("hub.challenge").cloned().unwrap_or_default()).into_response())
}

// ---- Chat on a page or in an app ----

/// A visitor nobody knows. The token names only the page and the visitor.
const VISITOR: &str = "visitor";

fn unauthorized() -> Response {
    let body = json!({"error": "the chat token is missing, invalid or expired"});
    (StatusCode::UNAUTHORIZED, Json(body)).into_response()
}

/// Who writes: a customer named by the tenant's own backend, or a visitor.
async fn chatter(app: &App, id: Uuid, h: &HeaderMap) -> Result<Option<(Account, String, Option<String>)>> {
    let Some(a) = channels::web_chat(&app.pool, id).await? else {
        return Ok(None);
    };
    if let Ok(t) = crate::api::client(app, h) {
        // Another tenant's customer is a stranger here.
        return Ok((t.tenant == a.tenant_id).then(|| (a, format!("customer:{}", t.customer), Some(t.customer))));
    }
    let token = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "))
        .unwrap_or_default();
    let secret = app.client_secret.as_deref().unwrap_or_default();
    let who = push::open(secret, VISITOR, token.trim()).filter(|_| !secret.is_empty() && a.config.anonymous);
    let visitor = who.and_then(|w| w.strip_prefix(&format!("{}.", a.id)).map(|v| format!("visitor:{v}")));
    Ok(visitor.map(|v| (a, v, None)))
}

async fn visitor(State(app): State<App>, Path(id): Path<Uuid>) -> Result<Response> {
    let a = channels::web_chat(&app.pool, id).await?.filter(|a| a.config.anonymous);
    let (Some(a), Some(secret)) = (a, app.client_secret.as_deref()) else {
        return Err(Error::NotFound("page"));
    };
    if let Some(wait) = limits::take(&app.pool, &format!("visitors:{id}"), VISITORS_PER_MINUTE, Utc::now()).await? {
        return Err(Error::TooMany(wait.num_seconds().max(1)));
    }
    let token = push::seal(secret, VISITOR, &format!("{}.{}", a.id, Uuid::new_v4().simple()));
    Ok(Json(json!({"token": token})).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Say {
    text: String,
    /// The page's own id for it, so that a repeated request is one message.
    id: String,
}
async fn chat_say(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(b): Json<Say>,
) -> Result<Response> {
    let Some((a, who, customer)) = chatter(&app, id, &headers).await? else {
        return Ok(unauthorized());
    };
    if b.text.trim().is_empty() || b.text.chars().count() > CHAT_LONGEST || !(8..=100).contains(&b.id.len()) {
        return Err(Error::Invalid(format!(
            "send text of 1 to {CHAT_LONGEST} characters, and an id of 8 to 100"
        )));
    }
    let now = Utc::now();
    if let Some(wait) = limits::take(&app.pool, &format!("chat:{id}:{who}"), CHAT_PER_MINUTE, now).await? {
        return Err(Error::TooMany(wait.num_seconds().max(1)));
    }
    let heard = Heard {
        // Theirs, so nobody can hit upon somebody else's.
        id: format!("{who}:{}", b.id),
        key: who.clone(),
        thread: json!({"person": who}),
        at: now,
        kind: "text".into(),
        body: b.text.trim().into(),
        ..Heard::default()
    };
    let (_, message) = app
        .whatsapp(Default::default())
        .heard(&a, heard, customer.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(json!({"message_id": message}))).into_response())
}

#[derive(Deserialize)]
struct After {
    /// The `next` of the last answer.
    #[serde(default)]
    after: i64,
}
async fn chat_messages(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Query(q): Query<After>,
) -> Result<Response> {
    let Some((a, who, _)) = chatter(&app, id, &headers).await? else {
        return Ok(unauthorized());
    };
    let (messages, next) = channels::chat(&app.pool, &a, &who, q.after).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"messages": messages, "next": next})),
    )
        .into_response())
}

// ---- Employees ----

fn may_see_staff(c: &Caller) -> Result<()> {
    match c.role {
        Role::Admin | Role::Helpdesk => Ok(()),
        _ => Err(Error::NotFound("page")),
    }
}
async fn employees(State(app): State<App>, c: Caller) -> Reply<Vec<people::Employee>> {
    may_see_staff(&c)?;
    Ok(Json(people::list(&app.pool, c.tenant_id).await?))
}
async fn links(State(app): State<App>, c: Caller) -> Reply<Vec<people::Linked>> {
    may_see_staff(&c)?;
    Ok(Json(people::links(&app.pool, c.tenant_id).await?))
}
async fn save_employee(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<String>,
    Json(b): Json<people::Save>,
) -> Reply<people::Employee> {
    Ok(Json(
        people::save(&app.pool, c.tenant_id, &id, &b, &c.name, Utc::now()).await?,
    ))
}
async fn erase_employee(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Result<StatusCode> {
    people::erase(&app.pool, c.tenant_id, &id, &c.name, Utc::now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Is {
    employee_id: Option<String>,
}
async fn link(
    State(app): State<App>,
    c: Caller,
    Path((id, person)): Path<(Uuid, String)>,
    Json(b): Json<Is>,
) -> Result<StatusCode> {
    let a = channels::get(&app.pool, c.tenant_id, id).await?;
    people::link(&app.pool, &a, &person, b.employee_id.as_deref(), &c.name, Utc::now()).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- Agents ----

async fn list_agents(State(app): State<App>, c: Caller) -> Reply<Vec<Agent>> {
    Ok(Json(agents::list(&app.pool, c.tenant_id).await?))
}
async fn agent(State(app): State<App>, c: Caller, Path(k): Path<String>) -> Reply<Agent> {
    Ok(Json(agents::get(&app.pool, c.tenant_id, &k).await?))
}
async fn save_agent(
    State(app): State<App>,
    c: Caller,
    Path(k): Path<String>,
    Json(b): Json<agents::Save>,
) -> Reply<Agent> {
    only_live(&c)?;
    agents::save(&app.pool, c.tenant_id, &k, b, &c.name, Utc::now()).await?;
    Ok(Json(app.whatsapp(c.clock()).check_agent(c.tenant_id, &k).await?))
}
async fn remove_agent(State(app): State<App>, c: Caller, Path(k): Path<String>) -> Result<StatusCode> {
    agents::remove(&app.pool, c.tenant_id, &k, &c.name, Utc::now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn check_agent(State(app): State<App>, c: Caller, Path(k): Path<String>) -> Reply<Agent> {
    Ok(Json(app.whatsapp(c.clock()).check_agent(c.tenant_id, &k).await?))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    question: String,
}
/// To try an agent out. The answer goes nowhere else.
async fn ask_agent(
    State(app): State<App>,
    c: Caller,
    Path(k): Path<String>,
    headers: HeaderMap,
    Json(b): Json<Ask>,
) -> Reply<Task> {
    only_live(&c)?;
    let q = Question {
        agent: &k,
        who: As::Staff(&c.name),
        text: b.question,
        input: json!({"from": "staff"}),
        conversation: None,
        parent: None,
        key: key(&headers),
    };
    let t = agents::ask(&app.pool, c.tenant_id, q, c.clock().now()).await?;
    let wa = app.whatsapp(c.clock());
    Ok(Json(
        wa.wait_for(c.tenant_id, t.id, None, Duration::from_secs(20)).await?,
    ))
}

/// They hold what people wrote, employees too.
fn may_see_tasks(c: &Caller) -> Result<()> {
    match c.role {
        Role::Admin => Ok(()),
        _ => Err(Error::NotFound("page")),
    }
}
async fn tasks(State(app): State<App>, c: Caller, Query(w): Query<Which>) -> Reply<Vec<Task>> {
    may_see_tasks(&c)?;
    Ok(Json(agents::tasks(&app.pool, c.tenant_id, &w).await?))
}
async fn task(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Task> {
    may_see_tasks(&c)?;
    Ok(Json(agents::task(&app.pool, c.tenant_id, id, None).await?))
}
async fn cancel(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Task> {
    Ok(Json(app.whatsapp(c.clock()).cancel_task(c.tenant_id, id, None).await?))
}
async fn used(State(app): State<App>, c: Caller) -> Reply<Value> {
    Ok(Json(usage::report(&app.pool, c.tenant_id, Utc::now()).await?))
}

async fn agent2agent(State(app): State<App>, c: Caller, headers: HeaderMap, Json(m): Json<Value>) -> Json<Value> {
    let may = |t: &Value| match t["annotations"]["readOnlyHint"] == true {
        true => c.may_look(),
        false => c.may_propose(),
    };
    let version = headers.get("a2a-version").and_then(|v| v.to_str().ok());
    Json(a2a::handle(&app.whatsapp(c.clock()), &app.journeys(&c), &may, version, &m).await)
}
async fn card(State(app): State<App>) -> Result<Json<Value>> {
    let base = app.tracking.as_ref().map(|t| t.base());
    base.map(|b| Json(a2a::card(b)))
        .ok_or_else(|| Error::Conflict("set PYOUTREACH_PUBLIC_URL, so that agents know the address".into()))
}
