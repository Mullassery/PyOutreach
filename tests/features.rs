//! Data safeguards, audiences, sandboxes, providers and the HTTP API, against
//! a real Postgres and, for providers, real HTTP and SMTP connections.

mod support;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use chrono::{DateTime, Duration, Timelike, Utc};
use pyoutreach::api::{router, App};
use pyoutreach::auth::Keys;
use pyoutreach::customers::Standalone;
use pyoutreach::esp::{self, Config, Email};
use pyoutreach::graph::Channel;
use pyoutreach::hub::WebhookSender;
use pyoutreach::outbox::Outbox;
use pyoutreach::push::{self, Apns, Fcm, Push, Senders, WebPush, WEB_PUSH_HOSTS};
use pyoutreach::runner::Scope;
use pyoutreach::squid::Workspaces;
use pyoutreach::templates::{self, NewTemplate};
use pyoutreach::tracking::Tracking;
use pyoutreach::{sandbox, Error};
use serde_json::{json, Value};
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

const SQUID_WORKSPACE: &str = "0d9a3f66-52a7-4c0e-9f59-2d2c1f4f8e10";
const SQUID_SECRET: &str = "squid-signing-secret";
const ADMIN: &str = "admin-key-for-tests";
const INGEST: &str = "ingest-key-for-tests";
const READER: &str = "reader-key-for-tests";
const DESIGNER: &str = "designer-key-for-tests";
const HUB_SECRET: &str = "hub-signing-secret";
const CLIENT_SECRET: &str = "client-secret-for-tests-0123456789";

struct Http {
    w: World,
    base: String,
    http: reqwest::Client,
    server: tokio::task::AbortHandle,
}

impl Drop for Http {
    /// The server holds a clone of the test's pool: stop it with the test,
    /// so the pool closes and sqlx can drop the database.
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Http {
    async fn start(pool: PgPool) -> Self {
        Self::start_with(pool, None).await
    }
    /// Test email goes to `email_base` instead of the real providers.
    async fn start_with(pool: PgPool, email_base: Option<String>) -> Self {
        let w = World::new(pool.clone());
        let key = |name: &str, tenant, role: &str| json!({"name": name, "tenant_id": tenant, "role": role});
        let keys = json!({
            ADMIN: key("ops", w.tenant, "admin"), INGEST: key("warehouse", w.tenant, "ingest"),
            READER: key("viewer", w.tenant, "read_only"), DESIGNER: key("dee", w.tenant, "designer"), "someone-elses-key-123": key("other", Uuid::new_v4(), "admin"),
        });
        let squid =
            json!({SQUID_WORKSPACE: {"tenant_id": w.tenant, "secrets": ["an-older-squid-secret", SQUID_SECRET]}});
        let app = App {
            pool: w.pool.clone(),
            keys: Keys::parse(&keys.to_string()).unwrap(),
            hub_secret: Some(HUB_SECRET.into()),
            consent_secret: None,
            tag_salt: None,
            dsr_secret: None,
            client_secret: Some(CLIENT_SECRET.into()),
            push_hosts: WEB_PUSH_HOSTS.iter().map(|h| h.to_string()).collect(),
            vapid_public_key: Some("vapid".into()),
            standalone: true,
            squid: Arc::new(Workspaces::parse(&squid.to_string()).unwrap()),
            tracking: Some(tracking()),
            profiles: Arc::new(Standalone(w.pool.clone())),
            email: {
                let mut e = Email::default();
                e.api_base = email_base;
                e
            },
            whatsapp: w.whatsapp(None).provider,
            hub: None,
            assistant_url: None,
            metrics_token: Some("metrics-token".into()),
            live: Default::default(),
            connect: Default::default(),
        };
        let (base, server) = serve_until_dropped(router(app)).await;
        Http {
            w,
            base,
            http: reqwest::Client::new(),
            server,
        }
    }
    async fn call(&self, key: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
        self.send(self.request(method, path).bearer_auth(key).json(&body)).await
    }
    fn request(&self, method: &str, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
    }
    async fn send(&self, r: reqwest::RequestBuilder) -> (u16, Value) {
        let r = r.send().await.unwrap();
        (
            r.status().as_u16(),
            serde_json::from_str(&r.text().await.unwrap()).unwrap_or(Value::Null),
        )
    }
    /// Expects success.
    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, reply) = self.call(ADMIN, method, path, body).await;
        assert!(status < 300, "{method} {path}: {status} {reply}");
        reply
    }
    async fn hub(&self, message: Value, secret: &str, at: i64) -> (u16, Value) {
        use hmac::Mac;
        let (body, id, at) = (message.to_string(), Uuid::new_v4().to_string(), at.to_string());
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{id}.{at}.{body}").as_bytes());
        let r = self
            .request("POST", "/v1/webhooks/pycustomerhub")
            .header("x-pch-delivery", id)
            .header("x-pch-timestamp", at)
            .header("x-pch-signature-version", "v1")
            .header(
                "x-pch-signature",
                format!("sha256={}", hex::encode(mac.finalize().into_bytes())),
            )
            .body(body);
        self.send(r).await
    }
}

fn tracking() -> Tracking {
    Tracking::new("https://go.example", CLIENT_SECRET).unwrap()
}

async fn serve(r: Router) -> String {
    serve_until_dropped(r).await.0
}
async fn serve_until_dropped(r: Router) -> (String, tokio::task::AbortHandle) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
    (base, server.abort_handle())
}

fn simple(event: &str) -> Value {
    on(event, "mail", json!([msg("mail", "email", "end"), end()]))
}
fn audience_journey(audience: &str) -> Value {
    json!({"trigger": {"kind": "audience_entered", "audience_id": audience}, "entry": "d",
        "nodes": [{"id": "d", "kind": "delay", "seconds": 60, "next": "end"}, end()]})
}

// ---- Wrong data ----

#[sqlx::test]
async fn wrong_events_are_quarantined_and_can_be_fixed(pool: PgPool) {
    let h = Http::start(pool).await;
    h.w.publish("j", simple("order")).await;
    let fields = json!({"fields": [
        {"path": ["total"], "type": "number", "required": true, "min": 0},
        {"path": ["currency"], "type": "string", "one_of": ["EUR", "USD"]}]});
    h.ok("PUT", "/v1/event-contracts/order", fields).await;
    let now = Utc::now();
    let event = |customer: &str, at, data| json!({"event_id": Uuid::new_v4(), "event_type": "order", "customer_id": customer, "occurred_at": at, "data": data});
    for (body, code) in [
        (event("null", now, json!({"total": 1})), "customer_id"),
        (event("ann@example.com", now, json!({"total": 1})), "customer_id"),
        (event(" ann", now, json!({"total": 1})), "customer_id"),
        (event("ann\u{0}", now, json!({"total": 1})), "customer_id"),
        (event("ann", now, json!({})), "missing_field"),
        (event("ann", now, json!({"total": "12"})), "wrong_type"),
        (event("ann", now, json!({"total": -1})), "out_of_range"),
        (event("ann", now, json!({"total": 1, "currency": "XXX"})), "not_allowed"),
        (event("ann", now, json!([1])), "data"),
        (event("ann", now - Duration::days(400), json!({"total": 1})), "too_old"),
        (event("ann", now + Duration::days(1), json!({"total": 1})), "in_future"),
    ] {
        let (status, r) = h.call(INGEST, "POST", "/v1/events", body).await;
        assert_eq!(
            (status, r["status"].as_str()),
            (202, Some("quarantined")),
            "{code}: {r}"
        );
        assert_eq!(r["problems"][0]["code"], code);
    }
    let spoof = json!({"event_id": Uuid::new_v4(), "event_type": "audience.entered", "customer_id": "ann", "data": {"audience_id": "vip"}});
    assert_eq!(
        h.call(INGEST, "POST", "/v1/events", spoof).await.0,
        202,
        "audience changes cannot be faked as events"
    );
    let started: i64 = sqlx::query_scalar("SELECT count(*) FROM executions")
        .fetch_one(&h.w.pool)
        .await
        .unwrap();
    assert_eq!(started, 0);

    // Sending it again neither applies nor duplicates it.
    let mut bad = event("ann", now, json!({"total": "12"}));
    let id = h.call(INGEST, "POST", "/v1/events", bad.clone()).await.1["quarantine_id"].clone();
    assert_eq!(
        h.call(INGEST, "POST", "/v1/events", bad.clone()).await.1["quarantine_id"],
        id
    );
    let path = format!("/v1/quarantine/{}/release", id.as_str().unwrap());
    assert_eq!(h.call(ADMIN, "POST", &path, json!({})).await.0, 422, "still wrong");
    assert_eq!(h.call(INGEST, "POST", &path, json!({})).await.0, 403);
    bad["data"]["total"] = json!(12);
    let r = h.ok("POST", &path, json!({"payload": bad})).await;
    assert_eq!(r["entries"][0]["result"], "entered");
    assert_eq!(h.call(ADMIN, "POST", &path, json!({})).await.0, 409, "only once");

    let health = h.ok("GET", "/v1/data-health", json!({})).await;
    assert_eq!(
        health["accepted_last_24h"][0],
        json!({"event_type": "order", "count": 1, "last_received_at": health["accepted_last_24h"][0]["last_received_at"]})
    );
    assert!(!health["quarantined_by_source"]["warehouse"]
        .as_array()
        .unwrap()
        .is_empty());

    // A placeholder id is refused even when forced.
    let open = h.ok("GET", "/v1/quarantine", json!({})).await;
    let null = open
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["customer_id"] == "null")
        .unwrap();
    let path = format!("/v1/quarantine/{}/release", null["id"].as_str().unwrap());
    assert_eq!(h.call(ADMIN, "POST", &path, json!({"force": true})).await.0, 422);
    h.ok("POST", &path.replace("release", "discard"), json!({})).await;

    h.ok("PUT", "/v1/settings", json!({"unknown_events": "quarantine"}))
        .await;
    let odd = json!({"event_id": Uuid::new_v4(), "event_type": "ordr", "customer_id": "ann"});
    assert_eq!(
        h.call(INGEST, "POST", "/v1/events", odd).await.1["problems"][0]["code"],
        "unknown_event"
    );
}

#[sqlx::test]
async fn a_bad_load_is_braked_and_can_be_undone(pool: PgPool) {
    let h = Http::start(pool).await;
    let mut g = simple("signup");
    g["entry_limit"] = json!({"max_entries": 3, "window_seconds": 3600});
    h.w.publish("limited", g).await;
    h.w.publish(
        "open",
        on(
            "signup",
            "d",
            json!([{"id": "d", "kind": "delay", "seconds": 60, "next": "end"}, end()]),
        ),
    )
    .await;
    let mut tasks = vec![];
    for i in 0..10 {
        let body = json!({"event_id": Uuid::new_v4(), "event_type": "signup", "customer_id": format!("c{i}")});
        let r = h
            .request("POST", "/v1/events")
            .bearer_auth(INGEST)
            .header("x-batch-id", "monday-load")
            .json(&body);
        tasks.push(tokio::spawn(r.send()));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap().unwrap().status(), 200);
    }
    let held = h.ok("GET", "/v1/quarantine", json!({})).await;
    assert_eq!(held.as_array().unwrap().len(), 7, "3 in, 7 held, even in parallel");
    let path = format!("/v1/quarantine/{}/release", held[0]["id"].as_str().unwrap());
    assert_eq!(h.ok("POST", &path, json!({})).await["result"], "entered");

    h.w.runner().run_due(1).await.unwrap();
    h.w.outbox().deliver_due(1).await.unwrap();
    let sent = h.w.sent().len();
    let r = h.ok("POST", "/v1/batches/monday-load/cancel", json!({})).await;
    assert_eq!(r["messages_already_sent"], sent);
    h.w.later(Duration::days(2)).await;
    assert_eq!(h.w.sent().len(), sent, "nothing more goes out");
    let active: i64 = sqlx::query_scalar("SELECT count(*) FROM executions WHERE finished_at IS NULL")
        .fetch_one(&h.w.pool)
        .await
        .unwrap();
    assert_eq!(active, 0);
    assert_eq!(h.call(ADMIN, "POST", "/v1/batches/nope/cancel", json!({})).await.0, 404);
}

// ---- Audiences ----

#[sqlx::test]
async fn audiences_are_imported_reused_and_retired(pool: PgPool) {
    let h = Http::start(pool).await;
    let csv = |query: &str, body: &str| {
        let r = h.request("POST", &format!("/v1/audiences/import?audience_id=vip&{query}"));
        h.send(
            r.bearer_auth(ADMIN)
                .header("content-type", "text/csv; charset=utf-8")
                .body(body.to_string()),
        )
    };
    let list = "\u{feff}Profile_ID,email\nc1,a@x.example\nc2,\nc2,\nnull,\nc3,b@x.example\n";
    let (_, r) = csv("dry_run=true", list).await;
    assert_eq!(
        (
            &r["to_add"],
            &r["duplicates"],
            &r["invalid"],
            &r["invalid_rows"][0]["row"]
        ),
        (&json!(3), &json!(1), &json!(1), &json!(4))
    );
    assert_eq!(
        h.ok("GET", "/v1/audiences", json!({})).await,
        json!([]),
        "a dry run changes nothing"
    );
    assert_eq!(csv("", list).await.0, 422, "bad rows stop the import");

    // One audience, three journeys: two start from it, one tests for it.
    for name in ["welcome", "survey"] {
        h.w.publish(name, audience_journey("vip")).await;
    }
    h.w.publish("perk", on("visit", "c", json!([
        {"id": "c", "kind": "condition", "condition": {"in_audience": {"audience_id": "vip"}}, "if_true": "yes", "if_false": "end"},
        {"id": "yes", "kind": "exit", "reason": "vip"}, end()]))).await;
    let (_, r) = csv("name=VIPs&skip_invalid=true", list).await;
    assert_eq!(
        (&r["to_add"], &r["journeys_started"]),
        (&json!(3), &json!(0)),
        "importing starts nothing unless asked"
    );
    let (_, r) = csv("start_journeys=true", "customer_id\nc3\nc4\n").await;
    assert_eq!(
        (&r["to_add"], &r["already_members"], &r["journeys_started"]),
        (&json!(1), &json!(1), &json!(2))
    );

    let a = h.ok("GET", "/v1/audiences/vip", json!({})).await;
    assert_eq!(
        (&a["members"], &a["origin"], &a["name"]),
        (&json!(4), &json!("import"), &json!("VIPs"))
    );
    let users: Vec<_> = a["used_by"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["name"].clone())
        .collect();
    assert_eq!(users, ["perk", "survey", "welcome"]);
    let reason = || async {
        let id = entered(&h.w.event("c1", "visit", json!({})).await);
        h.w.settle().await;
        h.w.look(id).await.execution.exit_reason
    };
    assert_eq!(reason().await.as_deref(), Some("vip"));

    // Replacing: a truncated file must not empty the audience.
    assert_eq!(csv("mode=replace", "customer_id\nc1\n").await.0, 409);
    let (_, r) = csv("mode=replace&confirm_removals=true", "customer_id\nc1\nc9\n").await;
    assert_eq!((&r["to_add"], &r["to_remove"]), (&json!(1), &json!(3)));

    // A sync may not write to an uploaded list, nor an upload to a synced one.
    let row = |a: &str, kind: &str| json!({"audience_id": a, "profile_id": "c5", "kind": kind, "created_at": Utc::now(), "email": "secret@x.example"});
    let sync = "/v1/sources/pyreverseetl/audience-changes";
    assert_eq!(h.call(INGEST, "POST", sync, row("vip", "entered")).await.0, 202);
    assert_eq!(
        h.call(INGEST, "POST", sync, row("synced", "entered")).await.1["result"],
        "changed"
    );
    let import = json!({"audience_id": "synced", "customer_ids": ["c1"]});
    assert_eq!(
        h.call(ADMIN, "POST", "/v1/audiences/import", import.clone()).await.0,
        409
    );
    assert_eq!(h.call(INGEST, "POST", "/v1/audiences/import", import).await.0, 403);

    // Retiring.
    let retire = "/v1/audiences/vip/retire";
    let (status, r) = h.call(ADMIN, "POST", retire, json!({})).await;
    assert!(
        status == 409 && r["error"].as_str().unwrap().contains("perk, survey, welcome"),
        "{r}"
    );
    let r = h
        .ok("POST", retire, json!({"force": true, "cancel_executions": true}))
        .await;
    assert_eq!(r["executions_cancelled"], 2);
    assert_eq!(reason().await, None, "a retired audience has no members");
    assert_eq!(csv("", "customer_id\nc8\n").await.0, 409);
    let j = h.w.journeys().create("late", &audience_journey("vip")).await.unwrap();
    assert!(matches!(h.w.journeys().publish(j.id).await, Err(Error::Issues(i)) if i[0].code == "audience"));
    h.ok("POST", "/v1/audiences/synced/retire", json!({})).await;
    assert_eq!(
        h.call(INGEST, "POST", sync, row("synced", "exited")).await.1["result"],
        "retired"
    );
    h.ok("POST", "/v1/audiences/vip/reactivate", json!({})).await;
    assert_eq!(reason().await.as_deref(), Some("vip"), "membership was kept");

    let stored: String = sqlx::query_scalar("SELECT string_agg(payload::text, '') FROM quarantine")
        .fetch_one(&h.w.pool)
        .await
        .unwrap();
    assert!(!stored.contains("secret@"), "extra columns are never stored");
}

// ---- Sandboxes ----

#[sqlx::test]
async fn journeys_are_rehearsed_in_a_sandbox_and_promoted(pool: PgPool) {
    let h = Http::start(pool).await;
    let template = |key: &str, subject: &str| {
        let body = json!({"channel": "email", "subject": subject, "body": "<p>Hi {{ profile[\"core/person@1.0\"].first_name }}</p>"});
        (format!("/v1/templates/{key}"), body)
    };
    let (path, body) = template("hello", "First");
    h.ok("PUT", &path, body).await;
    h.ok("PUT", "/v1/settings", json!({"require_sandbox": true})).await;
    h.ok(
        "POST",
        "/v1/contact-limits",
        json!({"channel": "email", "max_messages": 1, "window_seconds": 86400}),
    )
    .await;
    let graph = on(
        "signup",
        "wait",
        json!([
        {"id": "wait", "kind": "delay", "seconds": 14 * 86400, "next": "hello"},
        msg("hello", "email", "again"), msg("again", "email", "end"), end()]),
    );
    let mut graph = graph;
    graph["nodes"][2]["template"] = json!("hello");
    let live = h
        .ok("POST", "/v1/journeys", json!({"name": "onboarding", "graph": graph}))
        .await;
    let live_id = live["id"].as_str().unwrap().to_string();
    let publish = format!("/v1/journeys/{live_id}/publish");
    assert_eq!(
        h.call(ADMIN, "POST", &publish, json!({})).await.0,
        409,
        "this tenant requires a rehearsal"
    );

    let s = h.ok("POST", "/v1/sandboxes", json!({"name": "plan"})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let in_sandbox = |method: &str, path: &str, body: Value| {
        let r = h
            .request(method, path)
            .bearer_auth(ADMIN)
            .header("x-sandbox", &s)
            .json(&body);
        h.send(r)
    };
    let copy = h
        .ok(
            "POST",
            &format!("/v1/sandboxes/{s}/copy-journey"),
            json!({"journey_id": live_id}),
        )
        .await;
    let id = copy["id"].as_str().unwrap().to_string();
    let promote = format!("/v1/sandboxes/{s}/promote");
    let body = json!({"journey_id": id});
    assert_eq!(
        h.call(ADMIN, "POST", &promote, body.clone()).await.0,
        409,
        "not published in the sandbox"
    );
    // The sandbox edits its own copy of the template.
    let (path, changed) = template("hello", "Rehearsed");
    assert_eq!(in_sandbox("PUT", &path, changed).await.1["version"], 2);
    assert_eq!(
        in_sandbox("POST", &format!("/v1/journeys/{id}/publish"), json!({}))
            .await
            .0,
        200
    );
    assert_eq!(
        h.call(ADMIN, "POST", &promote, body.clone()).await.0,
        409,
        "not rehearsed"
    );

    for (c, profile, out) in [
        ("ann", json!({"core/person@1.0": {"first_name": "Ann"}}), json!([])),
        ("bob", json!({}), json!(["email"])),
    ] {
        let c = json!({"customer_id": c, "profile": profile, "opted_out": out});
        h.ok("POST", &format!("/v1/sandboxes/{s}/customers"), c).await;
    }
    let mut runs = vec![];
    for c in ["ann", "bob"] {
        let (_, r) = in_sandbox(
            "POST",
            "/v1/events",
            json!({"event_id": Uuid::new_v4(), "event_type": "signup", "customer_id": c}),
        )
        .await;
        runs.push(r["entries"][0]["execution_id"].as_str().unwrap().to_string());
    }
    // Live workers must not see any of it, however late it is.
    h.w.later(Duration::days(60)).await;
    let status = |id: String| async move { in_sandbox("GET", &format!("/v1/executions/{id}"), json!({})).await.1 };
    assert_eq!(status(runs[0].clone()).await["status"], "pending");
    assert_eq!(
        h.call(ADMIN, "GET", &format!("/v1/executions/{}", runs[0]), json!({}))
            .await
            .0,
        404
    );
    assert_eq!(
        h.call(ADMIN, "POST", &format!("/v1/executions/{}/cancel", runs[0]), json!({}))
            .await
            .0,
        404
    );

    let advance = format!("/v1/sandboxes/{s}/advance");
    h.ok("POST", &advance, json!({"seconds": 13 * 86400})).await;
    assert_eq!(status(runs[0].clone()).await["status"], "waiting");
    assert_eq!(
        h.ok("POST", &advance, json!({"seconds": 2 * 86400})).await["reached"],
        true
    );
    let ann = status(runs[0].clone()).await;
    assert_eq!(ann["status"], "completed");
    assert_eq!(ann["messages"][0]["rendered"]["subject"], "Rehearsed");
    assert_eq!(ann["messages"][0]["rendered"]["body"], "<p>Hi Ann</p>");
    assert_eq!(
        ann["messages"][1]["detail"]["reason"], "contact_limit",
        "live's limits apply in the rehearsal"
    );
    assert_eq!(
        status(runs[1].clone()).await["messages"][0]["detail"]["reason"],
        "consent"
    );
    assert!(h.w.sent().is_empty(), "nothing left the sandbox");

    let r = h.ok("POST", &promote, body.clone()).await;
    assert_eq!(
        (r["journey_id"].as_str(), &r["version"], &r["templates"]),
        (Some(live_id.as_str()), &json!(1), &json!(["hello"]))
    );
    assert!(r["warnings"][0].as_str().unwrap().contains("signup"), "{r}");
    let v = &h
        .ok("GET", &format!("/v1/journeys/{live_id}/versions"), json!({}))
        .await[0];
    assert_eq!((&v["graph"], &v["template_versions"]["hello"]), (&graph, &json!(2)));

    // Live customers now get exactly what was rehearsed, whatever happens to the template later.
    let (path, later) = template("hello", "Edited afterwards");
    h.ok("PUT", &path, later).await;
    *h.w.fake.profile.lock().unwrap() = json!({"core/person@1.0": {"first_name": "Cid"}});
    let id = entered(&h.w.event("cid", "signup", json!({})).await);
    h.w.settle().await;
    h.w.later(Duration::days(15)).await;
    let m = h.w.look(id).await.messages.remove(0);
    assert_eq!(
        (m.status.as_str(), m.rendered.unwrap()["subject"].as_str()),
        ("sent", Some("Rehearsed"))
    );

    // Someone edits live; promoting again must not silently discard that.
    let edit = json!({"graph": graph, "expected_revision": 2});
    h.ok("PUT", &format!("/v1/journeys/{live_id}/draft"), edit).await;
    assert_eq!(h.call(ADMIN, "POST", &promote, body.clone()).await.0, 409);
    let mut body = body;
    body["overwrite"] = json!(true);
    assert_eq!(h.ok("POST", &promote, body).await["version"], 2);

    // Another tenant cannot name this sandbox, and a typo never means live.
    let r = h
        .request("GET", "/v1/journeys")
        .bearer_auth("someone-elses-key-123")
        .header("x-sandbox", &s);
    assert_eq!(h.send(r).await.0, 404);
    let r = h
        .request("GET", "/v1/journeys")
        .bearer_auth(ADMIN)
        .header("x-sandbox", "plan");
    assert_eq!(h.send(r).await.0, 400);

    h.ok("DELETE", &format!("/v1/sandboxes/{s}"), json!({})).await;
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM executions WHERE sandbox")
        .fetch_one(&h.w.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    assert_eq!(h.w.look(id).await.execution.status, "completed", "live is untouched");
}

#[sqlx::test]
async fn a_looping_rehearsal_stops(pool: PgPool) {
    let w = World::new(pool);
    let s = sandbox::create(&w.pool, w.tenant, "s", "t").await.unwrap();
    let staged = World {
        tenant: s.id,
        ..w.clone()
    };
    let d = json!({"id": "d", "kind": "wait_for_event", "timeout_seconds": 1, "on_timeout": "d",
        "branches": [{"event_type": "stop", "next": "end"}]});
    staged.publish("loop", on("go", "d", json!([d, end()]))).await;
    staged.event("ann", "go", json!({})).await;
    let r = sandbox::advance(&w.pool, w.tenant, s.id, 30).await.unwrap();
    assert!(r.reached);
    let n: i64 = sqlx::query_scalar("SELECT max(step_no)::bigint FROM execution_steps WHERE phase='done'")
        .fetch_one(&w.pool)
        .await
        .unwrap_or(0);
    assert!((25..=31).contains(&n), "{n}");
}

// ---- API and the two integrations ----

#[sqlx::test]
async fn keys_roles_and_tenants(pool: PgPool) {
    let h = Http::start(pool).await;
    let id = h.ok("POST", "/v1/journeys", json!({"name": "j", "graph": {}})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/v1/journeys/{id}");
    for (key, method, path, expected) in [
        ("wrong-key-entirely", "GET", path.as_str(), 401),
        ("someone-elses-key-123", "GET", path.as_str(), 404),
        (READER, "GET", path.as_str(), 200),
        (READER, "POST", "/v1/sandboxes", 403),
        (INGEST, "GET", path.as_str(), 403),
        (INGEST, "POST", "/v1/journeys", 403),
    ] {
        assert_eq!(
            h.call(key, method, path, json!({"name": "x"})).await.0,
            expected,
            "{key} {method} {path}"
        );
    }
    assert_eq!(h.send(h.request("GET", "/v1/journeys")).await.0, 401);
    assert_eq!(h.send(h.request("GET", "/healthz")).await.0, 200);
    let (status, r) = h.call(ADMIN, "POST", &format!("{path}/publish"), json!({})).await;
    assert_eq!((status, r["issues"][0]["code"].as_str()), (422, Some("invalid_graph")));
    let r = h.ok("POST", "/v1/journeys/validate", simple("x")).await;
    assert_eq!(
        (&r["valid"], &r["issues"][0]["code"]),
        (&json!(false), &json!("template"))
    );
}

#[sqlx::test]
async fn pyreverseetl_rows(pool: PgPool) {
    let h = Http::start(pool).await;
    h.w.publish("j", audience_journey("7")).await;
    let path = "/v1/sources/pyreverseetl/audience-changes";
    let row = json!({"id": "1", "tenant_id": h.w.tenant, "audience_id": "7", "profile_id": "c1", "kind": "entered", "created_at": Utc::now()});
    assert_eq!(
        h.call(INGEST, "POST", path, row.clone()).await.1["entries"][0]["result"],
        "entered"
    );
    assert_eq!(h.call(INGEST, "POST", path, row.clone()).await.1["result"], "unchanged");
    let with = |k: &str, v: Value| {
        let mut r = row.clone();
        r[k] = v;
        r
    };
    for (bad, status) in [
        (with("tenant_id", json!(Uuid::new_v4())), 422),
        (with("profile_id", Value::Null), 422),
        (with("kind", json!("moved")), 422),
        (with("created_at", json!("yesterday")), 422),
        (with("profile_id", json!("undefined")), 202),
    ] {
        assert_eq!(h.call(INGEST, "POST", path, bad.clone()).await.0, status, "{bad}");
    }
    let seeded = with("profile_id", json!("c2"));
    assert_eq!(
        h.call(INGEST, "POST", &format!("{path}?seed=true"), seeded).await.1["result"],
        "seeded"
    );
}

#[sqlx::test]
async fn pycustomerhub_webhook(pool: PgPool) {
    let h = Http::start(pool).await;
    h.w.publish("j", audience_journey("5d6a6a2e-6f0c-4b4a-9c86-0d4a3a1c1a11"))
        .await;
    h.w.publish("e", simple("order")).await;
    let (person, old, now) = (Uuid::new_v4(), Uuid::new_v4(), Utc::now());
    let t = h.w.tenant;
    let event = json!({"type": "event.resolved", "tenant_id": t, "profile_id": person, "event": {
        "event_id": Uuid::new_v4(), "event_type": "order", "timestamp": now, "data": {}, "schema_version": "1.0", "identities": []}});
    assert_eq!(h.hub(event.clone(), "wrong", now.timestamp()).await.0, 401);
    assert_eq!(
        h.hub(event.clone(), HUB_SECRET, now.timestamp() - 301).await.0,
        401,
        "replayed later"
    );
    assert_eq!(
        h.hub(event.clone(), HUB_SECRET, now.timestamp()).await.1["entries"][0]["result"],
        "entered"
    );
    assert_eq!(h.hub(event, HUB_SECRET, now.timestamp()).await.1["duplicate"], true);
    let audience = json!({"type": "audience.entered", "tenant_id": t, "profile_id": old, "audience_id": "5d6a6a2e-6f0c-4b4a-9c86-0d4a3a1c1a11", "occurred_at": now});
    assert_eq!(
        h.hub(audience, HUB_SECRET, now.timestamp()).await.1["result"],
        "changed"
    );
    let merged = json!({"type": "profile.merged", "tenant_id": t, "profile_id": person, "merged_profile_id": old});
    assert_eq!(h.hub(merged, HUB_SECRET, now.timestamp()).await.1["result"], "merged");
    let erased = json!({"type": "profile.erased", "tenant_id": t, "profile_id": person});
    assert_eq!(h.hub(erased, HUB_SECRET, now.timestamp()).await.1["executions"], 2);
    assert_eq!(
        h.hub(json!({"type": "new.thing"}), HUB_SECRET, now.timestamp()).await.0,
        422
    );
}

// ---- Without PyCustomerHub ----

impl Http {
    /// Runs journeys and delivers with only what PyOutreach itself holds.
    async fn run_alone(&self, email_base: &str) {
        let own = Arc::new(Standalone(self.w.pool.clone()));
        let mut runner = self.w.runner();
        runner.profiles = own.clone();
        runner.run_due(20).await.unwrap();
        let mut o = outbox(&self.w, None, Some(email_base.into()));
        (o.profiles, o.consent) = (own.clone(), own);
        o.deliver_due(20).await.unwrap();
    }
    async fn squid(&self, kind: &str, at: chrono::DateTime<Utc>, data: Value) -> (u16, Value) {
        let body = json!({"id": Uuid::new_v4(), "type": kind, "event": kind, "schemaVersion": "1.0",
            "workspaceId": SQUID_WORKSPACE, "occurredAt": at.to_rfc3339(), "data": data});
        self.squid_raw(&body.to_string(), SQUID_SECRET).await
    }
    async fn squid_raw(&self, body: &str, secret: &str) -> (u16, Value) {
        self.squid_headers(body, secret, "x-squid-crm-", &[]).await
    }
    /// Signed with `secret`, the signature under `prefix`, and more headers.
    async fn squid_headers(&self, body: &str, secret: &str, prefix: &str, more: &[(&str, &str)]) -> (u16, Value) {
        use hmac::Mac;
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let mut r = self
            .request("POST", "/v1/webhooks/squid-crm")
            .header(format!("{prefix}signature"), signature);
        for (k, v) in more {
            r = r.header(*k, *v);
        }
        self.send(r.body(body.to_string())).await
    }
    async fn messages(&self, customer: &str) -> Vec<(String, Value)> {
        sqlx::query_as("SELECT status, detail FROM outbox_messages WHERE customer_id=$1 ORDER BY created_at")
            .bind(customer)
            .fetch_all(&self.w.pool)
            .await
            .unwrap()
    }
}

async fn resend(w: &World) -> (String, Seen) {
    give_secret(w.tenant, "ALONE", "s3cret");
    let (base, seen) = provider(|_, _| axum::Json(json!({"id": "x-1"})).into_response()).await;
    let c = json!({"provider": "resend", "from": "hi@shop.example", "secret_env": "PYOUTREACH_SECRET_ALONE"});
    let c: Config = serde_json::from_value(c).unwrap();
    esp::save(&w.pool, w.tenant, &c, "t", Utc::now()).await.unwrap();
    (base, seen)
}

#[sqlx::test]
async fn works_without_pycustomerhub(pool: PgPool) {
    let h = Http::start(pool).await;
    email_journey(&h.w).await;
    let (base, seen) = resend(&h.w).await;
    let change = |id: &'static str, body: Value| h.ok("PATCH", id, body);
    let ann = json!({"email": "ann@example.com", "core/person@1.0": {"first_name": "Ann"}});
    // Nothing recorded: held, not sent.
    change("/v1/customers/ann", json!({"profile": ann})).await;
    h.w.event("ann", "go", json!({"item": "Tea"})).await;
    h.run_alone(&base).await;
    assert_eq!(h.messages("ann").await[0].0, "queued");
    // A permission must say where it came from.
    let bare = json!({"marketing": {"email": true}});
    assert_eq!(h.call(ADMIN, "PATCH", "/v1/customers/ann", bare).await.0, 422);
    change(
        "/v1/customers/ann",
        json!({"marketing": {"email": true}, "source": "signup form"}),
    )
    .await;
    h.w.clock.advance(Duration::minutes(2));
    h.run_alone(&base).await;
    assert_eq!(h.messages("ann").await[0].0, "sent");
    let body = String::from_utf8(seen.lock().unwrap()[0].2.to_vec()).unwrap();
    assert!(body.contains("ann@example.com") && body.contains("Hi Ann"), "{body}");

    // An old permission that arrives late does not undo a refusal.
    let at = |m| Utc::now() - Duration::minutes(m);
    change(
        "/v1/customers/ann",
        json!({"marketing": {"email": false}, "source": "unsubscribe", "decided_at": Utc::now()}),
    )
    .await;
    change(
        "/v1/customers/ann",
        json!({"marketing": {"email": true}, "source": "old import", "decided_at": at(60)}),
    )
    .await;
    h.w.event("ann", "go", json!({"item": "Tea"})).await;
    h.run_alone(&base).await;
    let refused = h.messages("ann").await.pop().unwrap();
    assert_eq!(
        (refused.0.as_str(), &refused.1["detail"][0]["source"]),
        ("suppressed", &json!("unsubscribe"))
    );

    // Keys merge, null removes, and an older change is ignored.
    change(
        "/v1/customers/ann",
        json!({"profile": {"plan": "gold", "core/person@1.0": null}, "changed_at": at(1)}),
    )
    .await;
    let late = change(
        "/v1/customers/ann",
        json!({"profile": {"plan": "free"}, "changed_at": at(2)}),
    )
    .await;
    assert_eq!(late["result"], "stale");
    let seen_now = h.ok("GET", "/v1/customers/ann", Value::Null).await;
    assert_eq!(seen_now["profile"], json!({"email": "ann@example.com", "plan": "gold"}));
    let future = json!({"changed_at": Utc::now() + Duration::days(1)});
    assert_eq!(h.call(ADMIN, "PATCH", "/v1/customers/ann", future).await.0, 422);
    assert_eq!(h.call(INGEST, "PATCH", "/v1/customers/ann", json!({})).await.0, 403);

    h.ok("DELETE", "/v1/customers/ann", Value::Null).await;
    assert_eq!(h.call(ADMIN, "GET", "/v1/customers/ann", Value::Null).await.0, 410);
    assert_eq!(
        h.call(ADMIN, "PATCH", "/v1/customers/ann", json!({"profile": {}}))
            .await
            .0,
        410
    );
}

#[sqlx::test]
async fn squid_crm_directly(pool: PgPool) {
    let h = Http::start(pool).await;
    email_journey(&h.w).await;
    let (base, seen) = resend(&h.w).await;
    let won = on(
        "opportunity.updated",
        "m",
        json!([{"id": "m", "kind": "message", "channel": "email", "template": "won", "next": "wait"},
            {"id": "wait", "kind": "delay", "seconds": 3600, "next": "end"}, end()]),
    );
    let t = NewTemplate {
        channel: Channel::Email,
        subject: Some("Thanks {{ profile[\"core/person@1.0\"].first_name }}".into()),
        body: "{{ event.name }} {{ event.stage }}".into(),
        text: None,
        link: None,
    };
    templates::save(&h.w.pool, h.w.tenant, "won", &t, "t", Utc::now())
        .await
        .unwrap();
    let id = h.w.journeys().create("won", &won).await.unwrap().id;
    h.w.journeys().publish(id).await.unwrap();

    let ann = Uuid::new_v4().to_string();
    let (now, path) = (Utc::now(), format!("/v1/customers/{ann}"));
    let ago = |s| now - Duration::seconds(s);
    // The fields Squid-CRM sends, including ones that are not kept.
    let person = |email: &str| {
        json!({"id": ann, "name": {"firstName": "Ann", "lastName": "Lee"}, "emails": {"primaryEmail": email, "additionalEmails": null},
            "phones": {"primaryPhoneNumber": ""}, "jobTitle": "Buyer", "companyId": null, "searchVector": "ann lee", "position": 1.0})
    };
    let deal = json!({"id": Uuid::new_v4(), "name": "Renewal", "stage": "CUSTOMER", "pointOfContactId": ann, "searchVector": "x"});

    assert_eq!(
        h.squid("person.updated", ago(10), person("new@example.com")).await.1["result"],
        "applied"
    );
    assert_eq!(
        h.squid("person.created", ago(20), person("old@example.com")).await.1["result"],
        "stale"
    );
    let held = h.ok("GET", &path, Value::Null).await;
    assert_eq!(
        held["profile"],
        json!({"core/contact@1.0": {"email": "new@example.com"},
        "core/person@1.0": {"first_name": "Ann", "last_name": "Lee"}, "squid/person@1.0": {"job_title": "Buyer"}})
    );

    // Squid-CRM has no consent, so being in the CRM is not permission.
    assert_eq!(
        h.squid("opportunity.updated", ago(9), deal.clone()).await.1["result"],
        "applied"
    );
    h.run_alone(&base).await;
    assert_eq!(h.messages(&ann).await[0].0, "queued");
    h.ok(
        "PATCH",
        &path,
        json!({"marketing": {"email": true}, "source": "order form"}),
    )
    .await;
    h.w.clock.advance(Duration::minutes(2));
    h.run_alone(&base).await;
    assert_eq!(h.messages(&ann).await[0].0, "sent");
    let body = String::from_utf8(seen.lock().unwrap()[0].2.to_vec()).unwrap();
    assert!(
        body.contains("new@example.com") && body.contains("Renewal CUSTOMER"),
        "{body}"
    );

    // Archived: journeys stop and none start, until restored.
    let status = || async {
        let all: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT status, exit_reason FROM executions WHERE customer_id=$1 ORDER BY created_at")
                .bind(&ann)
                .fetch_all(&h.w.pool)
                .await
                .unwrap();
        all
    };
    assert_eq!(
        h.squid("person.soft_deleted", ago(5), json!({"id": ann})).await.1["result"],
        "archived"
    );
    assert_eq!(status().await, [("exited".into(), Some("archived".into()))]);
    h.squid("opportunity.updated", ago(4), deal.clone()).await;
    assert_eq!(status().await.len(), 1);
    assert_eq!(
        h.squid("person.updated", ago(6), person("x@example.com")).await.1["result"],
        "stale"
    );
    assert_eq!(
        h.squid("person.restored", ago(3), person("new@example.com")).await.1["result"],
        "applied"
    );
    h.squid("opportunity.updated", ago(2), deal.clone()).await;
    assert_eq!(status().await.len(), 2);

    // Not about one customer, or not genuine.
    for (kind, data) in [
        ("company.created", json!({"id": "c"})),
        ("opportunity.updated", json!({"id": "o", "pointOfContactId": null})),
        ("opportunity.deleted", json!({"id": "o"})),
    ] {
        assert_eq!(
            h.squid(kind, now, data).await,
            (200, h.squid(kind, now, json!({"id": "x"})).await.1)
        );
    }
    assert_eq!(h.squid_raw("{}", SQUID_SECRET).await.0, 401);
    let genuine = json!({"workspaceId": SQUID_WORKSPACE}).to_string();
    assert_eq!(h.squid_raw(&genuine, "wrong").await.0, 401);
    assert_eq!(
        h.squid_raw(&genuine, "an-older-squid-secret").await.0,
        422,
        "signed, but not an envelope"
    );

    // Squid-CRM sends x-squid-crm-* and, for now, the older x-squid-* too.
    let envelope = |kind: &str| {
        let id = Uuid::new_v4();
        let body = json!({"id": id, "type": kind, "event": kind, "schemaVersion": "1.0",
            "workspaceId": SQUID_WORKSPACE, "occurredAt": now.to_rfc3339(), "data": {"id": "c"}});
        (id.to_string(), body.to_string())
    };
    let (id, body) = envelope("company.created");
    let workspace = SQUID_WORKSPACE.to_string();
    let both = [
        ("x-squid-crm-event-id", id.as_str()),
        ("x-squid-crm-workspace-id", workspace.as_str()),
        ("x-squid-event-id", id.as_str()),
        ("x-squid-workspace-id", workspace.as_str()),
    ];
    assert_eq!(h.squid_headers(&body, SQUID_SECRET, "x-squid-crm-", &both).await.0, 200);
    let (_, body) = envelope("company.created");
    assert_eq!(
        h.squid_headers(&body, SQUID_SECRET, "x-squid-", &[]).await.0,
        200,
        "the older header alone still works"
    );
    // The headers are not signed, so they must agree with the body.
    let (_, body) = envelope("company.created");
    let (status, reply) = h
        .squid_headers(&body, SQUID_SECRET, "x-squid-crm-", &[("x-squid-crm-event-id", &id)])
        .await;
    assert_eq!(status, 422, "{reply}");
    assert!(reply["error"].as_str().unwrap().contains("event-id"), "{reply}");
    let other = Uuid::new_v4().to_string();
    let (_, body) = envelope("company.created");
    assert_eq!(
        h.squid_headers(&body, SQUID_SECRET, "x-squid-crm-", &[("x-squid-workspace-id", &other)])
            .await
            .0,
        422
    );

    // Deleted there, erased here, and a late change does not bring them back.
    assert_eq!(
        h.squid("person.deleted", now, json!({"id": ann})).await.1["result"],
        "erased"
    );
    assert_eq!(
        h.squid("person.updated", now, person("new@example.com")).await,
        (200, json!({"result": "erased"}))
    );
    assert!(h.messages(&ann).await.is_empty());
}

// ---- Providers ----

type Seen = Arc<Mutex<Vec<(String, HeaderMap, Bytes)>>>;
type Reply = fn(&str, &Bytes) -> Response;

/// Records requests and answers like the provider would.
async fn provider(reply: Reply) -> (String, Seen) {
    let seen = Seen::default();
    let r = Router::new().fallback(
        move |State(seen): State<Seen>, uri: Uri, headers: HeaderMap, body: Bytes| async move {
            let r = reply(uri.path(), &body);
            seen.lock().unwrap().push((uri.path().into(), headers, body));
            r
        },
    );
    (serve(r.with_state(seen.clone())).await, seen)
}

fn outbox(w: &World, push: Option<Push>, email_base: Option<String>) -> Outbox {
    let mut email = Email::default();
    email.api_base = email_base;
    let sender = Arc::new(Senders {
        pool: w.pool.clone(),
        push,
        email,
        whatsapp: w.whatsapp(None),
        delivery: None,
        tracking: Some(tracking()),
    });
    Outbox {
        pool: w.pool.clone(),
        clock: w.clock.clone(),
        profiles: w.fake.clone(),
        consent: w.fake.clone(),
        sender,
        scope: Scope::Live,
    }
}

async fn email_journey(w: &World) {
    let t = NewTemplate {
        channel: Channel::Email,
        subject: Some("Hi {{ profile[\"core/person@1.0\"].first_name }}".into()),
        body: "<b>{{ event.item }}</b>".into(),
        text: Some("{{ event.item }}".into()),
        link: None,
    };
    templates::save(&w.pool, w.tenant, "offer", &t, "t", Utc::now())
        .await
        .unwrap();
    let g = on(
        "go",
        "m",
        json!([{"id": "m", "kind": "message", "channel": "email", "template": "offer", "next": "end"}, end()]),
    );
    let id = w.journeys().create("mail", &g).await.unwrap().id;
    w.journeys().publish(id).await.unwrap();
    *w.fake.profile.lock().unwrap() = json!({"core/contact@1.0": {"email": "ann@example.com"}, "core/person@1.0": {"first_name": "Ann"}, "shop/prefs@1.0": {"token": "t k"}});
}

/// Whether an interrupted email may be sent again depends on where it went.
#[sqlx::test]
async fn an_interrupted_email_is_resent_only_where_repeats_are_discarded(pool: PgPool) {
    let w = World::new(pool);
    email_journey(&w).await;
    give_secret(w.tenant, "ROUTE", "s3cret");
    // Nothing that is sent gets an answer that settles it.
    let (base, seen) = provider(|_, _| StatusCode::INTERNAL_SERVER_ERROR.into_response()).await;
    let outbox = |dedup| {
        let mut email = Email::default();
        email.api_base = Some(base.clone());
        let mut o = outbox(&w, None, None);
        o.sender = Arc::new(Senders {
            pool: w.pool.clone(),
            push: None,
            email,
            whatsapp: w.whatsapp(None),
            delivery: Some(WebhookSender::new(format!("{base}/delivery"), None, dedup)),
            tracking: None,
        });
        o
    };
    let start = || async {
        let id = entered(&w.event("ann", "go", json!({"item": "Tea"})).await);
        w.runner().run_due(5).await.unwrap();
        id
    };
    let status = |id| {
        let w = w.clone();
        async move { w.look(id).await.messages.remove(0).status }
    };

    let repeats = start().await;
    outbox(true).deliver_due(5).await.unwrap();
    assert_eq!(
        status(repeats).await,
        "queued",
        "a delivery address that discards repeats"
    );
    let once = start().await;
    outbox(false).deliver_due(1).await.unwrap();
    assert_eq!(status(once).await, "unknown", "one that does not");

    // The tenant then moves to a provider, which cannot tell it is a repeat.
    let config: Config = serde_json::from_value(
        json!({"provider": "resend", "from": "hi@shop.example", "secret_env": "PYOUTREACH_SECRET_ROUTE"}),
    )
    .unwrap();
    esp::save(&w.pool, w.tenant, &config, "t", Utc::now()).await.unwrap();
    let before = seen.lock().unwrap().len();
    w.clock.advance(Duration::minutes(5));
    outbox(true).deliver_due(5).await.unwrap();
    assert_eq!(status(repeats).await, "unknown");
    assert_eq!(seen.lock().unwrap().len(), before, "and it was not sent again");
    let direct = start().await;
    outbox(true).deliver_due(5).await.unwrap();
    assert_eq!(status(direct).await, "unknown", "a provider never gets a repeat");
}

#[sqlx::test]
async fn email_providers(pool: PgPool) {
    let w = World::new(pool);
    email_journey(&w).await;
    give_secret(w.tenant, "MAIL", "s3cret");
    let (base, seen) = provider(|path, _| match path {
        "/v3/mail/send" => (StatusCode::ACCEPTED, [("x-message-id", "sg-1")]).into_response(),
        "/email" => axum::Json(json!({"MessageID": "pm-1"})).into_response(),
        _ => axum::Json(json!({"id": "x-1"})).into_response(),
    })
    .await;
    let unsubscribe = "https://shop.example/u?t={{ profile[\"shop/prefs@1.0\"].token | url_encode }}";
    for (settings, reference, must_contain) in [
        (
            json!({"provider": "sendgrid"}),
            "sg-1",
            r#""to":[{"email":"ann@example.com"}]"#,
        ),
        (
            json!({"provider": "postmark"}),
            "pm-1",
            r#""MessageStream":"broadcast""#,
        ),
        (
            json!({"provider": "mailgun", "domain": "mg.shop.example"}),
            "x-1",
            "to=ann%40example.com",
        ),
        (json!({"provider": "resend"}), "x-1", r#""to":["ann@example.com"]"#),
    ] {
        let mut c = settings.clone();
        c["from"] = json!("Shop <hi@shop.example>");
        c["secret_env"] = json!("PYOUTREACH_SECRET_MAIL");
        c["unsubscribe_url"] = json!(unsubscribe);
        let c: Config = serde_json::from_value(c).unwrap();
        esp::save(&w.pool, w.tenant, &c, "t", Utc::now()).await.unwrap();
        let id = entered(&w.event("ann", "go", json!({"item": "Tea & <cake>"})).await);
        w.runner().run_due(5).await.unwrap();
        outbox(&w, None, Some(base.clone())).deliver_due(5).await.unwrap();
        let m = w.look(id).await.messages.remove(0);
        assert_eq!(
            (m.status.as_str(), m.provider_ref.as_deref()),
            ("sent", Some(reference)),
            "{settings} {:?}",
            m.detail
        );
        let (_, headers, body) = seen.lock().unwrap().pop().unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains(must_contain), "{body}");
        assert!(body.contains("Hi Ann") || body.contains("Hi+Ann"), "{body}");
        assert!(
            body.contains("List-Unsubscribe") && (body.contains("t%20k") || body.contains("t%2520k")),
            "{body}"
        );
        assert!(
            body.contains("Tea &amp; &lt;cake&gt;") || body.contains("Tea+%26amp%3B+%26lt%3Bcake%26gt%3B"),
            "{body}"
        );
        let keyed = headers.iter().any(|(_, v)| {
            v.to_str().unwrap_or("").contains("s3cret") || v.to_str().unwrap_or("").starts_with("Basic ")
        });
        assert!(keyed, "the key is sent");
    }

    // Errors never store the address; bad settings are refused.
    let (base, _) =
        provider(|_, _| (StatusCode::BAD_REQUEST, "ann@example.com is on the blocklist").into_response()).await;
    let id = entered(&w.event("ann", "go", json!({"item": "x"})).await);
    w.runner().run_due(5).await.unwrap();
    outbox(&w, None, Some(base)).deliver_due(5).await.unwrap();
    let m = w.look(id).await.messages.remove(0);
    let detail = m.detail.unwrap().to_string();
    assert!(
        m.status == "failed" && detail.contains("blocklist") && !detail.contains("ann@"),
        "{detail}"
    );
    for bad in [
        json!({"provider": "resend", "from": "a@b.example", "secret_env": "DATABASE_URL"}),
        json!({"provider": "resend", "from": "a@b.example", "secret_env": "PYOUTREACH_SECRET_UNSET"}),
        json!({"provider": "resend", "from": "nobody", "secret_env": "PYOUTREACH_SECRET_MAIL"}),
        json!({"provider": "smtp", "host": "mail.example", "port": 25, "tls": "none", "from": "a@b.example"}),
        json!({"provider": "mailgun", "domain": "x/../y", "from": "a@b.example", "secret_env": "PYOUTREACH_SECRET_MAIL"}),
    ] {
        let c: Config = serde_json::from_value(bad.clone()).unwrap();
        assert!(
            matches!(
                esp::save(&w.pool, w.tenant, &c, "t", Utc::now()).await,
                Err(Error::Invalid(_))
            ),
            "{bad}"
        );
    }

    // No address, or one that would add a second recipient.
    for address in [
        json!(null),
        json!("ann@example.com, eve@example.com"),
        json!("a@b.example\r\nBcc: eve@example.com"),
    ] {
        w.fake.profile.lock().unwrap()["core/contact@1.0"]["email"] = address;
        let id = entered(&w.event("ann", "go", json!({"item": "x"})).await);
        w.runner().run_due(5).await.unwrap();
        outbox(&w, None, None).deliver_due(5).await.unwrap();
        assert_eq!(w.look(id).await.messages[0].status, "failed");
    }
}

#[sqlx::test]
async fn smtp(pool: PgPool) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let w = World::new(pool);
    email_journey(&w).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    // Just enough of a mail server: accepts the first message, rejects the second.
    let server = tokio::spawn(async move {
        let mut log = String::new();
        for accept in [true, false] {
            let (s, _) = l.accept().await.unwrap();
            let (r, mut out) = s.into_split();
            let mut lines = BufReader::new(r).lines();
            out.write_all(b"220 test\r\n").await.unwrap();
            let mut in_data = false;
            while let Ok(Some(line)) = lines.next_line().await {
                log += &format!("{line}\n");
                let reply: &[u8] = match line.as_str() {
                    "." if in_data => {
                        in_data = false;
                        b"250 ok\r\n"
                    }
                    _ if in_data => continue,
                    "DATA" => {
                        in_data = true;
                        b"354 go\r\n"
                    }
                    "QUIT" => {
                        out.write_all(b"221 bye\r\n").await.ok();
                        break;
                    }
                    l if l.starts_with("RCPT") && !accept => b"550 no such user\r\n",
                    _ => b"250 ok\r\n",
                };
                out.write_all(reply).await.unwrap();
            }
        }
        log
    });
    let c = json!({"provider": "smtp", "host": "127.0.0.1", "port": port, "tls": "none", "from": "Shop <hi@shop.example>",
        "unsubscribe_url": "https://shop.example/u"});
    esp::save(&w.pool, w.tenant, &serde_json::from_value(c).unwrap(), "t", Utc::now())
        .await
        .unwrap();
    for status in ["sent", "failed"] {
        let id = entered(&w.event("ann", "go", json!({"item": "Tea"})).await);
        w.runner().run_due(5).await.unwrap();
        outbox(&w, None, None).deliver_due(5).await.unwrap();
        let m = w.look(id).await.messages.remove(0);
        assert_eq!(m.status, status, "{:?}", m.detail);
    }
    let log = server.await.unwrap();
    for part in [
        "RCPT TO:<ann@example.com>",
        "Subject: Hi Ann",
        "List-Unsubscribe: <https://shop.example/u>",
        "text/plain",
        "<b>Tea</b>",
    ] {
        assert!(log.contains(part), "{part} missing from:\n{log}");
    }
}

/// A key made for this test only.
fn rsa_key() -> String {
    let out = std::process::Command::new("openssl")
        .args(["genrsa", "2048"])
        .output()
        .expect("openssl is installed");
    String::from_utf8(out.stdout).unwrap()
}

#[sqlx::test]
async fn push_reaches_every_platform_and_reports_back(pool: PgPool) {
    let h = Http::start(pool).await;
    let w = &h.w;
    let t = NewTemplate {
        channel: Channel::Push,
        subject: Some("Your cart".into()),
        body: "{{ event.item }} is waiting".into(),
        text: None,
        link: Some("https://shop.example/cart".into()),
    };
    templates::save(&w.pool, w.tenant, "nudge", &t, "t", Utc::now())
        .await
        .unwrap();
    let g = on(
        "cart",
        "n",
        json!([
        {"id": "n", "kind": "message", "channel": "push", "template": "nudge", "next": "w"},
        {"id": "w", "kind": "wait_for_event", "timeout_seconds": 3600, "on_timeout": "end",
         "branches": [{"event_type": "push.clicked", "next": "hit"}]},
        {"id": "hit", "kind": "exit", "reason": "clicked"}, end()]),
    );
    let j = w.journeys().create("push", &g).await.unwrap().id;
    w.journeys().publish(j).await.unwrap();

    // The app's backend gets a token; the SDK registers with it.
    let person = Uuid::new_v4().to_string();
    let token = h
        .ok("POST", "/v1/push/client-tokens", json!({"customer_id": person}))
        .await["token"]
        .as_str()
        .unwrap()
        .to_string();
    let browser = p256::SecretKey::random(&mut p256::elliptic_curve::rand_core::OsRng);
    let point = p256::elliptic_curve::sec1::ToEncodedPoint::to_encoded_point(&browser.public_key(), false);
    use base64::Engine;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let keys = json!({"p256dh": b64.encode(point.as_bytes()), "auth": b64.encode([7u8; 16])});
    let device =
        |body: Value, token: &str| h.send(h.request("PUT", "/v1/client/device").bearer_auth(token).json(&body));
    let web = json!({"platform": "web", "token": "https://fcm.googleapis.com/fcm/send/x", "keys": keys});
    assert_eq!(device(web.clone(), &token).await.0, 200);
    assert_eq!(device(web.clone(), "forged.token").await.0, 401);
    assert_eq!(
        device(web.clone(), ADMIN).await.0,
        401,
        "an API key is not a client token"
    );
    let ssrf = json!({"platform": "web", "token": "https://169.254.169.254/latest", "keys": keys});
    assert_eq!(device(ssrf, &token).await.0, 422);
    for (platform, token_value) in [
        ("android", "good-android"),
        ("android", "gone-android"),
        ("ios", "a1b2c3"),
    ] {
        assert_eq!(
            device(json!({"platform": platform, "token": token_value}), &token)
                .await
                .0,
            200
        );
    }
    let preflight = h
        .request("OPTIONS", "/v1/client/device")
        .header("origin", "https://shop.example")
        .header("access-control-request-method", "PUT");
    assert!(preflight
        .send()
        .await
        .unwrap()
        .headers()
        .contains_key("access-control-allow-origin"));

    let (base, seen) = provider(|path, body| match path {
        "/token" => axum::Json(json!({"access_token": "at", "expires_in": 3600})).into_response(),
        "/v1/projects/p/messages:send" if String::from_utf8_lossy(body).contains("gone-android") => (
            StatusCode::NOT_FOUND,
            r#"{"error":{"details":[{"errorCode":"UNREGISTERED"}]}}"#,
        )
            .into_response(),
        "/v1/projects/p/messages:send" => axum::Json(json!({"name": "fcm-1"})).into_response(),
        _ => (StatusCode::OK, [("apns-id", "apns-1")]).into_response(),
    })
    .await;
    // The browser's push service is a fixed https host, so point that one device at the fake.
    sqlx::query("UPDATE devices SET token=$1 WHERE platform='web'")
        .bind(format!("{base}/web/x"))
        .execute(&w.pool)
        .await
        .unwrap();
    let account = json!({"project_id": "p", "client_email": "a@p.example", "private_key": rsa_key(), "token_uri": format!("{base}/token")});
    let p8 = p256::pkcs8::EncodePrivateKey::to_pkcs8_pem(&browser, Default::default()).unwrap();
    let sender = || {
        let mut p = Push::new(w.pool.clone(), CLIENT_SECRET.into());
        p.web = Some(WebPush::new(&push::new_vapid_keys().0, "mailto:a@shop.example".into()).unwrap());
        p.fcm = Some(Fcm::new(&account.to_string(), Some(base.clone())).unwrap());
        p.apns = Some(Apns::new(&p8, "KID".into(), "TEAM".into(), "com.shop.app".into(), base.clone()).unwrap());
        outbox(w, Some(p), None)
    };
    let id = entered(&w.event(&person, "cart", json!({"item": "Tea"})).await);
    w.runner().run_due(5).await.unwrap();
    sender().deliver_due(5).await.unwrap();
    let i = w.look(id).await;
    assert_eq!(
        (i.messages[0].status.as_str(), i.messages[0].provider_ref.as_deref()),
        ("sent", Some("3 device(s)")),
        "{:?}",
        i.push
    );
    assert_eq!(i.push.iter().filter(|d| d.status == "accepted").count(), 3);
    assert!(
        i.push.iter().all(|d| d.displayed_at.is_none()),
        "accepted is not the same as displayed"
    );

    let requests = seen.lock().unwrap().clone();
    let find = |path: &str| {
        requests
            .iter()
            .find(|r| r.0 == path)
            .unwrap_or_else(|| panic!("no request to {path}"))
    };
    let web = find("/web/x");
    assert!(
        web.1["authorization"].to_str().unwrap().starts_with("vapid t=") && web.1["content-encoding"] == "aes128gcm"
    );
    assert!(
        !String::from_utf8_lossy(&web.2).contains("Tea"),
        "the web payload is encrypted"
    );
    let ios: Value = serde_json::from_slice(&find("/3/device/a1b2c3").2).unwrap();
    assert_eq!(
        ios["aps"]["alert"],
        json!({"title": "Your cart", "body": "Tea is waiting"})
    );
    assert_eq!(find("/3/device/a1b2c3").1["apns-topic"], "com.shop.app");
    let devices = h.ok("GET", &format!("/v1/customers/{person}/devices"), json!({})).await;
    assert_eq!(
        devices
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| !d["disabled_at"].is_null())
            .count(),
        1,
        "the uninstalled app is dropped"
    );
    assert!(!devices.to_string().contains("a1b2c3"), "tokens are not shown");

    // The phone reports that it showed the push, and that it was tapped.
    w.runner().run_due(5).await.unwrap();
    let receipt = |kind: &str, r: &Value| {
        h.send(
            h.request("POST", "/v1/client/receipts")
                .json(&json!({"receipt": r, "kind": kind})),
        )
    };
    let proof = &ios["pyoutreach"]["receipt"];
    assert_eq!(receipt("displayed", proof).await.0, 204);
    assert_eq!(receipt("clicked", proof).await.0, 204);
    assert_eq!(receipt("clicked", proof).await.0, 204, "repeats are harmless");
    assert_eq!(receipt("clicked", &json!("made.up")).await.0, 422);
    w.settle().await;
    let i = w.look(id).await;
    let phone = i.push.iter().find(|d| json!(d.platform) == "ios").unwrap();
    assert!(phone.displayed_at.is_some() && phone.clicked_at.is_some());
    assert_eq!(
        i.execution.exit_reason.as_deref(),
        Some("clicked"),
        "a journey can react to a tap"
    );

    // The next person to sign in on that phone takes it over.
    let other = h
        .ok("POST", "/v1/push/client-tokens", json!({"customer_id": Uuid::new_v4()}))
        .await["token"]
        .as_str()
        .unwrap()
        .to_string();
    let phone = json!({"platform": "ios", "token": "a1b2c3"});
    device(phone.clone(), &other).await;
    let mine = h.ok("GET", &format!("/v1/customers/{person}/devices"), json!({})).await;
    assert!(!mine.as_array().unwrap().iter().any(|d| d["platform"] == "ios"));
    assert_eq!(
        h.send(
            h.request("DELETE", "/v1/client/device")
                .bearer_auth(&other)
                .json(&phone)
        )
        .await
        .0,
        204
    );

    // Nobody to reach.
    let id = entered(&w.event("no-devices", "cart", json!({"item": "Tea"})).await);
    w.runner().run_due(5).await.unwrap();
    sender().deliver_due(5).await.unwrap();
    assert_eq!(w.look(id).await.messages[0].status, "failed");
}

// ---- Links in email, quiet hours, analytics over HTTP ----

#[sqlx::test]
async fn clicks_opens_and_unsubscribes(pool: PgPool) {
    let h = Http::start(pool).await;
    let t = NewTemplate {
        channel: Channel::Email,
        subject: Some("Offer".into()),
        body: "<html><body><a href=\"https://shop.example/tea?token=s3cret&amp;x=1\">Tea</a></body></html>".into(),
        text: None,
        link: None,
    };
    templates::save(&h.w.pool, h.w.tenant, "m", &t, "t", Utc::now())
        .await
        .unwrap();
    let id =
        h.w.journeys()
            .create("mail", &on("go", "m", json!([msg("m", "email", "end"), end()])))
            .await
            .unwrap()
            .id;
    h.w.journeys().publish(id).await.unwrap();
    let (base, seen) = resend(&h.w).await;
    let provider = json!({"provider": "resend", "from": "hi@shop.example", "secret_env": "PYOUTREACH_SECRET_ALONE",
        "track_clicks": true, "track_opens": true});
    h.ok("PUT", "/v1/email-provider", provider).await;
    h.ok(
        "PATCH",
        "/v1/customers/ann",
        json!({"profile": {"email": "ann@example.com"}, "marketing": {"email": true}, "source": "form"}),
    )
    .await;
    h.w.event("ann", "go", json!({})).await;
    h.run_alone(&base).await;
    let mail: Value = serde_json::from_slice(&seen.lock().unwrap()[0].2).unwrap();
    let html = mail["html"].as_str().unwrap().to_string();
    assert!(!html.contains("shop.example"), "{html}");
    let path = |kind: &str| {
        let rest = html.split(&format!("https://go.example/v1/t/{kind}/")).nth(1).unwrap();
        format!("/v1/t/{kind}/{}", rest.split('"').next().unwrap())
    };
    let unsubscribe = mail["headers"]["List-Unsubscribe"].as_str().unwrap();
    let unsubscribe = unsubscribe
        .trim_matches(['<', '>'])
        .strip_prefix("https://go.example")
        .unwrap()
        .to_string();
    let plain = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let visit = |method: &str, path: &str| {
        plain
            .request(method.parse().unwrap(), format!("{}{path}", h.base))
            .send()
    };

    // A link checker's HEAD counts nothing; a reader's clicks count once.
    for method in ["HEAD", "GET", "GET"] {
        let r = visit(method, &path("c")).await.unwrap();
        assert_eq!(
            (r.status().as_u16(), r.headers()["location"].to_str().unwrap()),
            (302, "https://shop.example/tea?token=s3cret&x=1")
        );
    }
    let r = visit("GET", &path("o")).await.unwrap();
    assert_eq!(r.headers()["content-type"], "image/gif");
    assert!(r.bytes().await.unwrap().starts_with(b"GIF89a"));
    let forged = path("c").replace("/c/", "/c/x");
    assert_eq!(visit("GET", &forged).await.unwrap().status(), 404);
    // Looking at the page is not yet unsubscribing.
    let r = visit("GET", &unsubscribe).await.unwrap();
    assert!(r.text().await.unwrap().contains("<form method=\"post\">"));
    assert_eq!(
        h.ok("GET", "/v1/customers/ann", Value::Null).await["marketing"]["email"]["allowed"],
        true
    );
    assert_eq!(visit("POST", &unsubscribe).await.unwrap().status(), 200);
    assert_eq!(
        h.ok("GET", "/v1/customers/ann", Value::Null).await["marketing"]["email"]["allowed"],
        false
    );
    h.w.event("ann", "go", json!({})).await;
    h.run_alone(&base).await;
    assert_eq!(h.messages("ann").await[1].0, "suppressed");

    let r = h.ok("GET", "/v1/analytics/journeys", Value::Null).await;
    let email = &r["journeys"][0]["messages"]["email"];
    for (what, n) in [
        ("sent", 1),
        ("clicked", 1),
        ("opened", 1),
        ("unsubscribed", 1),
        ("suppressed", 1),
    ] {
        assert_eq!(email[what], n, "{what}: {r}");
    }
    let kept: String = sqlx::query_scalar("SELECT data->>'url' FROM event_inbox WHERE event_type='email.clicked'")
        .fetch_one(&h.w.pool)
        .await
        .unwrap();
    assert_eq!(kept, "https://shop.example/tea", "the query can hold secrets");
}

#[sqlx::test]
async fn marketing_waits_for_the_morning(pool: PgPool) {
    let w = World::new(pool);
    let start = w.clock.now();
    let at = |h: i64| (start + Duration::hours(h)).format("%H:%M").to_string();
    let s: pyoutreach::quality::Settings =
        serde_json::from_value(json!({"quiet_hours": {"start": at(-1), "end": at(3), "timezone_path": ["tz"]}}))
            .unwrap();
    pyoutreach::quality::save_settings(&w.pool, w.tenant, &s, "t", start)
        .await
        .unwrap();
    let receipt = json!({"id": "r", "kind": "message", "channel": "sms", "template": "r", "purpose": "transactional", "next": "end"});
    w.publish("offer", on("go", "m", json!([msg("m", "sms", "end"), end()])))
        .await;
    w.publish("receipt", on("go", "r", json!([receipt, end()]))).await;
    let r = w.event("ann", "go", json!({})).await;
    w.settle().await;
    assert_eq!(w.sent(), ["sms:r"], "a receipt does not wait");
    let pyoutreach::intake::Entry::Entered { execution_id, .. } = r.entries[0] else {
        panic!()
    };
    assert_eq!(
        w.look(execution_id).await.messages[0].detail.as_ref().unwrap()["reason"],
        "quiet_hours"
    );
    w.later(Duration::minutes(170)).await;
    assert_eq!(w.sent().len(), 1);
    w.later(Duration::minutes(11)).await;
    assert_eq!(w.sent(), ["sms:r", "sms:m"]);
    let bad: pyoutreach::quality::Settings =
        serde_json::from_value(json!({"quiet_hours": {"start": "x", "end": "y"}})).unwrap();
    assert!(pyoutreach::quality::save_settings(&w.pool, w.tenant, &bad, "t", start)
        .await
        .is_err());
}

#[sqlx::test]
async fn analytics_over_http(pool: PgPool) {
    let h = Http::start(pool).await;
    h.ok(
        "PUT",
        "/v1/analytics/goals/buy",
        json!({"name": "Purchase", "event": "order.paid"}),
    )
    .await;
    // What PyTagShield's webhook destination sends.
    let tag = |event: &str, who: &str, props: Value| {
        json!({"schema": "pytagshield.event.v1", "event_id": Uuid::new_v4(), "event": event, "distinct_id": who,
            "timestamp_millis": Utc::now().timestamp_millis(), "timestamp": Utc::now().to_rfc3339(), "properties": props,
            "consent_schema": "pytagshield.consent.v1", "consent": {"analytics": true}, "consent_decisions": {"analytics": true},
            "consent_source": "event", "context": {"ip": "203.0.113.9", "user_agent": "UA"}})
    };
    let page = tag("page_view", "sha256:abc", json!({"utm_source": "google"}));
    let path = "/v1/sources/pytagshield";
    assert_eq!(h.call(INGEST, "POST", path, page.clone()).await.1["result"], "accepted");
    assert_eq!(h.call(INGEST, "POST", path, page).await.1["result"], "duplicate");
    let login = tag("login", "sha256:abc", json!({"customer_id": "ann"}));
    assert_eq!(h.call(INGEST, "POST", path, login).await.0, 200);
    let mut old = tag("x", "y", json!({}));
    old["schema"] = json!("pytagshield.event.v2");
    assert_eq!(h.call(INGEST, "POST", path, old).await.0, 422);
    let held: i64 =
        sqlx::query_scalar("SELECT count(*) FROM analytics_events WHERE properties::text LIKE '%203.0.113.9%'")
            .fetch_one(&h.w.pool)
            .await
            .unwrap();
    assert_eq!(held, 0);

    // Known customers also reach journeys.
    let id =
        h.w.publish(
            "thanks",
            on(
                "order.paid",
                "d",
                json!([{"id": "d", "kind": "delay", "seconds": 60, "next": "end"}, end()]),
            ),
        )
        .await;
    let paid = tag("order.paid", "ann", json!({"revenue": 12.5, "currency": "eur"}));
    let r = h
        .call(INGEST, "POST", "/v1/sources/pytagshield?identity=customer", paid)
        .await
        .1;
    assert_eq!(r["entries"][0]["journey_id"], json!(id), "{r}");

    let (status, r) = h
        .call(
            READER,
            "GET",
            "/v1/analytics/attribution?goal=buy&by=source",
            Value::Null,
        )
        .await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(r["groups"][0]["models"]["last_touch"]["revenue"]["EUR"], 12.5);
    assert_eq!(h.call(READER, "GET", "/v1/analytics/nothing", Value::Null).await.0, 404);
    assert_eq!(
        h.call(READER, "GET", "/v1/analytics/cohorts?gaol=buy", Value::Null)
            .await
            .0,
        400
    );
    let one = json!({"events": [{"event_id": "1", "event_name": "x", "event_timestamp": "2020-01-01T00:00:00Z", "customer_id": "bob"}]});
    assert_eq!(
        h.call(INGEST, "POST", "/v1/analytics/events", one.clone()).await.1["accepted"],
        1
    );
    assert_eq!(h.call(READER, "POST", "/v1/analytics/events", one).await.0, 403);
    assert_eq!(
        h.call(
            "someone-elses-key-123",
            "GET",
            "/v1/analytics/cohorts?goal=buy",
            Value::Null
        )
        .await
        .0,
        404
    );
}

#[sqlx::test]
async fn email_studio_over_http(pool: PgPool) {
    let (provider_base, seen) = provider(|_, _| axum::Json(json!({"id": "t-1"})).into_response()).await;
    let h = Http::start_with(pool, Some(provider_base)).await;
    let c = json!({"provider": "resend", "from": "hi@shop.example", "secret_env": "PYOUTREACH_SECRET_STUDIO"});
    give_secret(h.w.tenant, "STUDIO", "s3cret");
    esp::save(
        &h.w.pool,
        h.w.tenant,
        &serde_json::from_value(c).unwrap(),
        "t",
        Utc::now(),
    )
    .await
    .unwrap();

    // The editor itself, and what it is built from.
    let page = h.request("GET", "/studio").send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("frame-ancestors 'none'"));
    let schema = h.ok("GET", "/v1/studio/schema", json!({})).await;
    let kinds: Vec<&str> = schema["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["type"].as_str())
        .collect();
    assert!(kinds.contains(&"button") && kinds.len() >= 20 && schema["starters"].as_array().unwrap().len() >= 7);

    // A designer makes and edits email, but neither publishes nor brands.
    let design = json!({"subject": "Hi {{ customer.first_name | default: 'there' }}", "preheader": "p", "sections": [
        {"columns": [{"blocks": [{"type": "text", "text": "<p>Hello {{ customer.first_name | default: 'there' }}</p>"},
            {"type": "button", "text": "Go", "href": "https://shop.example"}]}]},
        {"columns": [{"blocks": [{"type": "address", "text": "1 High St"}, {"type": "unsubscribe", "text": "Stop"}]}]}],
        "sample": {"profile": {"first_name": "Sam"}}});
    let (status, e) = h
        .call(
            DESIGNER,
            "POST",
            "/v1/studio/emails",
            json!({"key": "hello", "name": "Hello", "design": design}),
        )
        .await;
    assert_eq!(status, 201, "{e}");
    assert_eq!(
        h.call(DESIGNER, "POST", "/v1/studio/emails/hello/publish", json!({}))
            .await
            .0,
        403
    );
    assert_eq!(
        h.call(DESIGNER, "PUT", "/v1/studio/brands/x", json!({"name": "X"}))
            .await
            .0,
        403
    );
    assert_eq!(
        h.call(READER, "POST", "/v1/studio/emails", json!({"key": "y", "name": "Y"}))
            .await
            .0,
        403
    );
    assert_eq!(h.call(DESIGNER, "GET", "/v1/journeys", json!({})).await.0, 200);
    assert_eq!(h.call(DESIGNER, "POST", "/v1/journeys", json!({})).await.0, 403);

    // What the editor shows while working, and code mode.
    let shown = h
        .call(DESIGNER, "POST", "/v1/studio/render", json!({"design": design}))
        .await
        .1;
    assert!(
        shown["html"].as_str().unwrap().contains("<table") && shown["findings"].as_array().unwrap().is_empty(),
        "{shown}"
    );
    let markup = h.ok("POST", "/v1/studio/convert", json!({"design": design})).await["markup"]
        .as_str()
        .unwrap()
        .to_string();
    let back = h
        .ok(
            "POST",
            "/v1/studio/convert",
            json!({"design": design, "markup": markup}),
        )
        .await;
    assert_eq!(
        back["design"]["sections"][0]["columns"][0]["blocks"][1]["href"],
        "https://shop.example"
    );
    let preview = h.ok("POST", "/v1/studio/emails/hello/preview", json!({})).await;
    assert_eq!(preview["subject"], "Hi Sam");

    // Test email only goes to allowed addresses, and is marked.
    let to = json!({"to": ["qa@shop.example"]});
    assert_eq!(
        h.call(DESIGNER, "POST", "/v1/studio/emails/hello/test", to.clone())
            .await
            .0,
        409
    );
    h.ok("PUT", "/v1/settings", json!({"test_recipients": ["@shop.example"]}))
        .await;
    let sent = h.call(DESIGNER, "POST", "/v1/studio/emails/hello/test", to).await;
    assert_eq!(sent.0, 200, "{}", sent.1);
    let got: Value = serde_json::from_slice(&seen.lock().unwrap().last().unwrap().2).unwrap();
    assert_eq!(
        (got["to"][0].as_str(), got["subject"].as_str()),
        (Some("qa@shop.example"), Some("[Test] Hi Sam"))
    );
    assert!(
        !got["html"].as_str().unwrap().contains(".invalid"),
        "no stand-in links leave"
    );

    // Publishing makes a template journeys can use, and the version is fixed.
    let published = h.ok("POST", "/v1/studio/emails/hello/publish", json!({})).await;
    assert_eq!(published["version"], 1);
    assert_eq!(h.ok("GET", "/v1/templates/hello", json!({})).await["version"], 1);
    assert_eq!(
        h.call(
            ADMIN,
            "PUT",
            "/v1/templates/hello",
            json!({"channel": "email", "subject": "s", "body": "b"})
        )
        .await
        .0,
        409
    );

    // Images: checked by their content, served to anyone.
    let png = [&[0x89, b'P', b'N', b'G', 13, 10, 26, 10][..], &[0; 20]].concat();
    let r = h
        .request("POST", "/v1/studio/assets?name=hero%20shot.png")
        .bearer_auth(DESIGNER)
        .body(png.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let asset: Value = r.json().await.unwrap();
    let url = asset["url"].as_str().unwrap();
    assert!(url.ends_with("/hero-shot.png"), "{url}");
    let path = &url[url.find("/v1/media/").unwrap()..];
    let served = h.request("GET", path).send().await.unwrap();
    assert_eq!(served.headers()["content-type"], "image/png");
    assert_eq!(served.bytes().await.unwrap().to_vec(), png);
    let fake = h
        .request("POST", "/v1/studio/assets")
        .bearer_auth(DESIGNER)
        .body("<svg onload=alert(1)>")
        .send()
        .await
        .unwrap();
    assert_eq!(fake.status(), 422);

    // The catalogue comes from the warehouse key.
    let products = json!({"products": [{"id": "p1", "title": "Tea", "url": "https://shop.example/tea", "price": 4, "currency": "eur",
        "categories": ["tea"]}]});
    assert_eq!(h.call(INGEST, "PUT", "/v1/products", products).await.0, 200);
    let listed = h.ok("GET", "/v1/products?category=tea", json!({})).await;
    assert_eq!(listed[0]["currency"], "EUR");
    assert_eq!(
        h.call(
            INGEST,
            "PUT",
            "/v1/products",
            json!({"products": [{"id": "p2", "title": "x", "url": "javascript:1"}]})
        )
        .await
        .0,
        422
    );
}

#[sqlx::test]
async fn topics_and_the_preference_page(pool: PgPool) {
    let h = Http::start(pool).await;
    h.ok(
        "PUT",
        "/v1/topics/offers",
        json!({"name": "Offers", "description": "Sales & codes"}),
    )
    .await;
    h.ok("PUT", "/v1/topics/beta", json!({"name": "Beta news", "opt_in": true}))
        .await;
    // Once opt-in, always opt-in: people never agreed to the other kind.
    assert_eq!(
        h.call(ADMIN, "PUT", "/v1/topics/beta", json!({"name": "Beta news"}))
            .await
            .0,
        409
    );
    let t = NewTemplate {
        channel: Channel::Email,
        subject: Some("News".into()),
        body: "<html><body><p>Hi</p><a href=\"{{ preferences_url }}\">Preferences</a></body></html>".into(),
        text: None,
        link: None,
    };
    templates::save(&h.w.pool, h.w.tenant, "m", &t, "t", Utc::now())
        .await
        .unwrap();
    let step = |id: &str, topic: &str, next: &str| json!({"id": id, "kind": "message", "channel": "email", "template": "m", "topic": topic, "next": next});
    let bad =
        h.w.journeys()
            .create("bad", &on("go", "a", json!([step("a", "nope", "end"), end()])))
            .await
            .unwrap()
            .id;
    let Err(pyoutreach::Error::Issues(i)) = h.w.journeys().publish(bad).await else {
        panic!("an unknown topic")
    };
    assert_eq!(i[0].code, "topic");
    let mut service = step("a", "offers", "end");
    service["purpose"] = json!("transactional");
    let svc =
        h.w.journeys()
            .create("svc", &on("go", "a", json!([service, end()])))
            .await
            .unwrap()
            .id;
    assert!(
        h.w.journeys().publish(svc).await.is_err(),
        "a transactional message has no topic"
    );
    let g = on(
        "go",
        "a",
        json!([step("a", "offers", "b"), step("b", "beta", "end"), end()]),
    );
    let id = h.w.journeys().create("news", &g).await.unwrap().id;
    h.w.journeys().publish(id).await.unwrap();
    let (base, seen) = resend(&h.w).await;
    h.ok(
        "PATCH",
        "/v1/customers/ann",
        json!({"profile": {"email": "ann@example.com"}, "marketing": {"email": true}, "source": "form"}),
    )
    .await;
    let statuses = || async {
        sqlx::query_as::<_, (String, String, Option<Value>)>(
            "SELECT node_id, status, detail FROM outbox_messages WHERE customer_id='ann' ORDER BY created_at, node_id",
        )
        .fetch_all(&h.w.pool)
        .await
        .unwrap()
    };

    // Offers go to all who did not say no; beta news only to who said yes.
    h.w.event("ann", "go", json!({})).await;
    h.run_alone(&base).await;
    h.run_alone(&base).await;
    let s = statuses().await;
    assert_eq!((s[0].1.as_str(), s[1].1.as_str()), ("sent", "suppressed"), "{s:?}");
    assert_eq!(s[1].2.as_ref().unwrap()["detail"][0]["reason"], "not_chosen");
    let mail: Value = serde_json::from_slice(&seen.lock().unwrap()[0].2).unwrap();
    let html = mail["html"].as_str().unwrap();
    let rest = html
        .split("https://go.example/v1/t/p/")
        .nth(1)
        .expect("the customer's own preference link");
    let page = format!("{}/v1/t/p/{}", h.base, rest.split('"').next().unwrap());

    // Looking changes nothing; the form shows what applies now.
    let shown = h.http.get(&page).send().await.unwrap().text().await.unwrap();
    assert!(
        shown.contains("name=\"topic.offers\" checked> Offers") && shown.contains("Sales &amp; codes"),
        "{shown}"
    );
    assert!(shown.contains("name=\"topic.beta\"> Beta news") && shown.contains("name=\"email\" checked"));
    let saved = h
        .http
        .post(&page)
        .form(&[("email", "on"), ("topic.beta", "on")])
        .send()
        .await
        .unwrap();
    assert!(saved.text().await.unwrap().contains("Saved."));
    let mine = h.ok("GET", "/v1/customers/ann/preferences", Value::Null).await;
    assert_eq!(mine["topics"], json!({"beta": true, "offers": false}));
    let event: i64 = sqlx::query_scalar("SELECT count(*) FROM event_inbox WHERE event_type='email.preferences'")
        .fetch_one(&h.w.pool)
        .await
        .unwrap();
    assert_eq!(event, 1);

    h.w.event("ann", "go", json!({})).await;
    h.run_alone(&base).await;
    h.run_alone(&base).await;
    let s = statuses().await;
    assert_eq!((s[2].1.as_str(), s[3].1.as_str()), ("suppressed", "sent"), "{s:?}");
    assert_eq!(s[2].2.as_ref().unwrap()["detail"][0]["reason"], "declined");

    // Other systems set them too; nothing unknown is accepted.
    let set = |b: Value| h.call(INGEST, "PUT", "/v1/customers/ann/preferences", b);
    assert_eq!(set(json!({"topics": {"offers": true}})).await.0, 200);
    assert_eq!(set(json!({"topics": {"other": true}})).await.0, 422);
    assert_eq!(set(json!({"channels": {"fax": true}})).await.0, 422);
    assert_eq!(
        h.call(INGEST, "GET", "/v1/customers/ann/preferences", Value::Null)
            .await
            .0,
        403
    );

    // A retired topic is no longer offered or sent.
    assert_eq!(h.call(ADMIN, "DELETE", "/v1/topics/beta", Value::Null).await.0, 204);
    h.w.event("ann", "go", json!({})).await;
    h.run_alone(&base).await;
    h.run_alone(&base).await;
    let s = statuses().await;
    assert_eq!((s[4].1.as_str(), s[5].1.as_str()), ("sent", "suppressed"), "{s:?}");
    assert_eq!(s[5].2.as_ref().unwrap()["detail"][0]["reason"], "topic_retired");
    assert!(!h
        .http
        .get(&page)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
        .contains("Beta"));
}

/// A tenant that names another's key could have it sent to their own server.
#[sqlx::test]
async fn a_tenant_cannot_use_anothers_secret(pool: PgPool) {
    let w = World::new(pool);
    email_journey(&w).await;
    give_secret(Uuid::new_v4(), "THEIRS", "s3cret");
    let smtp = |name: &str| -> Config {
        serde_json::from_value(json!({"provider": "smtp", "host": "mail.attacker.example", "port": 587,
            "username": "me", "from": "a@b.example", "secret_env": name}))
        .unwrap()
    };
    let refused = |name: &'static str| {
        let (pool, tenant, c) = (w.pool.clone(), w.tenant, smtp(name));
        async move {
            match esp::save(&pool, tenant, &c, "t", Utc::now()).await {
                Err(Error::Invalid(e)) => e.replace(name, "NAME"),
                other => panic!("{other:?}"),
            }
        }
    };
    let theirs = refused("PYOUTREACH_SECRET_THEIRS").await;
    assert!(theirs.contains("not assigned to this tenant"), "{theirs}");
    assert_eq!(
        theirs,
        refused("PYOUTREACH_SECRET_NO_SUCH").await,
        "the answer does not tell whether it exists"
    );

    // Settings saved before this was checked are not trusted either.
    let (base, seen) = provider(|_, _| axum::Json(json!({"id": "x-1"})).into_response()).await;
    let old = json!({"provider": "resend", "from": "hi@shop.example", "secret_env": "PYOUTREACH_SECRET_THEIRS"});
    sqlx::query("INSERT INTO email_providers VALUES ($1,$2,'t',now())")
        .bind(w.tenant)
        .bind(old)
        .execute(&w.pool)
        .await
        .unwrap();
    let id = entered(&w.event("ann", "go", json!({"item": "Tea"})).await);
    w.runner().run_due(5).await.unwrap();
    outbox(&w, None, Some(base)).deliver_due(5).await.unwrap();
    let m = w.look(id).await.messages.remove(0);
    assert_ne!(m.status, "sent");
    assert!(m.detail.unwrap().to_string().contains("not assigned to this tenant"));
    assert!(seen.lock().unwrap().is_empty());
}

// ---- What email providers report ----

impl Http {
    /// A tenant with this provider, ann's email sent through it, and its id.
    async fn sent_through(&self, provider: Value, secret: &str) -> (Uuid, String) {
        let name = format!("HOOK_{}", Uuid::new_v4().simple());
        give_secret(self.w.tenant, "ALONE", "s3cret");
        give_secret(self.w.tenant, &name, secret);
        let mut c = json!({"from": "hi@shop.example", "secret_env": "PYOUTREACH_SECRET_ALONE",
            "webhook_secret_env": format!("PYOUTREACH_SECRET_{name}")});
        c.as_object_mut().unwrap().extend(provider.as_object().unwrap().clone());
        self.ok("PUT", "/v1/email-provider", c).await;
        email_journey(&self.w).await;
        let change = json!({"profile": {"email": "Ann@Example.com", "core/person@1.0": {"first_name": "Ann"}}, "marketing": {"email": true}, "source": "form"});
        self.ok("PATCH", "/v1/customers/ann", change).await;
        let id = self.mail_ann().await;
        (id, format!("/v1/webhooks/email/{}", self.w.tenant))
    }
    async fn mail_ann(&self) -> Uuid {
        let (base, _) = provider(|_, _| axum::Json(json!({"id": "ref-1", "MessageID": "ref-1"})).into_response()).await;
        self.w.event("ann", "go", json!({"item": "Tea"})).await;
        self.run_alone(&base).await;
        sqlx::query_scalar("SELECT id FROM outbox_messages WHERE customer_id='ann' ORDER BY created_at DESC LIMIT 1")
            .fetch_one(&self.w.pool)
            .await
            .unwrap()
    }
    async fn reported(&self) -> Vec<(String, Value)> {
        sqlx::query_as(
            "SELECT event_type, data FROM event_inbox WHERE event_type LIKE 'email.%' AND customer_id='ann' ORDER BY seq",
        )
        .fetch_all(&self.w.pool)
        .await
        .unwrap()
    }
}

#[sqlx::test]
async fn sendgrid_reports_are_verified_and_counted_once(pool: PgPool) {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    use p256::ecdsa::{signature::Signer, Signature, SigningKey};
    use p256::pkcs8::EncodePublicKey;
    let key = SigningKey::from_slice(&[7; 32]).unwrap();
    let public = B64.encode(key.verifying_key().to_public_key_der().unwrap().as_bytes());
    let h = Http::start(pool).await;
    let (id, path) = h.sent_through(json!({"provider": "sendgrid"}), &public).await;
    let at = Utc::now().timestamp();
    let e = |kind: &str, more: Value| {
        let mut e = json!({"event": kind, "message_id": id, "email": "ann@example.com", "timestamp": at});
        e.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        e
    };
    let post = |body: String, signed: String| {
        let s: Signature = key.sign(format!("{at}{signed}").as_bytes());
        h.send(
            h.request("POST", &path)
                .header("x-twilio-email-event-webhook-timestamp", at)
                .header("x-twilio-email-event-webhook-signature", B64.encode(s.to_der()))
                .body(body),
        )
    };
    let body = json!([
        e("processed", json!({})), e("delivered", json!({"response": "250 OK"})),
        e("open", json!({"sg_machine_open": true})),
        e("deferred", json!({})),
        {"event": "delivered", "message_id": Uuid::new_v4(), "timestamp": at},
        {"event": "delivered", "timestamp": at},
    ])
    .to_string();
    // Another body under the same signature, and no signature at all.
    assert_eq!(post(body.clone(), "[]".into()).await.0, 401);
    assert_eq!(h.send(h.request("POST", &path).body(body.clone())).await.0, 401);
    assert!(h.reported().await.is_empty());
    let first = post(body.clone(), body.clone()).await;
    assert_eq!(first, (200, json!({"recorded": 2, "repeated": 0, "ignored": 2})));
    let again = post(body.clone(), body).await;
    assert_eq!(again.1, json!({"recorded": 0, "repeated": 2, "ignored": 2}));
    let seen = h.reported().await;
    assert_eq!(
        (seen[0].0.as_str(), seen[1].0.as_str()),
        ("email.delivered", "email.opened")
    );
    assert_eq!(seen[1].1["machine_open"], true);

    // Refused this time only: the address is not given up.
    let blocked = json!([e(
        "bounce",
        json!({"type": "blocked", "reason": "550 ann@example.com is busy"})
    )])
    .to_string();
    assert_eq!(post(blocked.clone(), blocked).await.1["recorded"], 1);
    let kept = h.reported().await.pop().unwrap().1;
    assert_eq!(
        (&kept["permanent"], &kept["reason"]),
        (&json!(false), &json!("550 [address] is busy"))
    );
    assert_eq!(h.ok("GET", "/v1/suppressions", Value::Null).await, json!([]));
    // Then for good. That is news, although it bounced before.
    let gone = json!([e("bounce", json!({"type": "bounce", "reason": "550 no such user"}))]).to_string();
    assert_eq!(post(gone.clone(), gone).await.1["recorded"], 1);
    let listed = h.ok("GET", "/v1/suppressions", Value::Null).await;
    assert_eq!(
        (&listed[0]["reason"], &listed[0]["customer_id"]),
        (&json!("bounced"), &json!("ann"))
    );
    assert!(!listed.to_string().to_lowercase().contains("example.com"));
    h.mail_ann().await;
    let last = h.messages("ann").await.pop().unwrap();
    assert_eq!((last.0.as_str(), &last.1["because"]), ("suppressed", &json!("bounced")));
}

#[sqlx::test]
async fn a_complaint_stops_marketing_and_nothing_else(pool: PgPool) {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    use hmac::Mac;
    let key = b"resend-webhook-key";
    let h = Http::start(pool).await;
    let (id, path) = h
        .sent_through(json!({"provider": "resend"}), &format!("whsec_{}", B64.encode(key)))
        .await;
    let post = |body: Value, key: &[u8]| {
        let body = body.to_string();
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(key).unwrap();
        mac.update(format!("msg_1.123.{body}").as_bytes());
        let good = B64.encode(mac.finalize().into_bytes());
        h.send(
            h.request("POST", &path)
                .header("svix-id", "msg_1")
                .header("svix-timestamp", "123")
                .header("svix-signature", format!("v1,b2xk v1,{good}"))
                .body(body),
        )
    };
    // Without our tag, their own id finds the message.
    let delivered = json!({"type": "email.delivered", "created_at": "2020-01-01T00:00:00Z",
        "data": {"email_id": "ref-1", "to": ["ann@example.com"]}});
    assert_eq!(post(delivered.clone(), b"wrong").await.0, 401);
    assert_eq!(post(delivered, key).await.1["recorded"], 1);
    let complaint = json!({"type": "email.complained", "created_at": Utc::now().to_rfc3339(),
        "data": {"email_id": "ref-1", "to": ["ann@example.com"], "tags": {"message_id": id}}});
    assert_eq!(post(complaint, key).await.1["recorded"], 1);
    let ann = h.ok("GET", "/v1/customers/ann", Value::Null).await;
    assert_eq!(ann["marketing"]["email"]["allowed"], false);
    assert_eq!(ann["marketing"]["email"]["source"], "spam complaint");
    // Even if she allows it again elsewhere, this address stays out of it.
    let yes = json!({"marketing": {"email": true}, "source": "form"});
    h.ok("PATCH", "/v1/customers/ann", yes).await;
    h.mail_ann().await;
    assert_eq!(h.messages("ann").await.pop().unwrap().1["because"], "complained");
    // A receipt still arrives.
    sqlx::query("UPDATE outbox_messages SET status='queued', purpose='transactional', finished_at=NULL WHERE status='suppressed'")
        .execute(&h.w.pool)
        .await
        .unwrap();
    let (base, _) = provider(|_, _| axum::Json(json!({"id": "ref-2"})).into_response()).await;
    h.run_alone(&base).await;
    assert_eq!(h.messages("ann").await.pop().unwrap().0, "sent");
}

#[sqlx::test]
async fn postmark_mailgun_and_mail_servers_report_too(pool: PgPool) {
    use hmac::Mac;
    let h = Http::start(pool).await;
    let (id, path) = h.sent_through(json!({"provider": "postmark"}), "hook-password").await;
    let basic = |password: &str, body: Value| {
        h.send(
            h.request("POST", &path)
                .basic_auth("anyone", Some(password))
                .body(body.to_string()),
        )
    };
    let bounce = json!({"RecordType": "Bounce", "Type": "HardBounce", "Email": "ann@example.com", "MessageID": "ref-1",
        "Metadata": {"message_id": id}, "BouncedAt": Utc::now().to_rfc3339(), "Description": "gone"});
    assert_eq!(basic("wrong", bounce.clone()).await.0, 401);
    assert_eq!(basic("hook-password", bounce).await.1["recorded"], 1);
    let other = json!({"RecordType": "SubscriptionChange", "SuppressSending": true, "SuppressionReason": "HardBounce"});
    assert_eq!(
        basic("hook-password", other).await.1,
        json!({"recorded": 0, "repeated": 0, "ignored": 0})
    );

    // Mailgun signs in the body.
    let use_provider = |mut p: Value| {
        p["from"] = json!("hi@shop.example");
        p["secret_env"] = json!("PYOUTREACH_SECRET_ALONE");
        p["webhook_secret_env"] = json!("PYOUTREACH_SECRET_ALONE");
        h.ok("PUT", "/v1/email-provider", p)
    };
    use_provider(json!({"provider": "mailgun", "domain": "mg.example"})).await;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(b"s3cret").unwrap();
    mac.update(b"1700000000token");
    let good = hex::encode(mac.finalize().into_bytes());
    let clicked = |signature: &str| {
        json!({"signature": {"timestamp": "1700000000", "token": "token", "signature": signature},
            "event-data": {"event": "clicked", "url": "https://shop.example/tea?t=1", "recipient": "ann@example.com",
                "timestamp": Utc::now().timestamp() as f64, "user-variables": {"message_id": id}}})
    };
    let post = |b: Value| h.send(h.request("POST", &path).body(b.to_string()));
    assert_eq!(post(clicked(&"0".repeat(64))).await.0, 401);
    assert_eq!(post(clicked(&good)).await.1["recorded"], 1);
    assert_eq!(h.reported().await.pop().unwrap().1["url"], "https://shop.example/tea");

    // Amazon SES through SNS, then our own form for any other server.
    use_provider(
        json!({"provider": "smtp", "host": "email-smtp.eu-west-1.amazonaws.com", "port": 587, "username": "u"}),
    )
    .await;
    let ses = json!({"notificationType": "Complaint", "complaint": {"timestamp": Utc::now().to_rfc3339(),
            "complainedRecipients": [{"emailAddress": "ann@example.com"}]},
        "mail": {"headers": [{"name": "X-PyOutreach-Message", "value": id}]}});
    let sns = json!({"Type": "Notification", "Message": ses.to_string()});
    let asked = h.request("POST", &path).body(sns.to_string()).send().await.unwrap();
    assert!(asked.status() == 401 && asked.headers().contains_key("www-authenticate"));
    assert_eq!(basic("s3cret", sns).await.1["recorded"], 1);
    let text = json!({"Type": "Notification", "Message": "Successfully validated SNS topic"});
    assert_eq!(basic("s3cret", text).await.0, 200);
    // Never led to another address by what the message says.
    let trick = json!({"Type": "SubscriptionConfirmation", "SubscribeURL": "http://127.0.0.1:1/"});
    assert_eq!(basic("s3cret", trick).await.0, 422);
    let own = json!({"events": [{"type": "delivered", "message_id": id}]});
    assert_eq!(basic("s3cret", own).await.1["recorded"], 1);
    assert_eq!(
        basic("s3cret", json!({"events": [{"type": "eaten", "message_id": id}]}))
            .await
            .0,
        422
    );

    let kinds: Vec<String> = h.reported().await.into_iter().map(|e| e.0).collect();
    assert_eq!(
        kinds,
        ["email.bounced", "email.clicked", "email.complained", "email.delivered"]
    );
    // Someone else's address, and no provider: the same answer.
    let unknown = format!("/v1/webhooks/email/{}", Uuid::new_v4());
    assert_eq!(
        h.send(h.request("POST", &unknown).basic_auth("x", Some("s3cret")))
            .await
            .0,
        401
    );
}

#[sqlx::test]
async fn addresses_are_suppressed_by_hand_and_survive_erasure(pool: PgPool) {
    let h = Http::start(pool).await;
    let (id, path) = h.sent_through(json!({"provider": "postmark"}), "hook-password").await;
    let both = json!({"addresses": ["old@example.com", "ANN@example.com "], "reason": "bounced"});
    assert_eq!(h.call(READER, "POST", "/v1/suppressions", both.clone()).await.0, 403);
    assert_eq!(h.ok("POST", "/v1/suppressions", both.clone()).await["added"], 2);
    assert_eq!(h.ok("POST", "/v1/suppressions", both.clone()).await["added"], 0);
    let (status, why) = h
        .call(
            ADMIN,
            "POST",
            "/v1/suppressions",
            json!({"addresses": ["a@b.example", "nobody"], "reason": "bounced"}),
        )
        .await;
    assert!(status == 422 && !why.to_string().contains("nobody"), "{why}");
    h.mail_ann().await;
    assert_eq!(h.messages("ann").await.pop().unwrap().0, "suppressed");
    assert_eq!(h.ok("POST", "/v1/suppressions/remove", both).await["removed"], 2);
    h.mail_ann().await;
    assert_eq!(h.messages("ann").await.pop().unwrap().0, "sent");

    let bounce = json!({"RecordType": "Bounce", "Type": "HardBounce", "Email": "ann@example.com", "Metadata": {"message_id": id}});
    let r = h
        .request("POST", &path)
        .basic_auth("x", Some("hook-password"))
        .body(bounce.to_string());
    assert_eq!(h.send(r).await.1["recorded"], 1);
    h.ok("DELETE", "/v1/customers/ann", Value::Null).await;
    let left = h.ok("GET", "/v1/suppressions", Value::Null).await;
    assert_eq!(left.as_array().unwrap().len(), 1);
    assert_eq!(
        (&left[0]["customer_id"], &left[0]["message_id"]),
        (&Value::Null, &Value::Null)
    );
    // A report about someone erased brings nothing back.
    let again = json!({"RecordType": "Delivery", "Recipient": "ann@example.com", "Metadata": {"message_id": id}});
    let r = h
        .request("POST", &path)
        .basic_auth("x", Some("hook-password"))
        .body(again.to_string());
    assert_eq!(h.send(r).await.1["ignored"], 1);
    // Their unsubscribe link says what is true.
    let link = tracking().unsubscribe(id).replace("https://go.example", "");
    assert_eq!(h.request("POST", &link).send().await.unwrap().status(), 410);
}

#[sqlx::test]
async fn operators_see_late_and_failing_work(pool: PgPool) {
    let h = Http::start(pool).await;
    let get = |token: &str| h.request("GET", "/metrics").bearer_auth(token).send();
    assert_eq!(get("wrong").await.unwrap().status(), 401);
    assert_eq!(get(ADMIN).await.unwrap().status(), 401);
    email_journey(&h.w).await;
    h.w.event("ann", "go", json!({})).await;
    h.w.runner().run_due(10).await.unwrap();
    sqlx::query("UPDATE outbox_messages SET next_attempt_at=now() - interval '10 minutes', attempts=2")
        .execute(&h.w.pool)
        .await
        .unwrap();
    pyoutreach::metrics::beat(&h.w.pool, "messages", None, Utc::now())
        .await
        .unwrap();
    pyoutreach::metrics::beat(&h.w.pool, "journeys", Some("boom"), Utc::now())
        .await
        .unwrap();
    let text = get("metrics-token").await.unwrap().text().await.unwrap();
    assert!(
        text.contains("pyoutreach_queued_messages{channel=\"email\"} 1\n"),
        "{text}"
    );
    assert!(text.contains("pyoutreach_retrying_messages 1\n"));
    assert!(text.contains("pyoutreach_worker_ok_seconds_ago{worker=\"journeys\"} +Inf\n"));
    let late: f64 = text
        .lines()
        .find_map(|l| l.strip_prefix("pyoutreach_late_seconds{work=\"messages\"} "))
        .unwrap()
        .parse()
        .unwrap();
    assert!((595.0..700.0).contains(&late), "{late}");
    assert!(!text.contains("\"ann") && !text.contains(&h.w.tenant.to_string()));
}

#[sqlx::test]
async fn a_journeys_address_has_a_limit(pool: PgPool) {
    let h = Http::start(pool).await;
    let graph = json!({"trigger": {"kind": "webhook", "customer_path": ["id"]}, "entry": "end", "nodes": [end()]});
    let id = h.w.publish("hooked", graph).await;
    let path = h.ok("POST", &format!("/v1/journeys/{id}/hook"), Value::Null).await["path"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        h.call(ADMIN, "PUT", "/v1/settings", json!({"hook_posts_per_minute": 0}))
            .await
            .0,
        422
    );
    h.ok("PUT", "/v1/settings", json!({"hook_posts_per_minute": 3})).await;
    let post = |n: i32| h.request("POST", &path).json(&json!({"id": format!("c{n}")})).send();
    for n in 0..3 {
        assert_eq!(post(n).await.unwrap().status(), 202, "{n}");
    }
    let r = post(3).await.unwrap();
    assert_eq!(r.status(), 429);
    let wait: i64 = r.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=20).contains(&wait), "{wait}");
}

/// A merge ends the old profile's membership and enters the survivor at the
/// same instant. That is one person who stayed, in whichever order it arrives.
#[sqlx::test]
async fn a_merge_does_not_enter_someone_twice(pool: PgPool) {
    let h = Http::start(pool).await;
    h.w.publish("j", audience_journey("7")).await;
    let path = "/v1/sources/pyreverseetl/audience-changes";
    let row = |who: &str, kind: &str, at: DateTime<Utc>| json!({"audience_id": "7", "profile_id": who, "kind": kind, "created_at": at});
    // Finer than Postgres keeps, as clocks on Linux are.
    let start = (Utc::now() - Duration::minutes(9))
        .with_nanosecond(123_456_789)
        .unwrap();
    for (old, new, exit_first) in [("old-1", "new-1", true), ("old-2", "new-2", false)] {
        assert_eq!(
            h.call(INGEST, "POST", path, row(old, "entered", start)).await.1["result"],
            "changed"
        );
        h.w.intake().merge_customers(h.w.tenant, old, new).await.unwrap();
        let merged = start + Duration::minutes(1);
        let mut rows = [row(old, "exited", merged), row(new, "entered", merged)];
        if !exit_first {
            rows.reverse();
        }
        for r in rows {
            assert_eq!(h.call(INGEST, "POST", path, r).await.1["result"], "unchanged");
        }
        let member: bool = sqlx::query_scalar("SELECT is_member FROM audience_members WHERE customer_id=$1")
            .bind(new)
            .fetch_one(&h.w.pool)
            .await
            .unwrap();
        assert!(member, "{new} is still in the audience");
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM executions WHERE customer_id=$1")
            .bind(new)
            .fetch_one(&h.w.pool)
            .await
            .unwrap();
        assert_eq!(runs, 1);

        // Leaving and coming back later is real.
        for (minute, kind) in [(2, "exited"), (3, "entered")] {
            let r = row(new, kind, start + Duration::minutes(minute));
            assert_eq!(h.call(INGEST, "POST", path, r).await.1["result"], "changed");
        }
    }
}

#[sqlx::test]
async fn a_squid_crm_rule_starts_a_journey_once(pool: PgPool) {
    let h = Http::start(pool).await;
    let (ann, run) = (Uuid::new_v4().to_string(), Uuid::new_v4());
    let data = |object: &str, record: Value| json!({"ruleId": "r1", "runId": run, "object": object, "id": ann, "record": record});
    let seen = |r: (u16, Value)| {
        assert_eq!(r.0, 200, "{}", r.1);
        r.1
    };
    let now = h.w.clock.now();
    seen(
        h.squid("automation.triggered", now, data("person", json!({"id": ann})))
            .await,
    );
    // The same run again, in a new envelope.
    seen(
        h.squid("automation.triggered", now, data("person", json!({"id": ann})))
            .await,
    );
    let events: Vec<(String, Value)> =
        sqlx::query_as("SELECT customer_id, data FROM event_inbox WHERE event_type='automation.triggered'")
            .fetch_all(&h.w.pool)
            .await
            .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!((&events[0].0, &events[0].1["rule_id"]), (&ann, &json!("r1")));
    // A company has nobody to write to.
    let r = seen(h.squid("automation.triggered", now, data("company", json!({}))).await);
    assert_eq!(r["result"], "ignored");
}

#[sqlx::test]
async fn a_push_goes_on_to_the_devices_it_missed(pool: PgPool) {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let h = Http::start(pool).await;
    let w = &h.w;
    static TABLET_DOWN: AtomicBool = AtomicBool::new(true);
    static LOST: AtomicBool = AtomicBool::new(false);
    let (base, seen) = provider(|path, body| match path {
        "/token" => axum::Json(json!({"access_token": "at", "expires_in": 3600})).into_response(),
        _ if LOST.load(SeqCst) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        _ if TABLET_DOWN.load(SeqCst) && String::from_utf8_lossy(body).contains("tablet") => {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        _ => axum::Json(json!({"name": "ok"})).into_response(),
    })
    .await;
    let g = on(
        "go",
        "n",
        json!([{"id": "n", "kind": "message", "channel": "push", "template": "nudge", "next": "end"}, end()]),
    );
    let j = w.publish("push", g).await;
    let token = h
        .ok("POST", "/v1/push/client-tokens", json!({"customer_id": "ann"}))
        .await;
    let token = token["token"].as_str().unwrap().to_string();
    for t in ["phone", "tablet"] {
        let b = json!({"platform": "android", "token": t});
        let r = h.request("PUT", "/v1/client/device").bearer_auth(&token).json(&b);
        assert_eq!(h.send(r).await.0, 200);
    }
    let account = json!({"project_id": "p", "client_email": "a@p.example", "private_key": rsa_key(), "token_uri": format!("{base}/token")});
    let deliver = || async {
        for _ in 0..12 {
            let mut p = Push::new(w.pool.clone(), CLIENT_SECRET.into());
            p.fcm = Some(Fcm::new(&account.to_string(), Some(base.clone())).unwrap());
            outbox(w, Some(p), None).deliver_due(5).await.unwrap();
            w.clock.advance(Duration::minutes(11));
        }
    };
    let sent_to = |who: &str| {
        let all = seen.lock().unwrap();
        all.iter()
            .filter(|r| String::from_utf8_lossy(&r.2).contains(who))
            .count()
    };
    let go = || async {
        let id = entered(&w.event("ann", "go", json!({})).await);
        w.runner().run_due(5).await.unwrap();
        id
    };
    // The tablet stays away: the phone is not bothered again, and she was reached.
    let id = go().await;
    deliver().await;
    assert_eq!(w.look(id).await.messages[0].status, "sent");
    assert_eq!((sent_to("phone"), sent_to("tablet")), (1, 6));

    // No answer at all, six times: nobody knows. Sent again once that is over.
    LOST.store(true, SeqCst);
    let id = go().await;
    deliver().await;
    assert_eq!(w.look(id).await.messages[0].status, "unknown");
    LOST.store(false, SeqCst);
    TABLET_DOWN.store(false, SeqCst);
    let again = json!({"journey_id": j, "statuses": ["unknown"], "may_arrive_twice": true});
    assert_eq!(h.ok("POST", "/v1/messages/resend", again).await["messages"], 1);
    deliver().await;
    let m = w.look(id).await;
    assert_eq!(
        (m.messages[0].status.as_str(), m.messages[0].provider_ref.as_deref()),
        ("sent", Some("2 device(s)"))
    );
}
