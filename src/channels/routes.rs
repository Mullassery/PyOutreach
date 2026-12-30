//! HTTP for channels, conversations, campaigns and agents. See docs/API.md.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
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
use super::signup::{self, Chosen, Link, NewLink, Platform};
use super::wa_templates::{self, Binding, Draft, MetaTemplate, Try};
use super::{accounts, assist, mcp, quick, Import, Media, WhatsApp};
use crate::api::{only_live, App};
use crate::auth::Caller;
use crate::{Error, Result};

type Reply<T> = Result<Json<T>, Error>;

/// Files are held in memory while they pass through.
const MAX_UPLOAD: usize = 100 << 20;
const MAX_SAMPLE: usize = 16 << 20;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/v1/me", get(me))
        .route(
            "/v1/channels/whatsapp",
            get(account).put(save_account).delete(remove_account),
        )
        .route("/v1/channels/whatsapp/check", post(check_account))
        .route("/v1/channels/whatsapp/signup", post(signup_link))
        .route("/v1/channels/whatsapp/numbers", get(numbers).post(add_number))
        .route("/v1/channels/whatsapp/numbers/:number", delete(remove_number))
        .route("/v1/channels/whatsapp/numbers/:number/main", post(main_number))
        .route("/v1/channels/whatsapp/profile", get(profile).put(set_profile))
        .route("/v1/channels/whatsapp/import", post(import))
        .route(
            "/v1/channels/whatsapp/templates",
            get(list_templates).post(create_template),
        )
        .route(
            "/v1/channels/whatsapp/templates/sample",
            post(sample).layer(DefaultBodyLimit::max(MAX_SAMPLE)),
        )
        .route("/v1/channels/whatsapp/templates/sync", post(sync_templates))
        .route("/v1/channels/whatsapp/templates/preview", post(preview_template))
        .route(
            "/v1/channels/whatsapp/templates/:key",
            put(bind_template).delete(delete_template),
        )
        .route(
            "/v1/channels/whatsapp/templates/:key/:language",
            put(change_template).delete(delete_language),
        )
        .route("/v1/channels/whatsapp/events", get(events))
        .route("/v1/channels/whatsapp/events/retry", post(retry_events))
        .route(
            "/v1/channels/whatsapp/media",
            post(upload).layer(DefaultBodyLimit::max(MAX_UPLOAD)),
        )
        .route("/v1/conversations", get(list))
        .route("/v1/conversations/live", get(live))
        .route("/v1/quick-replies", get(quick_replies))
        .route("/v1/quick-replies/:name", put(save_quick).delete(delete_quick))
        .route("/v1/conversations/:id", get(one).patch(change))
        .route("/v1/conversations/:id/messages/:message", delete(cancel_reply))
        .route("/v1/conversations/:id/messages", get(messages).post(reply))
        .route("/v1/conversations/:id/messages/:message/file", get(file))
        .route("/v1/conversations/:id/notes", post(note))
        .route("/v1/conversations/:id/read", post(read))
        .route("/v1/conversations/:id/handover", post(hand_over))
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
    Router::new()
        .route("/v1/connect/whatsapp/:token", get(connect_page).post(connected))
        .route(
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
        json!({"name": c.name, "role": c.role, "permissions": c.permissions, "tenant_id": c.home_tenant(), "team": app.keys.team(c.home_tenant())}),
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
    let more = accounts::all(&app.pool, c.tenant_id).await?.len().saturating_sub(1);
    let mut out = json!({"account": account, "problems": missing, "other_numbers": more, "webhook_path": format!("/v1/webhooks/whatsapp/{}", c.tenant_id)});
    if out["account"].is_object() {
        out["events"] = inbound::counts(&app.pool, c.tenant_id, c.clock().now()).await?;
    }
    Ok(Json(out))
}
async fn save_account(State(app): State<App>, c: Caller, Json(b): Json<accounts::Save>) -> Reply<accounts::Account> {
    only_live(&c)?;
    save_number(&app, &c, &b, accounts::Place::Main).await
}
async fn save_number(app: &App, c: &Caller, b: &accounts::Save, place: accounts::Place) -> Reply<accounts::Account> {
    accounts::save(&app.pool, c.tenant_id, b, place, &c.name, Utc::now()).await?;
    // Tells at once whether the token and the number are right.
    let provider = &*app.whatsapp;
    let number = Some(b.phone_number_id.as_str());
    Ok(Json(
        accounts::check(&app.pool, provider, c.tenant_id, number, Utc::now()).await?,
    ))
}

/// Which number, by its id at Meta. The main one, if left out.
#[derive(Default, Deserialize)]
struct Number {
    number: Option<String>,
}
#[derive(Deserialize)]
struct Leave {
    /// Meta is told too: reports stop, and with `number` the number is signed
    /// off, so that it can be used elsewhere.
    #[serde(default)]
    at_meta: Option<LeaveWhat>,
}
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LeaveWhat {
    Reports,
    Number,
}
/// Meta first: with the settings gone, nobody could tell it any more.
async fn leave(app: &App, account: &accounts::Account, what: Option<LeaveWhat>, last: bool) -> Result<()> {
    let Some(what) = what else { return Ok(()) };
    if !last && what == LeaveWhat::Reports {
        return Err(Error::Invalid(
            "reports are for the whole business account: they can only be stopped with its last number".into(),
        ));
    }
    match app.whatsapp.leave(account, what == LeaveWhat::Number, last).await {
        Ok(()) => Ok(()),
        Err(f) => Err(Error::Conflict(format!(
            "Meta did not let it go: {f}. Nothing was removed; leave out at_meta to remove it only here"
        ))),
    }
}
async fn remove_account(State(app): State<App>, c: Caller, Query(q): Query<Leave>) -> Result<StatusCode> {
    let all = accounts::all(&app.pool, c.tenant_id).await?;
    for (i, a) in all.iter().rev().enumerate() {
        let last = i + 1 == all.len();
        if last || q.at_meta == Some(LeaveWhat::Number) {
            leave(&app, a, q.at_meta, last).await?;
        }
    }
    accounts::remove(&app.pool, c.tenant_id, &c.name, Utc::now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn check_account(State(app): State<App>, c: Caller, Query(q): Query<Number>) -> Reply<accounts::Account> {
    let provider = &*app.whatsapp;
    Ok(Json(
        accounts::check(&app.pool, provider, c.tenant_id, q.number.as_deref(), Utc::now()).await?,
    ))
}
fn our_address(app: &App) -> Result<&str> {
    let t = app.tracking.as_ref();
    t.map(|t| t.base()).ok_or_else(|| {
        Error::Conflict("connecting on a page needs PYOUTREACH_PUBLIC_URL, an address Meta can reach".into())
    })
}
async fn signup_link(State(app): State<App>, c: Caller, Json(b): Json<NewLink>) -> Result<Response> {
    only_live(&c)?;
    let link: Link = signup::link(&app.pool, our_address(&app)?, c.tenant_id, &b, &c.name, Utc::now()).await?;
    Ok((StatusCode::CREATED, Json(link)).into_response())
}
async fn connect_page(State(app): State<App>, Path(token): Path<String>) -> Result<Response> {
    let (html, nonce) = signup::page(&app.pool, &app.whatsapp.version(), &token, Utc::now()).await?;
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}' https://connect.facebook.net; style-src 'nonce-{nonce}'; connect-src 'self' https://*.facebook.com; \
         frame-src https://*.facebook.com; img-src https://*.facebook.com; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    );
    let headers = [
        (header::CONTENT_TYPE, "text/html; charset=utf-8".to_string()),
        (header::CONTENT_SECURITY_POLICY, csp),
        (header::CACHE_CONTROL, "no-store".into()),
        (header::REFERRER_POLICY, "no-referrer".into()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
    ];
    Ok((headers, html).into_response())
}
/// The link in the address is the permission; it works once.
async fn connected(State(app): State<App>, Path(token): Path<String>, Json(b): Json<Chosen>) -> Reply<Value> {
    let base = our_address(&app)?;
    Ok(Json(
        signup::finish(&app.pool, &*app.whatsapp, base, &token, &b, Utc::now()).await?,
    ))
}
async fn numbers(State(app): State<App>, c: Caller) -> Reply<Vec<accounts::Account>> {
    Ok(Json(accounts::all(&app.pool, c.tenant_id).await?))
}
async fn add_number(State(app): State<App>, c: Caller, Json(b): Json<accounts::Save>) -> Reply<accounts::Account> {
    only_live(&c)?;
    save_number(&app, &c, &b, accounts::Place::Another).await
}
async fn remove_number(
    State(app): State<App>,
    c: Caller,
    Path(number): Path<String>,
    Query(q): Query<Leave>,
) -> Result<StatusCode> {
    let account = accounts::at(&app.pool, c.tenant_id, Some(&number))
        .await?
        .ok_or(Error::NotFound("number"))?;
    if !account.main {
        leave(&app, &account, q.at_meta, false).await?;
    }
    accounts::remove_one(&app.pool, c.tenant_id, &number, &c.name, Utc::now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn main_number(State(app): State<App>, c: Caller, Path(number): Path<String>) -> Reply<accounts::Account> {
    Ok(Json(
        accounts::make_main(&app.pool, c.tenant_id, &number, &c.name, Utc::now()).await?,
    ))
}
async fn profile(State(app): State<App>, c: Caller, Query(q): Query<Number>) -> Reply<Value> {
    let account = accounts::need_at(&app.pool, c.tenant_id, q.number.as_deref()).await?;
    let found = app.whatsapp.profile(&account).await;
    Ok(Json(found.map_err(|f| {
        Error::Conflict(format!("Meta did not say what the profile is: {f}"))
    })?))
}
#[derive(serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    #[serde(skip_serializing_if = "Option::is_none")]
    about: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    websites: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vertical: Option<String>,
}
impl Profile {
    /// Meta's limits.
    fn check(&self) -> Result<(), String> {
        for (what, text, max) in [
            ("about", &self.about, 139),
            ("address", &self.address, 256),
            ("description", &self.description, 512),
            ("email", &self.email, 128),
            ("vertical", &self.vertical, 40),
        ] {
            if text.as_ref().is_some_and(|t| t.chars().count() > max) {
                return Err(format!("'{what}' has at most {max} characters"));
            }
        }
        let sites = self.websites.as_deref().unwrap_or_default();
        let web = |s: &String| s.len() <= 256 && (s.starts_with("https://") || s.starts_with("http://"));
        if sites.len() > 2 || !sites.iter().all(web) {
            return Err("there can be two websites, each a whole address".into());
        }
        Ok(())
    }
}
/// Only what is named changes.
async fn set_profile(
    State(app): State<App>,
    c: Caller,
    Query(q): Query<Number>,
    Json(b): Json<Profile>,
) -> Reply<Value> {
    b.check().map_err(Error::Invalid)?;
    let account = accounts::need_at(&app.pool, c.tenant_id, q.number.as_deref()).await?;
    let done = app.whatsapp.set_profile(&account, &json!(b)).await;
    done.map_err(|f| Error::Conflict(format!("Meta did not take the profile: {f}")))?;
    let mut tx = app.pool.begin().await?;
    let who = &account.phone_number_id;
    crate::audit(
        &mut tx,
        Utc::now(),
        c.tenant_id,
        &c.name,
        "whatsapp.profile",
        who,
        json!(b),
    )
    .await?;
    tx.commit().await?;
    profile(State(app), c, Query(q)).await
}
/// For a number that is also in the phone app: fetches its conversations.
async fn import(State(app): State<App>, c: Caller, Query(q): Query<Number>) -> Result<StatusCode> {
    let account = accounts::need_at(&app.pool, c.tenant_id, q.number.as_deref()).await?;
    for what in [Import::Contacts, Import::Messages] {
        let done = app.whatsapp.import(&account, what).await;
        done.map_err(|f| Error::Conflict(format!("Meta does not hand over the conversations: {f}")))?;
    }
    let mut tx = app.pool.begin().await?;
    let who = &account.phone_number_id;
    crate::audit(
        &mut tx,
        Utc::now(),
        c.tenant_id,
        &c.name,
        "whatsapp.import",
        who,
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::ACCEPTED)
}

// ---- Templates ----

/// With the places that need a value, or why it cannot be used here.
fn describe(t: &MetaTemplate) -> Value {
    let mut out = json!(t);
    out["body"] = json!(t.body());
    match t.slots() {
        Ok(slots) => out["slots"] = json!(slots),
        Err(why) => out["unsupported"] = json!(why),
    }
    out
}
async fn create_template(State(app): State<App>, c: Caller, Json(b): Json<Draft>) -> Result<Response> {
    only_live(&c)?;
    let provider = &*app.whatsapp;
    let t = wa_templates::hand_in(&app.pool, provider, c.tenant_id, &b, false, &c.name, Utc::now()).await?;
    Ok((StatusCode::CREATED, Json(describe(&t))).into_response())
}
async fn change_template(
    State(app): State<App>,
    c: Caller,
    Path((name, language)): Path<(String, String)>,
    Json(b): Json<Draft>,
) -> Reply<Value> {
    if (&b.name, &b.language) != (&name, &language) {
        return Err(Error::Invalid("a template's name and language stay as they are".into()));
    }
    let provider = &*app.whatsapp;
    let t = wa_templates::hand_in(&app.pool, provider, c.tenant_id, &b, true, &c.name, Utc::now()).await?;
    Ok(Json(describe(&t)))
}
#[derive(Deserialize)]
struct Although {
    #[serde(default)]
    although_used: bool,
}
async fn delete_template(
    State(app): State<App>,
    c: Caller,
    Path(name): Path<String>,
    Query(q): Query<Although>,
) -> Result<StatusCode> {
    delete_at_meta(&app, &c, &name, None, q.although_used).await
}
async fn delete_language(
    State(app): State<App>,
    c: Caller,
    Path((name, language)): Path<(String, String)>,
    Query(q): Query<Although>,
) -> Result<StatusCode> {
    delete_at_meta(&app, &c, &name, Some(&language), q.although_used).await
}
async fn delete_at_meta(
    app: &App,
    c: &Caller,
    name: &str,
    language: Option<&str>,
    although: bool,
) -> Result<StatusCode> {
    let (provider, now) = (&*app.whatsapp, Utc::now());
    wa_templates::delete(&app.pool, provider, c.tenant_id, name, language, although, &c.name, now).await?;
    Ok(StatusCode::NO_CONTENT)
}
/// A file for a template's header, which Meta wants to see.
async fn sample(
    State(app): State<App>,
    c: Caller,
    Query(q): Query<Upload>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply<Value> {
    let account = accounts::need(&app.pool, c.tenant_id).await?;
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !["image/jpeg", "image/png", "video/mp4", "application/pdf"].contains(&mime) || body.is_empty() {
        return Err(Error::Invalid(
            "a sample is a JPEG or PNG picture, an MP4 video or a PDF".into(),
        ));
    }
    let media = Media {
        bytes: body,
        mime: mime.into(),
    };
    let handle = app.whatsapp.sample(&account, media, &plain_name(&q.filename)).await;
    let handle = handle.map_err(|f| Error::Conflict(format!("Meta did not take the file: {f}")))?;
    Ok(Json(json!({ "handle": handle })))
}
async fn list_templates(State(app): State<App>, c: Caller) -> Reply<Vec<Value>> {
    let all = wa_templates::list(&app.pool, c.tenant_id).await?;
    Ok(Json(all.iter().map(describe).collect()))
}
async fn sync_templates(State(app): State<App>, c: Caller) -> Reply<Value> {
    let n = wa_templates::sync(&app.pool, &*app.whatsapp, c.tenant_id, Utc::now()).await?;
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
    let given = Sha256::digest(q.token.unwrap_or_default());
    let accounts = accounts::all(&app.pool, tenant).await?;
    let right = accounts
        .iter()
        .filter_map(|a| a.verify_token().ok())
        // While a number is connected on a page, it is not saved yet.
        .chain(Platform::read().ok().flatten().map(|p| p.verify_token))
        .any(|e| Sha256::digest(e) == given);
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

/// Says which conversations changed, as it happens.
async fn live(State(app): State<App>, c: Caller) -> Result<Response> {
    Ok(app.live.stream(&app.pool, c.tenant_id).await?.into_response())
}

async fn quick_replies(State(app): State<App>, c: Caller) -> Reply<Vec<quick::QuickReply>> {
    Ok(Json(quick::list(&app.pool, c.tenant_id).await?))
}
async fn save_quick(
    State(app): State<App>,
    c: Caller,
    Path(name): Path<String>,
    Json(b): Json<quick::Save>,
) -> Reply<quick::QuickReply> {
    Ok(Json(
        quick::save(&app.pool, c.tenant_id, &name, &b, &c.name, c.clock().now()).await?,
    ))
}
async fn delete_quick(State(app): State<App>, c: Caller, Path(name): Path<String>) -> Result<StatusCode> {
    quick::delete(&app.pool, c.tenant_id, &name, &c.name, c.clock().now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn cancel_reply(State(app): State<App>, c: Caller, Path((id, message)): Path<(Uuid, Uuid)>) -> Reply<Entry> {
    Ok(Json(engine(&app, &c).cancel(c.tenant_id, id, message, &c.name).await?))
}

async fn list(State(app): State<App>, c: Caller, Query(mut q): Query<Search>) -> Reply<Vec<Conversation>> {
    if let Some(p) = c.party() {
        q.party = Some(p.into());
    }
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Handover {
    reason: String,
    #[serde(default)]
    to: conversations::To,
}
async fn hand_over(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    Json(b): Json<Handover>,
) -> Result<StatusCode> {
    conversations::hand_over(&app.pool, c.tenant_id, id, b.to, &b.reason, &c.name, c.clock().now()).await?;
    Ok(StatusCode::NO_CONTENT)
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
    /// The number it will be sent from.
    number: Option<String>,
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
            .upload(c.tenant_id, q.number.as_deref(), mime, &plain_name(&q.filename), body)
            .await?,
    ))
}

// ---- Proposals ----

async fn list_proposals(State(app): State<App>, c: Caller, Query(q): Query<Which>) -> Reply<Vec<Proposal>> {
    Ok(Json(proposals::list(&app.pool, c.tenant_id, &q, c.party()).await?))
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
        engine(&app, &c).decide(&app.journeys(&c), &c, id, Some(&how)).await?,
    ))
}
async fn reject(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<Proposal> {
    Ok(Json(engine(&app, &c).decide(&app.journeys(&c), &c, id, None).await?))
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
    if let Value::Object(story) = super::watch::story(&app.pool, id).await? {
        out.as_object_mut().into_iter().for_each(|o| o.extend(story.clone()));
    }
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
    let may = |t: &Value| match t["annotations"]["readOnlyHint"] == true {
        true => c.may_look(),
        false => c.may_propose(),
    };
    match mcp::handle(&engine(&app, &c), &app.journeys(&c), &may, &message).await {
        Some(answer) => Json(answer).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}
