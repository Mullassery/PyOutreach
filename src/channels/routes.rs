//! HTTP for channels, conversations, campaigns and agents. See docs/API.md.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::campaigns::{self, Campaign, NewCampaign};
use super::conversations::{self, Change, Conversation, Entry, Search};
use super::inbound::{self, Received};
use super::proposals::{self, Approve, Proposal, Which};
use super::replies::NewReply;
use super::wa_templates::{self, Binding, Try};
use super::{accounts, assist, mcp, WhatsApp};
use crate::api::{only_live, App};
use crate::auth::Caller;
use crate::{Error, Result};

type Reply<T> = Result<Json<T>, Error>;

/// Files are held in memory while they pass through.
const MAX_UPLOAD: usize = 100 << 20;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/v1/me", get(me))
        .route(
            "/v1/channels/whatsapp",
            get(account).put(save_account).delete(remove_account),
        )
        .route("/v1/channels/whatsapp/check", post(check_account))
        .route("/v1/channels/whatsapp/templates", get(list_templates))
        .route("/v1/channels/whatsapp/templates/sync", post(sync_templates))
        .route("/v1/channels/whatsapp/templates/preview", post(preview_template))
        .route("/v1/channels/whatsapp/templates/:key", put(bind_template))
        .route("/v1/channels/whatsapp/events", get(events))
        .route("/v1/channels/whatsapp/events/retry", post(retry_events))
        .route(
            "/v1/channels/whatsapp/media",
            post(upload).layer(DefaultBodyLimit::max(MAX_UPLOAD)),
        )
        .route("/v1/conversations", get(list))
        .route("/v1/conversations/:id", get(one).patch(change))
        .route("/v1/conversations/:id/messages", get(messages).post(reply))
        .route("/v1/conversations/:id/messages/:message/file", get(file))
        .route("/v1/conversations/:id/notes", post(note))
        .route("/v1/conversations/:id/read", post(read))
        .route("/v1/conversations/:id/assist", post(help))
        .route("/v1/proposals", get(list_proposals))
        .route("/v1/proposals/:id/approve", post(approve))
        .route("/v1/proposals/:id/reject", post(reject))
        .route("/v1/campaigns", get(list_campaigns).post(create_campaign))
        .route("/v1/campaigns/check", post(check_campaign))
        .route("/v1/campaigns/:id", get(campaign))
        .route("/v1/campaigns/:id/pause", post(pause))
        .route("/v1/campaigns/:id/resume", post(resume))
        .route("/v1/campaigns/:id/cancel", post(cancel))
        .route("/v1/mcp", post(agent))
}

/// Checked by signature, not by key.
pub fn public() -> Router<App> {
    Router::new().route(
        "/v1/webhooks/whatsapp/:tenant",
        get(verify).post(webhook).layer(DefaultBodyLimit::max(4 << 20)),
    )
}

fn engine(app: &App, c: &Caller) -> WhatsApp {
    app.whatsapp(c.clock())
}

fn request_key(h: &HeaderMap) -> Result<Option<String>> {
    match h.get("idempotency-key") {
        None => Ok(None),
        Some(v) => match v.to_str() {
            Ok(s) => Ok(Some(s.trim().to_string())),
            Err(_) => Err(Error::Invalid("Idempotency-Key is not readable".into())),
        },
    }
}

/// Who this key is, and who else conversations can be given to.
async fn me(State(app): State<App>, c: Caller) -> Reply<Value> {
    Ok(Json(
        json!({"name": c.name, "role": c.role, "tenant_id": c.home_tenant(), "team": app.keys.team(c.home_tenant())}),
    ))
}

// ---- The number ----

async fn account(State(app): State<App>, c: Caller) -> Reply<Value> {
    let account = accounts::get(&app.pool, c.tenant_id).await?;
    let missing: Vec<String> = account
        .iter()
        .flat_map(|a| [a.token(), a.app_secret(), a.verify_token()])
        .filter_map(Result::err)
        .collect();
    let mut out = json!({"account": account, "problems": missing, "webhook_path": format!("/v1/webhooks/whatsapp/{}", c.tenant_id)});
    if out["account"].is_object() {
        out["events"] = inbound::counts(&app.pool, c.tenant_id, c.clock().now()).await?;
    }
    Ok(Json(out))
}
async fn save_account(State(app): State<App>, c: Caller, Json(b): Json<accounts::Save>) -> Reply<accounts::Account> {
    only_live(&c)?;
    accounts::save(&app.pool, c.tenant_id, &b, &c.name, Utc::now()).await?;
    // Tells at once whether the token and the number are right.
    let wa = engine(&app, &c);
    Ok(Json(
        accounts::check(&app.pool, &*wa.provider, c.tenant_id, Utc::now()).await?,
    ))
}
async fn remove_account(State(app): State<App>, c: Caller) -> Result<StatusCode> {
    accounts::remove(&app.pool, c.tenant_id, &c.name, Utc::now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn check_account(State(app): State<App>, c: Caller) -> Reply<accounts::Account> {
    let wa = engine(&app, &c);
    Ok(Json(
        accounts::check(&app.pool, &*wa.provider, c.tenant_id, Utc::now()).await?,
    ))
}

// ---- Templates ----

/// Each with the places that need a value, or why it cannot be used here.
async fn list_templates(State(app): State<App>, c: Caller) -> Reply<Vec<Value>> {
    let describe = |t: &wa_templates::MetaTemplate| {
        let mut out = json!(t);
        out["body"] = json!(t.body());
        match t.slots() {
            Ok(slots) => out["slots"] = json!(slots),
            Err(why) => out["unsupported"] = json!(why),
        }
        out
    };
    let all = wa_templates::list(&app.pool, c.tenant_id).await?;
    Ok(Json(all.iter().map(describe).collect()))
}
async fn sync_templates(State(app): State<App>, c: Caller) -> Reply<Value> {
    let wa = engine(&app, &c);
    let n = wa_templates::sync(&app.pool, &*wa.provider, c.tenant_id, Utc::now()).await?;
    Ok(Json(json!({"templates": n})))
}
async fn preview_template(State(app): State<App>, c: Caller, Json(b): Json<Try>) -> Reply<crate::templates::Rendered> {
    Ok(Json(wa_templates::preview(&app.pool, c.tenant_id, &b).await?))
}
async fn bind_template(
    State(app): State<App>,
    c: Caller,
    Path(key): Path<String>,
    Json(b): Json<Binding>,
) -> Reply<crate::templates::Template> {
    Ok(Json(
        wa_templates::save(&app.pool, c.tenant_id, &key, &b, &c.name, c.clock().now()).await?,
    ))
}

// ---- Webhook items ----

#[derive(Deserialize)]
struct EventList {
    status: Option<String>,
    limit: Option<i64>,
}
async fn events(State(app): State<App>, c: Caller, Query(q): Query<EventList>) -> Reply<Vec<inbound::Logged>> {
    Ok(Json(
        inbound::log(&app.pool, c.tenant_id, q.status.as_deref(), q.limit.unwrap_or(50)).await?,
    ))
}
async fn retry_events(State(app): State<App>, c: Caller) -> Reply<Value> {
    let n = inbound::retry(&app.pool, c.tenant_id, &c.name, c.clock().now()).await?;
    Ok(Json(json!({"queued": n})))
}

#[derive(Deserialize)]
struct Hub {
    #[serde(rename = "hub.mode")]
    mode: Option<String>,
    #[serde(rename = "hub.verify_token")]
    token: Option<String>,
    #[serde(rename = "hub.challenge")]
    challenge: Option<String>,
}
/// Meta asks once, when the webhook is set up.
async fn verify(State(app): State<App>, Path(tenant): Path<Uuid>, Query(q): Query<Hub>) -> Result<Response> {
    use sha2::{Digest, Sha256};
    let expected = accounts::get(&app.pool, tenant)
        .await?
        .and_then(|a| a.verify_token().ok());
    let given = q.token.unwrap_or_default();
    let right = expected.is_some_and(|e| Sha256::digest(e) == Sha256::digest(given));
    if q.mode.as_deref() != Some("subscribe") || !right {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let plain = [
        (header::CONTENT_TYPE, "text/plain"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((plain, q.challenge.unwrap_or_default()).into_response())
}
async fn webhook(
    State(app): State<App>,
    Path(tenant): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    let refused = || {
        let body = json!({"error": "unknown tenant, or the signature is not right"});
        (StatusCode::UNAUTHORIZED, Json(body)).into_response()
    };
    match app.whatsapp(Default::default()).receive(tenant, &headers, &body).await {
        Ok(Received::Stored(n)) => Ok(Json(json!({"stored": n})).into_response()),
        // The same answer, so nobody learns which tenants exist.
        Ok(Received::Refused) | Err(Error::NotFound(_)) => Ok(refused()),
        Err(e) => Err(e),
    }
}

// ---- Conversations ----

async fn list(State(app): State<App>, c: Caller, Query(q): Query<Search>) -> Reply<Vec<Conversation>> {
    Ok(Json(conversations::list(&app.pool, c.tenant_id, &q).await?))
}
async fn one(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Conversation> {
    Ok(Json(conversations::get(&app.pool, c.tenant_id, id).await?))
}
async fn change(State(app): State<App>, c: Caller, Path(id): Path<Uuid>, Json(b): Json<Change>) -> Reply<Conversation> {
    if let Some(Some(name)) = &b.assigned_to {
        if !app.keys.team(c.home_tenant()).contains(name) {
            return Err(Error::Invalid(format!(
                "there is no key called '{name}' that can answer conversations"
            )));
        }
    }
    Ok(Json(
        conversations::change(&app.pool, c.tenant_id, id, &b, &c.name, c.clock().now()).await?,
    ))
}

#[derive(Deserialize)]
struct Page {
    /// The oldest message already seen.
    before: Option<Uuid>,
    limit: Option<i64>,
}
async fn messages(State(app): State<App>, c: Caller, Path(id): Path<Uuid>, Query(q): Query<Page>) -> Reply<Vec<Entry>> {
    conversations::get(&app.pool, c.tenant_id, id).await?;
    Ok(Json(
        conversations::messages(&app.pool, c.tenant_id, id, q.before, q.limit.unwrap_or(50)).await?,
    ))
}
async fn reply(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(b): Json<NewReply>,
) -> Result<Response> {
    only_live(&c)?;
    let key = request_key(&headers)?;
    let e = engine(&app, &c)
        .reply(c.tenant_id, id, &b, key.as_deref(), &c.name)
        .await?;
    Ok((StatusCode::ACCEPTED, Json(e)).into_response())
}

#[derive(Deserialize)]
struct Note {
    body: String,
}
async fn note(State(app): State<App>, c: Caller, Path(id): Path<Uuid>, Json(b): Json<Note>) -> Reply<Entry> {
    Ok(Json(
        conversations::note(&app.pool, c.tenant_id, id, &b.body, &c.name, c.clock().now()).await?,
    ))
}
async fn read(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<StatusCode> {
    engine(&app, &c).mark_read(c.tenant_id, id).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn help(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<assist::Help> {
    only_live(&c)?;
    Ok(Json(engine(&app, &c).assist(c.tenant_id, id).await?))
}

fn plain_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || ".-_ ".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(100)
        .collect();
    if name.trim().is_empty() {
        "file".into()
    } else {
        name
    }
}

/// A stranger chose this file, so the browser may only save it, or show it as
/// an image.
async fn file(State(app): State<App>, c: Caller, Path((id, message)): Path<(Uuid, Uuid)>) -> Result<Response> {
    let (media, name) = engine(&app, &c).file(c.tenant_id, id, message).await?;
    let shown = [
        "image/jpeg",
        "image/png",
        "image/webp",
        "audio/ogg",
        "audio/mpeg",
        "video/mp4",
    ];
    let mime = media.mime.split(';').next().unwrap_or_default().trim();
    let mime = shown
        .iter()
        .find(|m| **m == mime)
        .copied()
        .unwrap_or("application/octet-stream");
    let headers = [
        (header::CONTENT_TYPE, mime.to_string()),
        (
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", plain_name(&name)),
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        (header::CACHE_CONTROL, "private, no-store".into()),
    ];
    Ok((headers, media.bytes).into_response())
}

#[derive(Deserialize)]
struct Upload {
    #[serde(default)]
    filename: String,
}
async fn upload(
    State(app): State<App>,
    c: Caller,
    Query(q): Query<Upload>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply<Value> {
    only_live(&c)?;
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream");
    Ok(Json(
        engine(&app, &c)
            .upload(c.tenant_id, mime, &plain_name(&q.filename), body)
            .await?,
    ))
}

// ---- Proposals ----

async fn list_proposals(State(app): State<App>, c: Caller, Query(q): Query<Which>) -> Reply<Vec<Proposal>> {
    Ok(Json(proposals::list(&app.pool, c.tenant_id, &q).await?))
}
async fn approve(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    body: Option<Json<Approve>>,
) -> Reply<Proposal> {
    only_live(&c)?;
    let how = body.map(|b| b.0).unwrap_or_default();
    Ok(Json(
        engine(&app, &c)
            .decide(&app.journeys(&c), c.role, id, Some(&how))
            .await?,
    ))
}
async fn reject(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Proposal> {
    Ok(Json(
        engine(&app, &c).decide(&app.journeys(&c), c.role, id, None).await?,
    ))
}

// ---- Campaigns ----

async fn list_campaigns(State(app): State<App>, c: Caller) -> Reply<Vec<Campaign>> {
    Ok(Json(campaigns::list(&app.pool, c.tenant_id).await?))
}
async fn create_campaign(
    State(app): State<App>,
    c: Caller,
    headers: HeaderMap,
    Json(b): Json<NewCampaign>,
) -> Result<Response> {
    only_live(&c)?;
    let key = request_key(&headers)?;
    let made = campaigns::create(&app.journeys(&c), &b, key.as_deref()).await?;
    Ok((StatusCode::CREATED, Json(made)).into_response())
}
async fn check_campaign(State(app): State<App>, c: Caller, Json(b): Json<NewCampaign>) -> Reply<Value> {
    Ok(Json(campaigns::check(&app.journeys(&c), &b).await?))
}
async fn campaign(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Value> {
    let found = campaigns::get(&app.pool, c.tenant_id, id).await?;
    let results = campaigns::results(&app.pool, c.tenant_id, found.journey_id).await?;
    let mut out = json!(found);
    out["results"] = json!(results);
    Ok(Json(out))
}
async fn pause(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Campaign> {
    Ok(Json(
        campaigns::pause(&app.pool, c.tenant_id, id, true, &c.name, c.clock().now()).await?,
    ))
}
async fn resume(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Campaign> {
    Ok(Json(
        campaigns::pause(&app.pool, c.tenant_id, id, false, &c.name, c.clock().now()).await?,
    ))
}
async fn cancel(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Campaign> {
    Ok(Json(
        campaigns::cancel(&app.pool, c.tenant_id, id, &c.name, c.clock().now()).await?,
    ))
}

// ---- Agents ----

async fn agent(State(app): State<App>, c: Caller, Json(message): Json<Value>) -> Response {
    match mcp::handle(&engine(&app, &c), &app.journeys(&c), &message).await {
        Some(answer) => Json(answer).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}
