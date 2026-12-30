//! The HTTP API. See docs/API.md.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{middleware, Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use tower_http::cors::{Any, CorsLayer};
use uuid::Uuid;

use crate::analytics::events::{self as analytics_in, TagEvent};
use crate::analytics::{self, Goal, Params, SavedGoal};
use crate::auth::{self, Caller, Keys};
use crate::clock::Clock;
use crate::executions::{self, Control, Filter};
use crate::graph::Channel;
use crate::hub::{self, HubMessage};
use crate::intake::{AudienceChange, Event, Intake};
use crate::journeys::Journeys;
use crate::preferences;
use crate::quality::{self, Field, Received, Settings};
use crate::recovery;
use crate::runner::ProfileSource;
use crate::sandbox::{self, Promote, TestCustomer};
use crate::squid::{self, Workspaces};
use crate::templates::{self, NewTemplate, Preview};
use crate::tracking::{self, Kind, Tracking};
use crate::{
    archive, audiences, audit, consent, customers, engagement, esp, feedback, metrics, privacy, push, versioned, Error,
};

#[derive(Clone)]
pub struct App {
    pub pool: PgPool,
    pub keys: Keys,
    /// Signs PyCustomerHub's webhook. Unset means that route is off.
    pub hub_secret: Option<String>,
    /// Sign PyConsent's events and PyDSR's tasks. Unset means off.
    pub consent_secret: Option<String>,
    pub dsr_secret: Option<String>,
    /// PyTagShield's `pseudonymize_salt`. Unset means that visits under a
    /// scrambled id are not found when someone is erased.
    pub tag_salt: Option<String>,
    /// Signs the tokens the push SDKs use. Unset means those routes are off.
    pub client_secret: Option<String>,
    /// Browser push services a web subscription may point to.
    pub push_hosts: Vec<String>,
    /// `applicationServerKey` for the web SDK.
    pub vapid_public_key: Option<String>,
    /// No PyCustomerHub: profiles and permissions are kept here.
    pub standalone: bool,
    /// Squid-CRM workspaces that may send here directly.
    pub squid: Arc<Workspaces>,
    /// Signs links that come back here. Unset means those routes are off.
    pub tracking: Option<Tracking>,
    /// Profiles, for previews with a real customer's data.
    pub profiles: Arc<dyn ProfileSource>,
    /// Sends test email.
    pub email: esp::Email,
    /// Talks to Meta.
    pub whatsapp: Arc<dyn crate::channels::Provider>,
    /// PyCustomerHub, unless `standalone`.
    pub hub: Option<Arc<hub::Hub>>,
    /// Tests point the assistant at a local address.
    pub assistant_url: Option<String>,
    /// What a monitoring system presents to read /metrics. Unset means off.
    pub metrics_token: Option<String>,
    /// Open pages hear of changed conversations through it.
    pub live: crate::channels::live::Live,
    pub connect: crate::connect::Connect,
}

impl App {
    fn intake(&self, c: &Caller) -> Intake {
        self.intake_at(c.clock())
    }
    fn intake_at(&self, clock: Clock) -> Intake {
        Intake {
            pool: self.pool.clone(),
            clock,
            tag_salt: self.tag_salt.clone(),
        }
    }
    pub(crate) fn whatsapp(&self, clock: Clock) -> crate::channels::WhatsApp {
        crate::channels::WhatsApp {
            intake: self.intake_at(clock),
            provider: self.whatsapp.clone(),
            hub: self.hub.clone(),
            assistant_url: self.assistant_url.clone(),
            connect: self.connect.clone(),
        }
    }
    fn client_secret(&self) -> Result<&str, Error> {
        self.client_secret
            .as_deref()
            .ok_or_else(|| Error::Conflict("push is not set up: set PYOUTREACH_CLIENT_SECRET".into()))
    }
    pub(crate) fn journeys<'a>(&'a self, c: &'a Caller) -> Journeys<'a> {
        Journeys {
            pool: &self.pool,
            tenant: c.tenant_id,
            actor: &c.name,
            now: c.clock().now(),
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match &self {
            Error::NotFound(_) => StatusCode::NOT_FOUND,
            Error::Conflict(_) => StatusCode::CONFLICT,
            Error::Erased => StatusCode::GONE,
            Error::TooMany(_) => StatusCode::TOO_MANY_REQUESTS,
            Error::Invalid(_) | Error::Issues(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Error::Db(e) => {
                tracing::error!(error = %e, "database error");
                let body = json!({"error": "the database is unavailable, try again"});
                return (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
            }
        };
        let wait = match &self {
            Error::TooMany(seconds) => Some(*seconds),
            _ => None,
        };
        let mut body = json!({"error": self.to_string()});
        if let Error::Issues(issues) = self {
            body["issues"] = json!(issues);
        }
        let mut response = (status, Json(body)).into_response();
        if let Some(seconds) = wait {
            response.headers_mut().insert(header::RETRY_AFTER, seconds.into());
        }
        response
    }
}

type Reply<T> = Result<Json<T>, Error>;

/// Every route, and the versioned API beside them.
pub fn router(app: App) -> Router {
    let pool = app.pool.clone();
    versioned::beside(routes(app), pool, versioned::limit_from_env())
}

pub fn routes(app: App) -> Router {
    let keyed = Router::new()
        .route("/v1/journeys", get(list_journeys).post(create_journey))
        .route("/v1/journeys/validate", post(validate))
        .route("/v1/journeys/:id", get(get_journey))
        .route("/v1/journeys/:id/draft", put(save_draft))
        .route("/v1/journeys/:id/publish", post(publish))
        .route("/v1/journeys/:id/unpublish", post(unpublish))
        .route("/v1/journeys/:id/archive", post(archive_journey))
        .route("/v1/journeys/:id/restore", post(restore_journey))
        .route("/v1/archive", get(archive_overview))
        .route("/v1/archive/policy", get(get_archive_policy).put(save_archive_policy))
        .route("/v1/journeys/:id/duplicate", post(duplicate))
        .route("/v1/journeys/:id/versions", get(versions))
        .route("/v1/journeys/:id/trigger", post(trigger))
        .route("/v1/journeys/:id/hook", post(new_hook).delete(remove_hook))
        .route("/v1/journeys/:id/schedule", get(get_schedule))
        .route("/v1/executions", get(list_executions))
        .route("/v1/backlog", get(backlog))
        .route("/v1/executions/retry", post(retry_runs))
        .route("/v1/messages/resend", post(resend))
        .route("/v1/message-outcomes", get(message_outcomes))
        .route("/v1/executions/:id", get(inspect))
        .route("/v1/executions/:id/:action", post(control))
        .route("/v1/events", post(post_event))
        .route("/v1/sources/pyreverseetl/audience-changes", post(pyreverseetl))
        .route("/v1/templates", get(list_templates))
        .route("/v1/templates/preview", post(preview_template))
        .route("/v1/templates/:key", get(get_template).put(save_template))
        .route(
            "/v1/email-provider",
            get(get_email).put(save_email).delete(remove_email),
        )
        .route("/v1/suppressions", get(list_suppressed).post(add_suppressed))
        .route("/v1/suppressions/remove", post(remove_suppressed))
        .route("/v1/audiences", get(list_audiences))
        .route(
            "/v1/audiences/import",
            post(import_audience).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/v1/audiences/:id", get(get_audience).patch(rename_audience))
        .route("/v1/audiences/:id/retire", post(retire_audience))
        .route("/v1/audiences/:id/reactivate", post(reactivate_audience))
        .route("/v1/audiences/:id/archive", post(archive_audience))
        .route("/v1/audiences/:id/restore", post(restore_audience))
        .route("/v1/settings", get(get_settings).put(save_settings))
        .route("/v1/event-contracts", get(list_contracts))
        .route("/v1/event-contracts/:type", put(save_contract).delete(delete_contract))
        .route("/v1/quarantine", get(list_quarantine))
        .route("/v1/quarantine/:id", get(get_quarantined))
        .route("/v1/quarantine/:id/release", post(release))
        .route("/v1/quarantine/:id/discard", post(discard))
        .route("/v1/batches/:id/cancel", post(cancel_batch))
        .route("/v1/data-health", get(data_health))
        .route("/v1/sandboxes", get(list_sandboxes).post(create_sandbox))
        .route("/v1/sandboxes/:id", get(get_sandbox).delete(delete_sandbox))
        .route("/v1/sandboxes/:id/advance", post(advance_sandbox))
        .route("/v1/sandboxes/:id/customers", post(save_test_customer))
        .route("/v1/sandboxes/:id/copy-journey", post(copy_journey))
        .route("/v1/sandboxes/:id/promote", post(promote))
        .route("/v1/sources/pytagshield", post(pytagshield))
        .route(
            "/v1/analytics/events",
            post(analytics_events).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            "/v1/analytics/backfill",
            post(analytics_backfill).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/v1/analytics/goals", get(list_goals))
        .route("/v1/analytics/goals/:key", put(save_goal).delete(delete_goal))
        .route("/v1/analytics/:report", get(report))
        .route("/v1/push/client-tokens", post(client_token))
        .route("/v1/customers/:id/devices", get(list_devices))
        .route("/v1/customers/:id/best-time", get(best_time))
        .route("/v1/contact-limits", get(list_limits).post(create_limit))
        .route("/v1/contact-limits/:id", delete(delete_limit))
        .route(
            "/v1/customers/:id",
            get(get_customer).patch(change_customer).delete(erase),
        )
        .route("/v1/customers/:id/aliases/:alias", put(link_customer))
        .route("/v1/customers/:id/erasure", delete(forget_erasure))
        .route("/v1/customers/:id/privacy", get(privacy_overview))
        .route("/v1/customers/:id/consent", put(put_consent))
        .route(
            "/v1/customers/:id/restrictions/:scope",
            put(restrict).delete(lift_restriction),
        )
        .route("/v1/consent/subjects/:subject", put(link_subject))
        .route("/v1/topics", get(list_topics))
        .route("/v1/topics/:key", put(save_topic).delete(retire_topic))
        .route(
            "/v1/customers/:id/preferences",
            get(get_preferences).put(set_preferences),
        )
        .merge(crate::channels::routes::routes())
        .merge(crate::connect::routes::routes())
        .merge(crate::studio::routes::routes())
        .layer(middleware::from_fn_with_state(
            (app.keys.clone(), app.pool.clone()),
            auth::require,
        ));
    // Called by the SDKs from any web page or app. Never with an API key.
    let client = Router::new()
        .route("/v1/client/config", get(client_config))
        .route("/v1/client/device", put(register_device).delete(unregister_device))
        .route("/v1/client/receipts", post(push_receipt))
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods([Method::GET, Method::PUT, Method::POST, Method::DELETE])
                .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]),
        );
    Router::new()
        .route("/healthz", get(health))
        .route("/metrics", get(metrics_page))
        // Authenticated by signature, not by key.
        .route("/v1/webhooks/pycustomerhub", post(pycustomerhub))
        .route("/v1/webhooks/squid-crm", post(squid_crm))
        .route("/v1/webhooks/pyconsent", post(pyconsent))
        .route("/v1/webhooks/email/:tenant", post(email_reports))
        .route("/v1/dsr/tasks", post(dsr_task))
        // Signed links in email.
        .route("/v1/hooks/:token", post(hooked))
        .route("/v1/t/c/:token", get(clicked))
        .route("/v1/t/o/:token", get(opened))
        .route("/v1/t/u/:token", get(unsubscribe_page).post(unsubscribe))
        .route("/v1/t/p/:token", get(preferences_page).post(save_preferences_page))
        .merge(crate::channels::routes::public())
        .merge(crate::connect::routes::public())
        .merge(crate::studio::routes::public())
        .merge(keyed)
        .merge(client)
        .layer(middleware::from_fn(crate::telemetry::requests))
        .with_state(app)
}

async fn health(State(app): State<App>) -> Reply<Value> {
    sqlx::query("SELECT 1").execute(&app.pool).await?;
    Ok(Json(json!({"status": "ok", "version": env!("CARGO_PKG_VERSION")})))
}

/// For Prometheus and the like. Totals only: no tenant and no customer.
async fn metrics_page(State(app): State<App>, headers: HeaderMap) -> Result<Response, Error> {
    use sha2::{Digest, Sha256};
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let Some(token) = &app.metrics_token else {
        return Err(Error::NotFound("page"));
    };
    if given.is_none_or(|g| Sha256::digest(g) != Sha256::digest(token)) {
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    }
    let text = metrics::render(&app.pool, Utc::now()).await?;
    Ok(([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], text).into_response())
}

#[derive(Deserialize)]
struct NewJourney {
    name: String,
    graph: Value,
}
#[derive(Deserialize)]
struct Draft {
    graph: Value,
    expected_revision: i32,
}
#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
struct JourneyList {
    #[serde(default)]
    archived: bool,
}
async fn list_journeys(State(app): State<App>, c: Caller, Query(q): Query<JourneyList>) -> Result<Response, Error> {
    Ok(Json(app.journeys(&c).list_some(q.archived).await?).into_response())
}

// ---- Archive ----

async fn archive_journey(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    body: Option<Json<archive::ArchiveJourney>>,
) -> Reply<archive::JourneyArchive> {
    let how = body.map(|b| b.0).unwrap_or_default();
    Ok(Json(
        archive::archive_journey(&app.pool, c.tenant_id, id, &how, &c.name, c.clock().now()).await?,
    ))
}
async fn restore_journey(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<Response, Error> {
    archive::restore_journey(&app.pool, c.tenant_id, id, &c.name, c.clock().now()).await?;
    Ok(Json(app.journeys(&c).get(id).await?).into_response())
}
async fn archive_audience(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Reply<Value> {
    Ok(Json(
        archive::archive_audience(&app.pool, c.tenant_id, &id, &c.name, c.clock().now()).await?,
    ))
}
async fn restore_audience(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Reply<Value> {
    Ok(Json(
        archive::restore_audience(&app.pool, c.tenant_id, &id, &c.name, c.clock().now()).await?,
    ))
}
async fn get_archive_policy(State(app): State<App>, c: Caller) -> Reply<archive::Policy> {
    Ok(Json(archive::policy(&app.pool, c.tenant_id).await?))
}
async fn save_archive_policy(
    State(app): State<App>,
    c: Caller,
    Json(b): Json<archive::Policy>,
) -> Reply<archive::Policy> {
    Ok(Json(
        archive::save_policy(&app.pool, c.tenant_id, &b, &c.name, c.clock().now()).await?,
    ))
}
/// What is archived so far, and what the policy would archive now.
async fn archive_overview(State(app): State<App>, c: Caller) -> Reply<Value> {
    let mut out = archive::preview(&app.pool, c.tenant_id, c.clock().now()).await?;
    out["sizes"] = archive::sizes(&app.pool, c.tenant_id).await?;
    Ok(Json(out))
}
async fn create_journey(State(app): State<App>, c: Caller, Json(b): Json<NewJourney>) -> Result<Response, Error> {
    let j = app.journeys(&c).create(&b.name, &b.graph).await?;
    Ok((StatusCode::CREATED, Json(j)).into_response())
}
async fn get_journey(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<Response, Error> {
    Ok(Json(app.journeys(&c).get(id).await?).into_response())
}
async fn save_draft(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    Json(b): Json<Draft>,
) -> Result<Response, Error> {
    Ok(Json(app.journeys(&c).save_draft(id, &b.graph, b.expected_revision).await?).into_response())
}
async fn publish(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<Response, Error> {
    Ok(Json(app.journeys(&c).publish(id).await?).into_response())
}
async fn unpublish(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<Response, Error> {
    Ok(Json(app.journeys(&c).unpublish(id).await?).into_response())
}
async fn duplicate(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    Json(b): Json<Name>,
) -> Result<Response, Error> {
    let j = app.journeys(&c).duplicate(id, &b.name).await?;
    Ok((StatusCode::CREATED, Json(j)).into_response())
}
async fn versions(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<Response, Error> {
    Ok(Json(app.journeys(&c).versions(id).await?).into_response())
}
/// Checks a graph without saving it, for the designer.
async fn validate(State(app): State<App>, c: Caller, Json(graph): Json<Value>) -> Reply<Value> {
    let (issues, warnings) = app.journeys(&c).check(&graph).await?;
    Ok(Json(
        json!({"valid": issues.is_empty(), "issues": issues, "warnings": warnings}),
    ))
}

#[derive(Deserialize)]
struct TriggerBody {
    customer_id: String,
    /// Repeat a request with the same key and it enters only once.
    entry_key: String,
    #[serde(default = "empty")]
    vars: Value,
}
fn empty() -> Value {
    json!({})
}
async fn trigger(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    Json(b): Json<TriggerBody>,
) -> Result<Response, Error> {
    let entry = app
        .intake(&c)
        .trigger(c.tenant_id, id, &b.customer_id, &b.entry_key, b.vars)
        .await?;
    Ok(Json(entry).into_response())
}

/// A new secret address for the journey; the old one stops working.
async fn new_hook(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<Response, Error> {
    let token = crate::schedules::new_hook(&app.pool, c.tenant_id, id, &c.name, c.clock().now()).await?;
    let body = json!({"path": format!("/v1/hooks/{token}"), "token": token,
        "note": "keep this secret: anyone with it can start the journey. It is not shown again."});
    Ok((axum::http::StatusCode::CREATED, Json(body)).into_response())
}
async fn remove_hook(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<Response, Error> {
    if !crate::schedules::remove_hook(&app.pool, c.tenant_id, id, &c.name, c.clock().now()).await? {
        return Err(Error::NotFound("hook"));
    }
    Ok(axum::http::StatusCode::NO_CONTENT.into_response())
}
async fn get_schedule(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<Response, Error> {
    let s = crate::schedules::get(&app.pool, c.tenant_id, id)
        .await?
        .ok_or(Error::NotFound("schedule"))?;
    Ok(Json(s).into_response())
}
/// Another system starts a journey by posting to its secret address.
async fn hooked(
    State(app): State<App>,
    Path(token): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, Error> {
    let key = headers.get("idempotency-key").and_then(|v| v.to_str().ok());
    let entry = crate::schedules::hooked(&app.intake_at(Clock::default()), &token, body, key).await?;
    Ok((axum::http::StatusCode::ACCEPTED, Json(entry)).into_response())
}

async fn list_executions(State(app): State<App>, c: Caller, Query(f): Query<Filter>) -> Result<Response, Error> {
    Ok(Json(executions::list(&app.pool, c.tenant_id, &f).await?).into_response())
}
async fn inspect(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<Response, Error> {
    Ok(Json(executions::inspect(&app.pool, c.tenant_id, id).await?).into_response())
}
async fn backlog(State(app): State<App>, c: Caller) -> Reply<Value> {
    Ok(Json(recovery::backlog(&app.pool, c.tenant_id, c.clock().now()).await?))
}
async fn retry_runs(State(app): State<App>, c: Caller, Json(b): Json<recovery::RetryRuns>) -> Reply<Value> {
    let n = recovery::retry_runs(&app.pool, c.tenant_id, &b, &c.name, c.clock().now()).await?;
    Ok(Json(json!({"executions": n})))
}
async fn resend(State(app): State<App>, c: Caller, Json(b): Json<recovery::Resend>) -> Reply<Value> {
    let n = recovery::resend(&app.pool, c.tenant_id, &b, &c.name, c.clock().now()).await?;
    Ok(Json(json!({"messages": n})))
}

async fn control(
    State(app): State<App>,
    c: Caller,
    Path((id, action)): Path<(Uuid, String)>,
) -> Result<Response, Error> {
    let what = match action.as_str() {
        "pause" => Control::Pause,
        "resume" => Control::Resume,
        "cancel" => Control::Cancel,
        "retry" => Control::Retry,
        _ => return Err(Error::NotFound("action")),
    };
    let e = executions::control(&app.pool, c.tenant_id, id, what, &c.name, c.clock().now()).await?;
    Ok(Json(e).into_response())
}

#[derive(Deserialize)]
struct EventBody {
    event_id: Uuid,
    event_type: String,
    customer_id: String,
    occurred_at: Option<DateTime<Utc>>,
    #[serde(default = "empty")]
    data: Value,
}
async fn post_event(
    State(app): State<App>,
    c: Caller,
    headers: HeaderMap,
    Json(b): Json<EventBody>,
) -> Result<Response, Error> {
    let event = Event {
        event_id: b.event_id,
        event_type: b.event_type,
        customer_id: b.customer_id,
        occurred_at: b.occurred_at.unwrap_or_else(|| c.clock().now()),
        data: b.data,
        batch_id: batch_id(&headers, None)?,
    };
    received(app.intake(&c).receive(c.tenant_id, &c.name, event).await?)
}

/// Names the load a request belongs to, so it can be undone as a whole.
fn batch_id(headers: &HeaderMap, query: Option<String>) -> Result<Option<String>, Error> {
    let id = match headers.get("x-batch-id") {
        Some(h) => Some(h.to_str().unwrap_or_default().to_string()),
        None => query,
    };
    if id.as_ref().is_some_and(|b| b.trim().is_empty() || b.len() > 200) {
        return Err(Error::Invalid("the batch id must be 1 to 200 characters".into()));
    }
    Ok(id)
}

/// 202 for quarantined input: it is safely stored, so a pipeline must not
/// retry it, but the sender is told that it was not applied.
fn received<T: Serialize>(r: Received<T>) -> Result<Response, Error> {
    let status = match r {
        Received::Accepted(_) | Received::Erased => StatusCode::OK,
        Received::Quarantined { .. } => StatusCode::ACCEPTED,
    };
    Ok((status, Json(r)).into_response())
}

#[derive(Deserialize)]
struct SyncOptions {
    /// For exports that carry no audience column.
    audience_id: Option<String>,
    #[serde(default)]
    seed: bool,
    batch_id: Option<String>,
}

/// What became of messages, for PyReverseETL to hand on.
async fn message_outcomes(State(app): State<App>, c: Caller, Query(q): Query<engagement::Place>) -> Reply<Value> {
    Ok(Json(engagement::feed(&app.pool, c.tenant_id, &q).await?))
}

/// `event.v1` about an audience, as the flat row it stands for.
fn flattened(mut row: Map<String, Value>) -> Result<Map<String, Value>, Error> {
    let Some(name) = row.remove("event_type") else {
        return Ok(row);
    };
    let change = name.as_str().and_then(|n| n.strip_prefix("customer.audience."));
    let audience = row.get("data").and_then(|d| d.get("audience_id")).cloned();
    let (Some(change), Some(audience)) = (change, audience) else {
        return Err(Error::Invalid(format!("{name} is not about an audience")));
    };
    row.insert("change".into(), json!(change));
    row.insert("audience_id".into(), audience);
    Ok(row)
}

/// PyReverseETL's webhook destination sends one flat row, or one event, per request. Extra
/// columns such as email are ignored and never stored.
async fn pyreverseetl(
    State(app): State<App>,
    c: Caller,
    headers: HeaderMap,
    Query(options): Query<SyncOptions>,
    Json(row): Json<Map<String, Value>>,
) -> Result<Response, Error> {
    let row = flattened(row)?;
    let text = |names: &[&str]| {
        names
            .iter()
            .find_map(|n| row.get(*n)?.as_str())
            .filter(|s| !s.is_empty())
    };
    let missing = |what: &str| {
        Error::Invalid(format!(
            "the row has no '{what}' (cast uuid columns to text in the source view)"
        ))
    };
    if text(&["tenant_id"]).is_some_and(|t| t != c.home_tenant().to_string()) {
        return Err(Error::Invalid(
            "the row belongs to a different tenant than this API key".into(),
        ));
    }
    let entered = match text(&["change", "kind"]) {
        None | Some("entered") => true,
        Some("exited") => false,
        Some(other) => {
            return Err(Error::Invalid(format!(
                "unknown change '{other}', expected entered or exited"
            )))
        }
    };
    let occurred_at = match text(&["occurred_at", "created_at"]) {
        None => c.clock().now(),
        Some(t) => DateTime::parse_from_rfc3339(t)
            .map_err(|_| Error::Invalid(format!("'{t}' is not an RFC 3339 time")))?
            .with_timezone(&Utc),
    };
    let change = AudienceChange {
        audience_id: text(&["audience_id"])
            .map(String::from)
            .or(options.audience_id)
            .ok_or_else(|| missing("audience_id"))?,
        customer_id: text(&["profile_id", "customer_id"])
            .ok_or_else(|| missing("profile_id"))?
            .to_string(),
        entered,
        occurred_at,
        seed: options.seed,
        batch_id: batch_id(&headers, options.batch_id)?,
    };
    received(
        app.intake(&c)
            .receive_audience_change(c.tenant_id, "pyreverseetl", change)
            .await?,
    )
}

/// One PyCustomerHub serves many tenants, so here the tenant comes from the
/// signed body rather than from a key.
async fn pycustomerhub(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Result<Response, Error> {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let signed = app.hub_secret.as_deref().is_some_and(|secret| {
        h("x-pch-signature-version") == "v1"
            && hub::verify(
                secret,
                h("x-pch-delivery"),
                h("x-pch-timestamp"),
                h("x-pch-signature"),
                &body,
                Utc::now(),
            )
    });
    if !signed {
        let body = json!({"error": "missing or invalid PyCustomerHub signature"});
        return Ok((StatusCode::UNAUTHORIZED, Json(body)).into_response());
    }
    let message: HubMessage = serde_json::from_slice(&body).map_err(|e| Error::Invalid(e.to_string()))?;
    let intake = app.intake_at(Clock::default());
    let membership = |m: hub::Membership, entered| {
        (
            m.tenant_id,
            AudienceChange {
                audience_id: m.audience_id.to_string(),
                customer_id: m.profile_id.to_string(),
                entered,
                occurred_at: m.occurred_at,
                seed: false,
                batch_id: None,
            },
        )
    };
    let (tenant, change) = match message {
        HubMessage::EventResolved {
            tenant_id,
            profile_id,
            event,
        } => {
            let event = Event {
                event_id: event.event_id,
                event_type: event.event_type,
                customer_id: profile_id.to_string(),
                occurred_at: event.timestamp,
                data: event.data,
                batch_id: None,
            };
            return received(intake.receive(tenant_id, "pycustomerhub", event).await?);
        }
        HubMessage::ProfileMerged {
            tenant_id,
            profile_id,
            merged_profile_id,
        } => {
            intake
                .merge_customers(tenant_id, &merged_profile_id.to_string(), &profile_id.to_string())
                .await?;
            return Ok(Json(json!({"result": "merged"})).into_response());
        }
        HubMessage::ProfileErased { tenant_id, profile_id } => {
            let n = intake
                .erase_customer(tenant_id, &profile_id.to_string(), "pycustomerhub")
                .await?;
            return Ok(Json(json!({"result": "erased", "executions": n})).into_response());
        }
        HubMessage::AudienceEntered(m) => membership(m, true),
        HubMessage::AudienceExited(m) => membership(m, false),
    };
    received(intake.receive_audience_change(tenant, "pycustomerhub", change).await?)
}

#[derive(Deserialize)]
struct TenantQuery {
    tenant_id: Uuid,
}

/// Both are signed the same way; only the header and the secret differ.
fn signed(
    secret: &Option<String>,
    setting: &str,
    header: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), Response> {
    let refuse = |status: StatusCode, m: String| Err((status, Json(json!({"error": m}))).into_response());
    let Some(secret) = secret else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, format!("not set up: set {setting}"));
    };
    let given = headers.get(header).and_then(|v| v.to_str().ok()).unwrap_or_default();
    if !consent::verify_signature(secret, given, body, Utc::now().timestamp()) {
        return refuse(StatusCode::UNAUTHORIZED, format!("missing, invalid or old {header}"));
    }
    Ok(())
}

async fn pyconsent(
    State(app): State<App>,
    Query(q): Query<TenantQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Response> {
    signed(
        &app.consent_secret,
        "PYOUTREACH_CONSENT_SECRET",
        "consent-signature",
        &headers,
        &body,
    )?;
    let event: Value = serde_json::from_slice(&body).map_err(|e| Error::Invalid(e.to_string()).into_response())?;
    let done = consent::apply(&app.pool, q.tenant_id, &event, Utc::now()).await;
    Ok(Json(done.map_err(IntoResponse::into_response)?).into_response())
}

async fn squid_crm(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Result<Response, Error> {
    let refuse = |status: StatusCode, m: &str| Ok::<_, Error>((status, Json(json!({"error": m}))).into_response());
    if app.squid.is_empty() {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "not set up: set PYOUTREACH_SQUID_CRM_WORKSPACES",
        );
    }
    match squid::receive(&app.squid, &app.intake_at(Clock::default()), &headers, &body).await? {
        Some(reply) => Ok(Json(reply).into_response()),
        None => refuse(
            StatusCode::UNAUTHORIZED,
            "unknown workspace or invalid x-squid-crm-signature",
        ),
    }
}

impl App {
    fn own_customers(&self, c: &Caller, hub_allows: bool) -> Result<(), Error> {
        if !self.standalone && !hub_allows {
            return Err(Error::Conflict(
                "PyCustomerHub is configured and owns profiles and consent: change them there".into(),
            ));
        }
        if c.sandbox.is_some() {
            return Err(Error::Conflict(
                "in a sandbox, use POST /v1/sandboxes/:id/customers".into(),
            ));
        }
        Ok(())
    }
}

/// Two ids are one person: what is known under `alias` moves to `id`, and
/// `alias` means `id` from then on. For after a change of setup, when a
/// Squid-CRM person is a PyCustomerHub profile.
async fn link_customer(
    State(app): State<App>,
    c: Caller,
    Path((id, alias)): Path<(String, String)>,
) -> Result<Response, Error> {
    if id == alias {
        return Err(Error::Invalid("these are the same id".into()));
    }
    app.intake(&c).merge_customers(c.tenant_id, &alias, &id).await?;
    let mut tx = app.pool.begin().await?;
    let now = c.clock().now();
    audit(
        &mut tx,
        now,
        c.tenant_id,
        &c.name,
        "customer.linked",
        &id,
        json!({"alias": alias}),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({"customer_id": id, "alias": alias})).into_response())
}

async fn get_customer(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Reply<customers::Customer> {
    app.own_customers(&c, true)?;
    Ok(Json(customers::get(&app.pool, c.tenant_id, &id).await?))
}

async fn change_customer(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<String>,
    Json(b): Json<customers::Change>,
) -> Result<Response, Error> {
    // With PyCustomerHub, only answers given here, such as an unsubscribe, can
    // be changed here. PyCustomerHub still has to allow the message as well.
    app.own_customers(&c, b.profile.is_none())?;
    let done = customers::change(&app.pool, c.tenant_id, &id, &b, c.clock().now()).await?;
    Ok(Json(json!({"result": done})).into_response())
}

async fn dsr_task(
    State(app): State<App>,
    Query(q): Query<TenantQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Response> {
    signed(
        &app.dsr_secret,
        "PYOUTREACH_DSR_SECRET",
        "x-dsr-signature",
        &headers,
        &body,
    )?;
    // Not the parser's own message: it can quote the personal data it read.
    let task = serde_json::from_slice(&body)
        .map_err(|_| Error::Invalid("the body is not a dsr-task.v1".into()).into_response())?;
    let answer = privacy::handle(&app.intake_at(Clock::default()), q.tenant_id, &task).await;
    Ok(Json(answer.map_err(IntoResponse::into_response)?).into_response())
}

async fn put_consent(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<String>,
    Json(record): Json<Value>,
) -> Reply<consent::Outcomes> {
    let done = consent::put_record(&app.pool, c.tenant_id, &id, &record, c.clock().now()).await?;
    Ok(Json(done))
}
#[derive(Deserialize)]
struct Link {
    customer_id: String,
}
async fn link_subject(
    State(app): State<App>,
    c: Caller,
    Path(subject): Path<String>,
    Json(b): Json<Link>,
) -> Reply<consent::Outcomes> {
    let done = consent::link(&app.pool, c.tenant_id, &subject, &b.customer_id, c.clock().now()).await?;
    Ok(Json(done))
}
async fn privacy_overview(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Reply<Value> {
    Ok(Json(privacy::overview(&app.pool, c.tenant_id, &id).await?))
}
async fn restrict(
    State(app): State<App>,
    c: Caller,
    Path((id, scope)): Path<(String, String)>,
) -> Result<StatusCode, Error> {
    privacy::restrict(&app.pool, c.tenant_id, &id, &[scope], &c.name, c.clock().now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn lift_restriction(
    State(app): State<App>,
    c: Caller,
    Path((id, scope)): Path<(String, String)>,
) -> Result<StatusCode, Error> {
    privacy::lift(&app.pool, c.tenant_id, &id, &scope, &c.name, c.clock().now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn forget_erasure(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Result<StatusCode, Error> {
    privacy::forget_erasure(&app.intake(&c), c.tenant_id, &id, &c.name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn erase(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Result<Response, Error> {
    let n = app.intake(&c).erase_customer(c.tenant_id, &id, &c.name).await?;
    Ok(Json(json!({"result": "erased", "executions": n})).into_response())
}

#[derive(Serialize, sqlx::FromRow)]
struct Limit {
    id: Uuid,
    channel: Option<String>,
    max_messages: i32,
    window_seconds: i64,
}
#[derive(Deserialize)]
struct NewLimit {
    /// Omit to count every channel together.
    channel: Option<Channel>,
    max_messages: i32,
    window_seconds: i64,
}
async fn list_limits(State(app): State<App>, c: Caller) -> Result<Response, Error> {
    let l: Vec<Limit> = sqlx::query_as(
        "SELECT id, channel, max_messages, window_seconds FROM contact_limits WHERE tenant_id=$1 ORDER BY created_at",
    )
    .bind(c.tenant_id)
    .fetch_all(&app.pool)
    .await?;
    Ok(Json(l).into_response())
}
async fn create_limit(State(app): State<App>, c: Caller, Json(b): Json<NewLimit>) -> Result<Response, Error> {
    if b.max_messages < 0 || !(1..=366 * 86_400).contains(&b.window_seconds) {
        return Err(Error::Invalid(
            "max_messages must be 0 or more and window_seconds 1 second to 1 year".into(),
        ));
    }
    let (now, mut tx) = (c.clock().now(), app.pool.begin().await?);
    let l: Limit = sqlx::query_as(
        "INSERT INTO contact_limits VALUES ($1,$2,$3,$4,$5,$6) RETURNING id, channel, max_messages, window_seconds",
    )
    .bind(Uuid::new_v4())
    .bind(c.tenant_id)
    .bind(b.channel.map(Channel::as_str))
    .bind(b.max_messages)
    .bind(b.window_seconds)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    audit(
        &mut tx,
        now,
        c.tenant_id,
        &c.name,
        "contact_limit.create",
        &l.id.to_string(),
        json!(l),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(l)).into_response())
}
async fn delete_limit(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<Response, Error> {
    let (now, mut tx) = (c.clock().now(), app.pool.begin().await?);
    let n = sqlx::query("DELETE FROM contact_limits WHERE tenant_id=$1 AND id=$2")
        .bind(c.tenant_id)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(Error::NotFound("contact limit"));
    }
    audit(
        &mut tx,
        now,
        c.tenant_id,
        &c.name,
        "contact_limit.delete",
        &id.to_string(),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ---- Analytics ----

#[derive(Deserialize)]
struct TagOptions {
    /// `customer` when PyTagShield's `distinct_id` is the customer id.
    identity: Option<String>,
    #[allow(dead_code)]
    sandbox: Option<String>,
}
async fn pytagshield(
    State(app): State<App>,
    c: Caller,
    Query(q): Query<TagOptions>,
    Json(b): Json<TagEvent>,
) -> Reply<Value> {
    let known = match q.identity.as_deref() {
        None | Some("visitor") => false,
        Some("customer") => true,
        Some(_) => return Err(Error::Invalid("identity must be visitor or customer".into())),
    };
    let done = analytics_in::from_pytagshield(&app.intake(&c), c.tenant_id, known, b).await?;
    Ok(Json(done))
}

#[derive(Deserialize)]
struct AnalyticsEvents {
    events: Vec<Value>,
}
async fn analytics_events(
    State(app): State<App>,
    c: Caller,
    headers: HeaderMap,
    Json(b): Json<AnalyticsEvents>,
) -> Reply<analytics_in::Taken> {
    let batch = batch_id(&headers, None)?;
    let origin = format!("api:{}", c.name);
    let done = analytics_in::take(
        &app.pool,
        c.tenant_id,
        &origin,
        batch.as_deref(),
        b.events,
        c.clock().now(),
    )
    .await?;
    Ok(Json(done))
}
#[derive(Deserialize)]
struct BackfillQuery {
    batch_id: Option<String>,
}
/// History or late data, for analytics only. JSON, NDJSON or CSV by its
/// content type; always under a batch id, so it can be taken back.
async fn analytics_backfill(
    State(app): State<App>,
    c: Caller,
    Query(q): Query<BackfillQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply<analytics_in::Backfilled> {
    let batch = batch_id(&headers, q.batch_id)?.ok_or_else(|| {
        Error::Invalid("a backfill needs a batch id (X-Batch-Id or ?batch_id=), so it can be taken back".into())
    })?;
    let kind = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let rows = if kind.starts_with("text/csv") {
        analytics_in::Rows::Csv(&body)
    } else if kind.starts_with("application/x-ndjson") || kind.starts_with("application/jsonl") {
        analytics_in::Rows::Ndjson(&body)
    } else {
        analytics_in::Rows::Json(&body)
    };
    let origin = format!("api:{}", c.name);
    let done = analytics_in::backfill(&app.pool, c.tenant_id, &origin, &batch, rows, c.clock().now()).await?;
    Ok(Json(done))
}
async fn list_goals(State(app): State<App>, c: Caller) -> Reply<Vec<SavedGoal>> {
    Ok(Json(analytics::goals(&app.pool, c.tenant_id).await?))
}
async fn save_goal(
    State(app): State<App>,
    c: Caller,
    Path(key): Path<String>,
    Json(b): Json<Goal>,
) -> Reply<SavedGoal> {
    let now = c.clock().now();
    Ok(Json(
        analytics::save_goal(&app.pool, c.tenant_id, &key, &b, &c.name, now).await?,
    ))
}
async fn delete_goal(State(app): State<App>, c: Caller, Path(key): Path<String>) -> Result<StatusCode, Error> {
    analytics::remove_goal(&app.pool, c.tenant_id, &key, &c.name, c.clock().now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn report(State(app): State<App>, c: Caller, Path(name): Path<String>, Query(p): Query<Params>) -> Reply<Value> {
    let uses_profile = [&p.by, &p.filter].into_iter().flatten().any(|s| s.contains("profile:"));
    if uses_profile && !app.standalone {
        return Err(Error::Invalid(
            "profiles are in PyCustomerHub, not here: group by an audience or an event property instead".into(),
        ));
    }
    Ok(Json(
        analytics::run(&app.pool, c.tenant_id, c.clock().now(), &name, &p).await?,
    ))
}

// ---- Links in email ----

const PIXEL: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";

impl App {
    fn read_link(&self, kind: Kind, token: &str) -> Result<(Uuid, String), Error> {
        let found = self.tracking.as_ref().and_then(|t| t.read(kind, token));
        found.ok_or(Error::NotFound("link"))
    }
    /// Never in the way of the reader: a problem here is only logged.
    async fn note(&self, method: &Method, kind: Kind, message: Uuid, to: &str, machine: bool) {
        // Link checkers ask with HEAD.
        if method == Method::GET {
            if let Err(e) = tracking::record_as(&self.intake_at(Clock::default()), kind, message, to, machine).await {
                tracing::warn!(%message, error = %e, "could not record an email link");
            }
        }
    }
}

async fn clicked(State(app): State<App>, method: Method, Path(token): Path<String>) -> Result<Response, Error> {
    let (message, to) = app.read_link(Kind::Clicked, &token)?;
    app.note(&method, Kind::Clicked, message, &to, false).await;
    let to = header::HeaderValue::from_str(&to).map_err(|_| Error::NotFound("link"))?;
    let headers = [
        (header::LOCATION, to),
        (header::CACHE_CONTROL, header::HeaderValue::from_static("no-store")),
    ];
    Ok((StatusCode::FOUND, headers).into_response())
}
async fn opened(
    State(app): State<App>,
    method: Method,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    let (message, _) = app.read_link(Kind::Opened, &token)?;
    let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok());
    let machine = agent.is_some_and(tracking::loaded_in_advance);
    app.note(&method, Kind::Opened, message, "", machine).await;
    let headers = [(header::CONTENT_TYPE, "image/gif"), (header::CACHE_CONTROL, "no-store")];
    Ok((headers, PIXEL).into_response())
}

fn page(title: &str, body: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
         <meta name=\"robots\" content=\"noindex\"><title>{title}</title>\
         <body style=\"font:18px/1.5 system-ui;max-width:32rem;margin:15vh auto;padding:0 1rem\"><h1>{title}</h1>{body}</body></html>"
    );
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}
/// Mail scanners open every link, so looking at it must not unsubscribe.
async fn unsubscribe_page(State(app): State<App>, Path(token): Path<String>) -> Result<Response, Error> {
    app.read_link(Kind::Unsubscribed, &token)?;
    Ok(page(
        "Unsubscribe",
        "<p>Stop marketing email to this address?</p><form method=\"post\"><button>Unsubscribe</button></form>",
    ))
}
async fn unsubscribe(State(app): State<App>, Path(token): Path<String>) -> Result<Response, Error> {
    let (message, _) = app.read_link(Kind::Unsubscribed, &token)?;
    if !tracking::record(&app.intake_at(Clock::default()), Kind::Unsubscribed, message, "").await? {
        // Erased, or deleted by age: nobody is left to unsubscribe, and saying
        // it was done would be untrue.
        let gone = page(
            "This link no longer works",
            "<p>We no longer have the message it came from. If you still get email from us, use the link in the latest one.</p>",
        );
        return Ok((StatusCode::GONE, gone).into_response());
    }
    Ok(page("Unsubscribed", "<p>You will get no more marketing email.</p>"))
}

// ---- Preferences ----

#[derive(Deserialize)]
struct Retired {
    #[serde(default)]
    retired: bool,
}
async fn list_topics(State(app): State<App>, c: Caller, Query(q): Query<Retired>) -> Reply<Vec<preferences::Topic>> {
    Ok(Json(preferences::topics(&app.pool, c.tenant_id, q.retired).await?))
}
async fn save_topic(
    State(app): State<App>,
    c: Caller,
    Path(key): Path<String>,
    Json(b): Json<preferences::NewTopic>,
) -> Reply<preferences::Topic> {
    Ok(Json(
        preferences::save_topic(&app.pool, c.tenant_id, &key, &b, &c.name, c.clock().now()).await?,
    ))
}
async fn retire_topic(State(app): State<App>, c: Caller, Path(key): Path<String>) -> Result<StatusCode, Error> {
    preferences::retire_topic(&app.pool, c.tenant_id, &key, &c.name, c.clock().now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn get_preferences(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Reply<preferences::Choices> {
    Ok(Json(preferences::choices(&app.pool, c.tenant_id, &id).await?))
}
/// For a CRM or a site's own preference page.
async fn set_preferences(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<String>,
    Json(b): Json<preferences::Choices>,
) -> Reply<preferences::Choices> {
    let source = format!("api:{}", c.name);
    preferences::choose(&app.pool, c.tenant_id, &id, &b, &source, c.clock().now()).await?;
    Ok(Json(preferences::choices(&app.pool, c.tenant_id, &id).await?))
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Who the link was sent to.
async fn link_owner(app: &App, message: Uuid) -> Result<(Uuid, String), Error> {
    // Archived messages too: an unsubscribe link must keep working.
    sqlx::query_as("SELECT tenant_id, customer_id FROM all_messages WHERE id=$1 AND channel='email'")
        .bind(message)
        .fetch_optional(&app.pool)
        .await?
        .ok_or(Error::NotFound("link"))
}

/// The WhatsApp box is shown to those it means something to: the tenant has a
/// number, or the customer already decided.
async fn whatsapp_choice(app: &App, tenant: Uuid, mine: &preferences::Choices) -> Result<Option<bool>, Error> {
    let decided = mine.channels.get("whatsapp").copied();
    let number = decided.is_some() || crate::channels::accounts::get(&app.pool, tenant).await?.is_some();
    // Nobody has agreed by not having been asked.
    Ok(number.then(|| decided.unwrap_or(false)))
}

async fn preference_form(app: &App, tenant: Uuid, customer: &str, note: &str) -> Result<Response, Error> {
    let topics = preferences::topics(&app.pool, tenant, false).await?;
    let mine = preferences::choices(&app.pool, tenant, customer).await?;
    let email = mine.channels.get("email").copied().unwrap_or(true);
    let check = |on: bool| if on { " checked" } else { "" };
    let mut rows = String::new();
    for t in &topics {
        let on = mine.topics.get(&t.key).copied().unwrap_or(!t.opt_in);
        let about = if t.description.is_empty() {
            String::new()
        } else {
            format!("<br><small>{}</small>", escape(&t.description))
        };
        rows.push_str(&format!(
            "<p><label><input type=\"checkbox\" name=\"topic.{}\"{}> {}{about}</label></p>",
            escape(&t.key),
            check(on),
            escape(&t.name)
        ));
    }
    let whatsapp = whatsapp_choice(app, tenant, &mine).await?;
    let more = whatsapp.map_or(String::new(), |on| {
        format!(
            "<p><label><input type=\"checkbox\" name=\"whatsapp\"{}> Marketing on WhatsApp</label></p>",
            check(on)
        )
    });
    let body = format!(
        "{note}<form method=\"post\">{rows}<p><label><input type=\"checkbox\" name=\"email\"{}> Marketing email at all</label></p>\
         {more}<p><button>Save</button></p></form>",
        check(email)
    );
    let title = match whatsapp {
        Some(_) => "Your preferences",
        None => "Your email preferences",
    };
    Ok(page(title, &body))
}

/// Showing the page changes nothing: mail scanners open every link.
async fn preferences_page(State(app): State<App>, Path(token): Path<String>) -> Result<Response, Error> {
    let (message, _) = app.read_link(Kind::Preferences, &token)?;
    let (tenant, customer) = link_owner(&app, message).await?;
    preference_form(&app, tenant, &customer, "").await
}

async fn save_preferences_page(
    State(app): State<App>,
    Path(token): Path<String>,
    axum::Form(form): axum::Form<Vec<(String, String)>>,
) -> Result<Response, Error> {
    let (message, _) = app.read_link(Kind::Preferences, &token)?;
    let (tenant, customer) = link_owner(&app, message).await?;
    let ticked = |name: &str| form.iter().any(|(k, _)| k == name);
    // A box left unticked is not sent, so every topic shown is decided.
    let topics = preferences::topics(&app.pool, tenant, false).await?;
    let mut channels = std::collections::BTreeMap::from([("email".to_string(), ticked("email"))]);
    // Left as it was, the box says nothing new: an answer never given is not
    // written down as a refusal.
    let mine = preferences::choices(&app.pool, tenant, &customer).await?;
    if let Some(before) = whatsapp_choice(&app, tenant, &mine).await? {
        if before != ticked("whatsapp") {
            channels.insert("whatsapp".into(), ticked("whatsapp"));
        }
    }
    let choice = preferences::Choices {
        channels,
        topics: topics
            .iter()
            .map(|t| (t.key.clone(), ticked(&format!("topic.{}", t.key))))
            .collect(),
    };
    let now = Utc::now();
    let changed = preferences::choose(&app.pool, tenant, &customer, &choice, "preference page", now).await?;
    if changed != preferences::Choices::default() {
        let intake = app.intake_at(Clock::default());
        let event = Event {
            event_id: Uuid::new_v4(),
            event_type: "email.preferences".into(),
            customer_id: customer.clone(),
            occurred_at: now,
            data: json!({"message_id": message, "channels": changed.channels, "topics": changed.topics}),
            batch_id: None,
        };
        match intake.event(tenant, event).await {
            Ok(_) | Err(Error::Erased) => {}
            Err(e) => return Err(e),
        }
    }
    preference_form(&app, tenant, &customer, "<p><strong>Saved.</strong></p>").await
}

// ---- Templates and email ----

#[derive(Deserialize)]
struct VersionParam {
    version: Option<i32>,
}
async fn list_templates(State(app): State<App>, c: Caller) -> Reply<Vec<templates::Template>> {
    Ok(Json(templates::list(&app.pool, c.tenant_id).await?))
}
async fn get_template(
    State(app): State<App>,
    c: Caller,
    Path(key): Path<String>,
    Query(q): Query<VersionParam>,
) -> Reply<templates::Template> {
    Ok(Json(templates::get(&app.pool, c.tenant_id, &key, q.version).await?))
}
async fn save_template(
    State(app): State<App>,
    c: Caller,
    Path(key): Path<String>,
    Json(b): Json<NewTemplate>,
) -> Reply<templates::Template> {
    Ok(Json(
        templates::save(&app.pool, c.tenant_id, &key, &b, &c.name, c.clock().now()).await?,
    ))
}
async fn preview_template(Json(b): Json<Preview>) -> Reply<templates::Rendered> {
    Ok(Json(b.run()?))
}
pub(crate) fn only_live(c: &Caller) -> Result<(), Error> {
    match c.sandbox {
        Some(_) => Err(Error::Conflict("a sandbox never sends, so it has no provider".into())),
        None => Ok(()),
    }
}
async fn get_email(State(app): State<App>, c: Caller) -> Reply<esp::Saved> {
    Ok(Json(
        esp::get(&app.pool, c.tenant_id)
            .await?
            .ok_or(Error::NotFound("email provider"))?,
    ))
}
async fn save_email(State(app): State<App>, c: Caller, Json(b): Json<esp::Config>) -> Reply<esp::Saved> {
    only_live(&c)?;
    if (b.track_clicks || b.track_opens) && app.tracking.is_none() {
        return Err(Error::Invalid(
            "counting clicks or opens needs PYOUTREACH_PUBLIC_URL".into(),
        ));
    }
    Ok(Json(esp::save(&app.pool, c.tenant_id, &b, &c.name, Utc::now()).await?))
}
async fn remove_email(State(app): State<App>, c: Caller) -> Result<StatusCode, Error> {
    esp::remove(&app.pool, c.tenant_id, &c.name, Utc::now()).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// What the tenant's email provider reports. Authenticated the provider's own
/// way; the tenant in the address only says whose secret to check against.
async fn email_reports(
    State(app): State<App>,
    Path(tenant): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Error> {
    let refused = || {
        let body = json!({"error": "unknown tenant, or the signature or password is not right"});
        // Amazon SNS sends its password only once asked for it.
        let ask = [(header::WWW_AUTHENTICATE, "Basic realm=\"reports\"")];
        Ok((StatusCode::UNAUTHORIZED, ask, Json(body)).into_response())
    };
    let Some((config, secret)) = feedback::configured(&app.pool, tenant).await? else {
        return refused();
    };
    if !feedback::genuine(&config.provider, &secret, &headers, &body) {
        return refused();
    }
    if matches!(config.provider, esp::Provider::Smtp { .. }) {
        if let Some(url) = feedback::sns_confirmation(&body) {
            let timeout = std::time::Duration::from_secs(10);
            let visit = async {
                let client = crate::studio::check::public_client(&url, timeout).await?;
                let r = client.get(url.clone()).send().await.map_err(|e| e.to_string())?;
                r.error_for_status().map_err(|e| e.to_string())
            };
            return match visit.await {
                Ok(_) => Ok(Json(json!({"confirmed": true})).into_response()),
                Err(e) => Err(Error::Conflict(format!("could not confirm the subscription: {e}"))),
            };
        }
    }
    let reports = feedback::parse(&config.provider, &body).map_err(Error::Invalid)?;
    let own = app.tracking.as_ref().map(Tracking::base);
    let intake = app.intake_at(Clock::default());
    let taken = feedback::take(&intake, tenant, config.provider.name(), own, reports).await?;
    Ok(Json(json!(taken)).into_response())
}

#[derive(Deserialize)]
struct ListLimit {
    limit: Option<i64>,
}
#[derive(Deserialize)]
struct Addresses {
    addresses: Vec<String>,
    #[serde(default)]
    reason: String,
}
async fn list_suppressed(
    State(app): State<App>,
    c: Caller,
    Query(q): Query<ListLimit>,
) -> Reply<Vec<feedback::Suppressed>> {
    Ok(Json(
        feedback::list(&app.pool, c.tenant_id, q.limit.unwrap_or(100)).await?,
    ))
}
async fn add_suppressed(State(app): State<App>, c: Caller, Json(b): Json<Addresses>) -> Reply<Value> {
    let n = feedback::add(
        &app.pool,
        c.tenant_id,
        &b.addresses,
        &b.reason,
        &c.name,
        c.clock().now(),
    )
    .await?;
    Ok(Json(json!({"added": n})))
}
async fn remove_suppressed(State(app): State<App>, c: Caller, Json(b): Json<Addresses>) -> Reply<Value> {
    let n = feedback::remove(&app.pool, c.tenant_id, &b.addresses, &c.name, c.clock().now()).await?;
    Ok(Json(json!({"removed": n})))
}

// ---- Audiences ----

async fn list_audiences(State(app): State<App>, c: Caller) -> Reply<Vec<audiences::Audience>> {
    Ok(Json(audiences::list(&app.pool, c.tenant_id).await?))
}
async fn get_audience(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Reply<audiences::Audience> {
    Ok(Json(audiences::get(&app.pool, c.tenant_id, &id).await?))
}
async fn rename_audience(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<String>,
    Json(b): Json<Name>,
) -> Reply<audiences::Audience> {
    Ok(Json(audiences::rename(&app.pool, c.tenant_id, &id, &b.name).await?))
}
/// JSON with `customer_ids`, or a CSV body with the options in the query.
async fn import_audience(
    State(app): State<App>,
    c: Caller,
    Query(q): Query<Map<String, Value>>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply<audiences::ImportReport> {
    let kind = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let bad = |e: serde_json::Error| Error::Invalid(e.to_string());
    let import: audiences::Import = if kind.starts_with("text/csv") {
        // Query values are text; the options are flags or text.
        let options: Map<String, Value> = q
            .into_iter()
            .filter(|(k, _)| k != "sandbox")
            .map(|(k, v)| match v.as_str() {
                Some("true") => (k, json!(true)),
                Some("false") => (k, json!(false)),
                _ => (k, v),
            })
            .collect();
        let mut import: audiences::Import = serde_json::from_value(Value::Object(options)).map_err(bad)?;
        import.customer_ids = audiences::read_csv(&body)?;
        import
    } else {
        serde_json::from_slice(&body).map_err(bad)?
    };
    Ok(Json(
        app.intake(&c).import_audience(c.tenant_id, import, &c.name).await?,
    ))
}
async fn retire_audience(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<String>,
    Json(b): Json<audiences::Retire>,
) -> Reply<Value> {
    Ok(Json(
        audiences::retire(&app.pool, c.tenant_id, &id, &b, &c.name, c.clock().now()).await?,
    ))
}
async fn reactivate_audience(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Reply<audiences::Audience> {
    Ok(Json(
        audiences::reactivate(&app.pool, c.tenant_id, &id, &c.name, c.clock().now()).await?,
    ))
}

// ---- Data quality ----

async fn get_settings(State(app): State<App>, c: Caller) -> Reply<Settings> {
    Ok(Json(quality::settings(&app.pool, c.tenant_id).await?))
}
async fn save_settings(State(app): State<App>, c: Caller, Json(b): Json<Settings>) -> Reply<Settings> {
    quality::save_settings(&app.pool, c.tenant_id, &b, &c.name, c.clock().now()).await?;
    Ok(Json(b))
}
async fn list_contracts(State(app): State<App>, c: Caller) -> Reply<Vec<quality::Contract>> {
    Ok(Json(quality::contracts(&app.pool, c.tenant_id).await?))
}
#[derive(Deserialize)]
struct Fields {
    fields: Vec<Field>,
}
async fn save_contract(
    State(app): State<App>,
    c: Caller,
    Path(event_type): Path<String>,
    Json(b): Json<Fields>,
) -> Result<StatusCode, Error> {
    quality::save_contract(&app.pool, c.tenant_id, &event_type, &b.fields, &c.name, c.clock().now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn delete_contract(
    State(app): State<App>,
    c: Caller,
    Path(event_type): Path<String>,
) -> Result<StatusCode, Error> {
    quality::delete_contract(&app.pool, c.tenant_id, &event_type, &c.name, c.clock().now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
struct QuarantineFilter {
    status: Option<String>,
    limit: Option<i64>,
}
async fn list_quarantine(
    State(app): State<App>,
    c: Caller,
    Query(q): Query<QuarantineFilter>,
) -> Reply<Vec<quality::Quarantined>> {
    let status = q.status.as_deref().unwrap_or("open");
    Ok(Json(
        quality::list_quarantine(&app.pool, c.tenant_id, status, q.limit.unwrap_or(100)).await?,
    ))
}
async fn get_quarantined(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<quality::Quarantined> {
    Ok(Json(quality::quarantined(&app.pool, c.tenant_id, id).await?))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    /// The corrected item; leave out to release it as it came.
    payload: Option<Value>,
    /// Release it although the checks still object.
    #[serde(default)]
    force: bool,
}
async fn release(State(app): State<App>, c: Caller, Path(id): Path<Uuid>, Json(b): Json<Release>) -> Reply<Value> {
    Ok(Json(
        app.intake(&c)
            .release(c.tenant_id, id, b.payload, b.force, &c.name)
            .await?,
    ))
}
async fn discard(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<StatusCode, Error> {
    app.intake(&c).discard(c.tenant_id, id, &c.name).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn cancel_batch(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Reply<Value> {
    Ok(Json(app.intake(&c).cancel_batch(c.tenant_id, &id, &c.name).await?))
}
async fn data_health(State(app): State<App>, c: Caller) -> Reply<Value> {
    Ok(Json(quality::health(&app.pool, c.tenant_id, c.clock().now()).await?))
}

// ---- Sandboxes ----

async fn list_sandboxes(State(app): State<App>, c: Caller) -> Reply<Vec<sandbox::Sandbox>> {
    Ok(Json(sandbox::list(&app.pool, c.tenant_id).await?))
}
async fn create_sandbox(State(app): State<App>, c: Caller, Json(b): Json<Name>) -> Result<Response, Error> {
    let s = sandbox::create(&app.pool, c.tenant_id, &b.name, &c.name).await?;
    Ok((StatusCode::CREATED, Json(s)).into_response())
}
async fn get_sandbox(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Reply<sandbox::Sandbox> {
    Ok(Json(sandbox::get(&app.pool, c.tenant_id, id).await?))
}
async fn delete_sandbox(State(app): State<App>, c: Caller, Path(id): Path<Uuid>) -> Result<StatusCode, Error> {
    sandbox::remove(&app.pool, c.tenant_id, id, &c.name).await?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
struct Advance {
    /// 0 runs whatever is due now.
    #[serde(default)]
    seconds: i64,
}
async fn advance_sandbox(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    Json(b): Json<Advance>,
) -> Reply<sandbox::Advanced> {
    Ok(Json(sandbox::advance(&app.pool, c.tenant_id, id, b.seconds).await?))
}
async fn save_test_customer(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    Json(b): Json<TestCustomer>,
) -> Result<StatusCode, Error> {
    sandbox::get(&app.pool, c.tenant_id, id).await?;
    sandbox::save_customer(&app.pool, id, &b).await?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
struct JourneyId {
    journey_id: Uuid,
}
async fn copy_journey(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    Json(b): Json<JourneyId>,
) -> Result<Response, Error> {
    let j = sandbox::copy_in(&app.pool, c.tenant_id, id, b.journey_id, &c.name).await?;
    Ok((StatusCode::CREATED, Json(j)).into_response())
}
#[derive(Deserialize)]
struct PromoteBody {
    journey_id: Uuid,
    #[serde(flatten)]
    how: Promote,
}
async fn promote(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    Json(b): Json<PromoteBody>,
) -> Reply<sandbox::Promoted> {
    Ok(Json(
        sandbox::promote(&app.pool, c.tenant_id, id, b.journey_id, &b.how, &c.name).await?,
    ))
}

// ---- Push ----

#[derive(Deserialize)]
struct CustomerId {
    customer_id: String,
}
/// Called by the customer's backend for the user who is signed in there.
async fn client_token(State(app): State<App>, c: Caller, Json(b): Json<CustomerId>) -> Reply<Value> {
    if c.sandbox.is_some() {
        return Err(Error::Conflict(
            "a sandbox never sends push, so it has no devices".into(),
        ));
    }
    let mut problems = vec![];
    quality::check_customer_id(&b.customer_id, &mut problems);
    if let Some(p) = problems.pop() {
        return Err(Error::Invalid(p.message));
    }
    let (token, expires_at) = push::client_token(app.client_secret()?, c.tenant_id, &b.customer_id);
    Ok(Json(json!({"token": token, "expires_at": expires_at})))
}
async fn list_devices(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Reply<Vec<push::Device>> {
    Ok(Json(push::devices(&app.pool, c.tenant_id, &id).await?))
}
#[derive(Deserialize)]
struct BestTimeQuery {
    timezone: Option<String>,
    #[serde(default)]
    within_hours: Option<u32>,
    #[serde(default)]
    days: crate::sendtime::Days,
    #[serde(default)]
    goal: crate::sendtime::Goal,
    channel: Option<Channel>,
}
/// When this customer usually reacts, and when a `best_time` wait starting
/// now would send.
async fn best_time(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<String>,
    Query(q): Query<BestTimeQuery>,
) -> Reply<Value> {
    let profile = app
        .profiles
        .profile(c.tenant_id, &id)
        .await
        .map_err(|e| Error::Invalid(format!("{e:#}")))?;
    let mut w = crate::timing::Wait {
        timezone: q.timezone,
        best_time: Some(crate::sendtime::BestTime {
            within_hours: q.within_hours.unwrap_or(24),
            avoid_hours: vec![],
            days: q.days,
            goal: q.goal,
        }),
        ..Default::default()
    };
    if let Some(p) = w.problems().first() {
        return Err(Error::Invalid(p.clone()));
    }
    let root = json!({"customer": crate::templates::customer(&id, &profile)});
    let zone = w.zone(&root);
    let now = c.clock().now();
    let channel = q.channel.map(Channel::as_str);
    let hours = crate::sendtime::hours(&app.pool, c.tenant_id, &id, zone, channel, q.goal, now).await?;
    let (ends, why) = w.ends_best(&root, now, &hours, |_| true);
    w.best_time = None;
    let next = match ends {
        crate::timing::Ends::At(t) => json!(t),
        crate::timing::Ends::NoDate(_) => Value::Null,
    };
    Ok(Json(json!({
        "customer_id": id, "zone": zone.name(), "basis": hours.basis(),
        "own": hours.own, "everyone": hours.everyone, "shares": hours.shares(),
        "weekday": {"own": hours.own_by_day[0], "everyone": hours.everyone_by_day[0], "shares": hours.shares_on(0)},
        "weekend": {"own": hours.own_by_day[1], "everyone": hours.everyone_by_day[1], "shares": hours.shares_on(1)},
        "next_send": next, "why": why["best_time"],
    })))
}
async fn client_config(State(app): State<App>) -> Json<Value> {
    Json(json!({"vapid_public_key": app.vapid_public_key}))
}
pub(crate) fn client(app: &App, headers: &HeaderMap) -> Result<push::ClientToken, Response> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "))
        .zip(app.client_secret.as_deref())
        .and_then(|(token, secret)| push::read_client_token(secret, token.trim()))
        .ok_or_else(|| {
            let body = json!({"error": "the client token is missing, invalid or expired"});
            (StatusCode::UNAUTHORIZED, Json(body)).into_response()
        })
}
async fn register_device(
    State(app): State<App>,
    headers: HeaderMap,
    Json(b): Json<push::Registration>,
) -> Result<Response, Response> {
    let who = client(&app, &headers)?;
    let device = push::register(&app.pool, &app.push_hosts, &who, &b)
        .await
        .map_err(IntoResponse::into_response)?;
    Ok(Json(device).into_response())
}
async fn unregister_device(
    State(app): State<App>,
    headers: HeaderMap,
    Json(b): Json<push::Registration>,
) -> Result<Response, Response> {
    let who = client(&app, &headers)?;
    push::unregister(&app.pool, &who, b.platform, &b.token)
        .await
        .map_err(IntoResponse::into_response)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
async fn push_receipt(State(app): State<App>, Json(b): Json<push::Receipt>) -> Result<StatusCode, Error> {
    push::receipt(&app.intake_at(Clock::default()), app.client_secret()?, &b).await?;
    Ok(StatusCode::NO_CONTENT)
}
