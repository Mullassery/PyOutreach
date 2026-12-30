//! Waits between steps, going on only once a message got somewhere,
//! digests, calls to other systems, and journeys that start on a schedule,
//! from their own address, or when another journey finishes.

mod support;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};

use chrono::{Datelike, Duration, Utc};
use pyoutreach::intake::Entry;
use pyoutreach::runner::Scope;
use pyoutreach::schedules;
use pyoutreach::Error;
use serde_json::{json, Value};
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

async fn status(w: &World, id: Uuid) -> String {
    w.look(id).await.execution.status.clone()
}
async fn vars(w: &World, id: Uuid) -> Value {
    sqlx::query_scalar("SELECT vars FROM executions WHERE id=$1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}
async fn message_id(w: &World, customer: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM outbox_messages WHERE customer_id=$1")
        .bind(customer)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn any_step_can_wait_first(pool: PgPool) {
    let w = World::new(pool);
    let graph = on(
        "go",
        "mail",
        json!([
            {"id": "mail", "kind": "message", "channel": "email", "template": "mail", "next": "end",
             "wait": {"amount": 2, "unit": "hours"}},
            end()
        ]),
    );
    w.publish("j", graph).await;
    let id = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    assert!(w.sent().is_empty());
    assert_eq!(status(&w, id).await, "waiting");
    w.later(Duration::minutes(119)).await;
    assert!(w.sent().is_empty());
    w.later(Duration::minutes(2)).await;
    assert_eq!(w.sent(), ["email:mail"]);
    assert_eq!(path(&w.look(id).await), ["mail", "end"]);
}

#[sqlx::test]
async fn waits_until_a_date_in_the_event_and_a_local_time(pool: PgPool) {
    let w = World::new(pool);
    // A day before the appointment, then the reminder.
    let graph = on(
        "booked",
        "before",
        json!([
            {"id": "before", "kind": "delay", "until": "event.appointment_at", "offset": -1, "unit": "days", "next": "remind"},
            msg("remind", "email", "end"),
            end()
        ]),
    );
    w.publish("j", graph).await;
    let at = w.clock.now() + Duration::days(3);
    let id = entered(
        &w.event("ann", "booked", json!({"appointment_at": at.to_rfc3339()}))
            .await,
    );
    w.settle().await;
    w.later(Duration::days(1)).await;
    assert!(w.sent().is_empty());
    w.later(Duration::days(1) + Duration::seconds(1)).await;
    assert_eq!(w.sent(), ["email:remind"]);
    let _ = id;

    // No date: it goes on at once, and says why.
    let bob = entered(&w.event("bob", "booked", json!({})).await);
    w.settle().await;
    assert_eq!(w.sent().len(), 2);
    let step = w
        .look(bob)
        .await
        .steps
        .into_iter()
        .find(|s| s.node_id == "before" && s.phase == "done")
        .unwrap();
    assert!(
        step.detail["no_wait"].as_str().unwrap().contains("empty"),
        "{:?}",
        step.detail
    );

    // At 09:00 where the customer is.
    *w.fake.profile.lock().unwrap() = json!({"timezone": "Asia/Tokyo"});
    let graph = on(
        "morning",
        "wait",
        json!([{"id": "wait", "kind": "delay", "at": "09:00", "next": "end"}, end()]),
    );
    w.publish("k", graph).await;
    let cara = entered(&w.event("cara", "morning", json!({})).await);
    w.settle().await;
    let until: chrono::DateTime<Utc> = sqlx::query_scalar("SELECT wake_at FROM executions WHERE id=$1")
        .bind(cara)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let tokyo = until.with_timezone(&chrono_tz::Asia::Tokyo);
    assert_eq!(tokyo.format("%H:%M").to_string(), "09:00");
    assert!(until > w.clock.now() && until <= w.clock.now() + Duration::days(1));
}

#[sqlx::test]
async fn goes_on_once_the_message_is_opened(pool: PgPool) {
    let w = World::new(pool);
    let graph = on(
        "go",
        "mail",
        json!([
            {"id": "mail", "kind": "message", "channel": "email", "template": "mail",
             "wait_for": "opened", "within": {"amount": 1, "unit": "days"}, "on_timeout": "nudge", "next": "thanks"},
            msg("nudge", "email", "end"),
            msg("thanks", "email", "end"),
            end()
        ]),
    );
    w.publish("j", graph).await;

    // Opened: thanks.
    let ann = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    assert_eq!(status(&w, ann).await, "waiting");
    // An open of some other message does not count.
    w.event("ann", "email.opened", json!({"message_id": Uuid::new_v4()}))
        .await;
    w.settle().await;
    assert_eq!(status(&w, ann).await, "waiting");
    let m = message_id(&w, "ann").await;
    w.event("ann", "email.clicked", json!({"message_id": m})).await;
    w.settle().await;
    assert_eq!(path(&w.look(ann).await), ["mail", "thanks", "end"]);

    // Never opened: the nudge, after a day.
    let bob = entered(&w.event("bob", "go", json!({})).await);
    w.settle().await;
    w.later(Duration::hours(23)).await;
    assert_eq!(status(&w, bob).await, "waiting");
    w.later(Duration::hours(2)).await;
    assert_eq!(path(&w.look(bob).await), ["mail", "nudge", "end"]);

    // Not allowed to be sent: the other way at once, not a day later.
    w.fake.denied.store(true, SeqCst);
    let cara = entered(&w.event("cara", "go", json!({})).await);
    w.settle().await;
    let done = w.look(cara).await;
    assert_eq!(path(&done), ["mail", "nudge", "end"]);
    let step = done
        .steps
        .iter()
        .find(|s| s.node_id == "mail" && s.phase == "done")
        .unwrap();
    assert_eq!(step.detail["not_sent"], "suppressed");
}

#[sqlx::test]
async fn sent_is_enough_when_that_is_all_it_waits_for(pool: PgPool) {
    let w = World::new(pool);
    let graph = on(
        "go",
        "mail",
        json!([
            {"id": "mail", "kind": "message", "channel": "email", "template": "mail",
             "wait_for": "sent", "within": {"amount": 1, "unit": "hours"}, "on_timeout": "end", "next": "after"},
            msg("after", "email", "end"),
            end()
        ]),
    );
    w.publish("j", graph).await;
    let ann = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    assert_eq!(path(&w.look(ann).await), ["mail", "after", "end"]);
    assert_eq!(w.sent(), ["email:mail", "email:after"]);
}

#[sqlx::test]
async fn a_digest_makes_many_events_one_message(pool: PgPool) {
    let w = World::new(pool);
    let graph = on(
        "comment",
        "collect",
        json!([
            {"id": "collect", "kind": "digest", "event_type": "comment", "window": {"amount": 1, "unit": "hours"}, "next": "mail"},
            msg("mail", "email", "end"),
            end()
        ]),
    );
    w.publish("j", graph).await;
    let id = entered(&w.event("ann", "comment", json!({"text": "first"})).await);
    w.settle().await;
    w.later(Duration::minutes(10)).await;
    w.event("ann", "comment", json!({"text": "second"})).await;
    w.event("ann", "comment", json!({"text": "third"})).await;
    w.event("bob", "comment", json!({"text": "not ann's"})).await;
    w.settle().await;
    assert!(w.sent().iter().all(|s| s != "email:mail"), "{:?}", w.sent());
    w.later(Duration::minutes(51)).await;
    let digest = &vars(&w, id).await["digest"];
    assert_eq!(digest["count"], 3);
    let texts: Vec<&str> = digest["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["data"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["first", "second", "third"]);
    // Ann gets one message; Bob's own digest is still collecting.
    let to_ann: Vec<_> = w
        .fake
        .sent
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.1 == "ann")
        .map(|s| s.2.clone())
        .collect();
    assert_eq!(to_ann, ["email:mail"]);
}

/// A small server standing in for another system.
async fn other_system(status: u16, answer: Value) -> (String, Arc<Mutex<Vec<(axum::http::HeaderMap, Value)>>>) {
    let seen: Arc<Mutex<Vec<(axum::http::HeaderMap, Value)>>> = Arc::default();
    let keep = seen.clone();
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                let keep = keep.clone();
                let answer = answer.clone();
                async move {
                    keep.lock().unwrap().push((headers, body));
                    (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(answer))
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/hook"), seen)
}

#[sqlx::test]
async fn a_webhook_step_calls_out_and_keeps_the_answer(pool: PgPool) {
    std::env::set_var("PYOUTREACH_PRIVATE_WEBHOOKS", "1");
    let w = World::new(pool);
    give_secret(w.tenant, "CRM", "s3cret");
    *w.fake.profile.lock().unwrap() = json!({"first_name": "Ann"});
    let (url, seen) = other_system(200, json!({"score": 7})).await;
    let graph = on(
        "go",
        "call",
        json!([
            {"id": "call", "kind": "webhook", "url": url, "signing_secret": "CRM",
             "headers": {"x-team": "{{ event.team }}"},
             "body": {"name": "{{ customer.first_name }}", "fixed": 1, "list": ["{{ event.team }}"]},
             "save_as": "crm", "next": "end"},
            end()
        ]),
    );
    w.publish("j", graph).await;
    let id = entered(&w.event("ann", "go", json!({"team": "blue"})).await);
    w.settle().await;
    assert_eq!(path(&w.look(id).await), ["call", "end"]);
    assert_eq!(vars(&w, id).await["crm"]["score"], 7);
    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let (headers, body) = &calls[0];
    assert_eq!(body, &json!({"name": "Ann", "fixed": 1, "list": ["blue"]}));
    assert_eq!(headers["x-team"], "blue");
    assert!(headers["idempotency-key"]
        .to_str()
        .unwrap()
        .starts_with(&id.to_string()));
    assert!(headers["x-pyoutreach-signature"].to_str().unwrap().contains(",v1="));
}

#[sqlx::test]
async fn a_webhook_is_not_signed_with_anothers_secret(pool: PgPool) {
    std::env::set_var("PYOUTREACH_PRIVATE_WEBHOOKS", "1");
    let w = World::new(pool);
    give_secret(uuid::Uuid::new_v4(), "NOT_OURS", "s3cret");
    let (url, seen) = other_system(200, json!({})).await;
    let graph = on(
        "go",
        "call",
        json!([{"id": "call", "kind": "webhook", "url": url, "signing_secret": "NOT_OURS", "next": "end"}, end()]),
    );
    w.publish("j", graph).await;
    let id = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    let e = w.look(id).await.execution;
    assert_eq!(e.status, "failed");
    assert!(e.last_error.unwrap_or_default().contains("not assigned to this tenant"));
    assert!(seen.lock().unwrap().is_empty(), "nothing was sent");
}

#[sqlx::test]
async fn a_sandbox_signs_with_its_own_tenants_secret(pool: PgPool) {
    std::env::set_var("PYOUTREACH_PRIVATE_WEBHOOKS", "1");
    let mut w = World::new(pool);
    give_secret(w.tenant, "REHEARSED", "s3cret");
    let s = pyoutreach::sandbox::create(&w.pool, w.tenant, "plan", "t")
        .await
        .unwrap();
    w.tenant = s.id;
    let (url, seen) = other_system(200, json!({})).await;
    let graph = on(
        "go",
        "call",
        json!([{"id": "call", "kind": "webhook", "url": url, "signing_secret": "REHEARSED", "next": "end"}, end()]),
    );
    w.publish("j", graph).await;
    entered(&w.event("ann", "go", json!({})).await);
    let mut runner = w.runner();
    runner.scope = Scope::Sandbox(s.id);
    runner.run_due(5).await.unwrap();
    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].0.contains_key("x-pyoutreach-signature"));
}

#[sqlx::test]
async fn a_refused_call_takes_the_failure_path_or_fails(pool: PgPool) {
    std::env::set_var("PYOUTREACH_PRIVATE_WEBHOOKS", "1");
    let w = World::new(pool);
    let (url, _) = other_system(422, json!({"error": "no"})).await;
    let graph = on(
        "go",
        "call",
        json!([
            {"id": "call", "kind": "webhook", "url": url, "on_failure": "fallback", "next": "end"},
            msg("fallback", "email", "end"),
            end()
        ]),
    );
    w.publish("j", graph).await;
    let id = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    assert_eq!(path(&w.look(id).await), ["call", "fallback", "end"]);

    let graph = on(
        "stop",
        "call",
        json!([{"id": "call", "kind": "webhook", "url": url, "next": "end"}, end()]),
    );
    w.publish("k", graph).await;
    let id = entered(&w.event("bob", "stop", json!({})).await);
    w.settle().await;
    let e = w.look(id).await.execution;
    assert_eq!(e.status, "failed");
    assert!(e.last_error.unwrap_or_default().contains("422"));

    // Someone who asked for their data not to be shared is not sent.
    sqlx::query("INSERT INTO processing_restrictions (tenant_id, customer_id, scope, request_id, created_at) VALUES ($1,'cara','third_party_sharing','r1',now())")
        .bind(w.tenant)
        .execute(&w.pool)
        .await
        .unwrap();
    let id = entered(&w.event("cara", "go", json!({})).await);
    w.settle().await;
    let i = w.look(id).await;
    assert_eq!(path(&i), ["call", "fallback", "end"]);
    assert!(i.steps[0].detail["skipped"].as_str().unwrap().contains("restricted"));
}

#[sqlx::test]
async fn scheduled_journeys_run_for_their_audience(pool: PgPool) {
    let w = World::new(pool);
    for c in ["ann", "bob"] {
        w.audience(c, true, 0).await;
    }
    let start = w.clock.now() + Duration::hours(1);
    let graph = json!({
        "trigger": {"kind": "schedule", "audience_id": "aud", "start": start, "every": 1, "unit": "days"},
        "entry": "mail", "nodes": [msg("mail", "email", "end"), end()]
    });
    let id = w.publish("daily", graph).await;
    w.settle().await;
    assert!(w.sent().is_empty());
    w.later(Duration::hours(1)).await;
    assert_eq!(w.sent().len(), 2);
    w.later(Duration::hours(12)).await;
    assert_eq!(w.sent().len(), 2);
    // A day on, again; three days missed later, once.
    w.later(Duration::hours(12)).await;
    assert_eq!(w.sent().len(), 4);
    w.clock.advance(Duration::days(3) + Duration::hours(1));
    w.settle().await;
    assert_eq!(w.sent().len(), 6);
    let s = schedules::get(&w.pool, w.tenant, id).await.unwrap().unwrap();
    assert_eq!(s.entered, 6);
    assert!(s.next_run_at.unwrap() > w.clock.now());

    // Unpublished: no more runs.
    w.journeys().unpublish(id).await.unwrap();
    w.later(Duration::days(2)).await;
    assert_eq!(w.sent().len(), 6);

    // A one-time run in the past cannot be published.
    let past = json!({
        "trigger": {"kind": "schedule", "everyone": true, "start": Utc::now() - Duration::days(1)},
        "entry": "end", "nodes": [end()]
    });
    let j = w.journeys().create("late", &past).await.unwrap().id;
    assert!(matches!(w.journeys().publish(j).await, Err(Error::Issues(_))));
}

#[sqlx::test]
async fn a_journey_can_start_when_another_finishes(pool: PgPool) {
    let w = World::new(pool);
    let first = w
        .publish("first", on("go", "mail", json!([msg("mail", "email", "end"), end()])))
        .await;
    let then = json!({
        "trigger": {"kind": "journey_finished", "journey_id": first, "status": "completed"},
        "entry": "next", "nodes": [{"id": "next", "kind": "message", "channel": "email", "template": "next", "next": "end",
            "wait": {"amount": 1, "unit": "days"}}, end()]
    });
    let second = w.publish("second", then).await;
    w.event("ann", "go", json!({})).await;
    w.settle().await;
    assert_eq!(w.sent(), ["email:mail"]);
    w.later(Duration::days(1)).await;
    assert_eq!(w.sent(), ["email:mail", "email:next"]);
    let started: Value = sqlx::query_scalar("SELECT event FROM executions WHERE journey_id=$1")
        .bind(second)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(started["data"]["journey_id"], json!(first));

    // Never after itself.
    let own = w
        .journeys()
        .create(
            "loop",
            &json!({"trigger": {"kind": "api"}, "entry": "end", "nodes": [end()]}),
        )
        .await
        .unwrap()
        .id;
    let selfish = json!({"trigger": {"kind": "journey_finished", "journey_id": own}, "entry": "end", "nodes": [end()]});
    w.journeys().save_draft(own, &selfish, 1).await.unwrap();
    assert!(matches!(w.journeys().publish(own).await, Err(Error::Issues(_))));
}

#[sqlx::test]
async fn journeys_that_start_each_other_stop(pool: PgPool) {
    let w = World::new(pool);
    let a = w
        .journeys()
        .create(
            "a",
            &json!({"trigger": {"kind": "api"}, "entry": "end", "nodes": [end()]}),
        )
        .await
        .unwrap()
        .id;
    let b = w
        .publish("b", json!({"trigger": {"kind": "journey_finished", "journey_id": a}, "reentry": {"mode": "always"}, "entry": "end", "nodes": [end()]}))
        .await;
    let back = json!({"trigger": {"kind": "journey_finished", "journey_id": b}, "reentry": {"mode": "always"}, "entry": "end", "nodes": [end()]});
    w.journeys().save_draft(a, &back, 1).await.unwrap();
    w.journeys().publish(a).await.unwrap();
    w.intake().trigger(w.tenant, a, "ann", "k", json!({})).await.unwrap();
    w.settle().await;
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM executions")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(runs, pyoutreach::runner::MAX_CHAIN as i64 + 1);
}

#[sqlx::test]
async fn a_journey_has_its_own_address(pool: PgPool) {
    let w = World::new(pool);
    let graph = json!({
        "trigger": {"kind": "webhook", "customer_path": ["contact", "id"]},
        "entry": "mail", "nodes": [msg("mail", "email", "end"), end()]
    });
    let id = w.publish("hooked", graph).await;
    let token = schedules::new_hook(&w.pool, w.tenant, id, "test", w.clock.now())
        .await
        .unwrap();
    let body = json!({"contact": {"id": "ann"}, "plan": "pro"});
    let first = schedules::hooked(&w.intake(), &token, body.clone(), None)
        .await
        .unwrap();
    assert!(matches!(first, Entry::Entered { .. }));
    // The same post again, by body or by key, starts nothing more.
    let again = schedules::hooked(&w.intake(), &token, body.clone(), None)
        .await
        .unwrap();
    assert!(matches!(again, Entry::Duplicate { .. }), "{again:?}");
    w.settle().await;
    assert_eq!(w.sent(), ["email:mail"]);
    let Entry::Entered { execution_id, .. } = first else {
        unreachable!()
    };
    assert_eq!(w.look(execution_id).await.execution.status, "completed");
    let event: Value = sqlx::query_scalar("SELECT event FROM executions WHERE id=$1")
        .bind(execution_id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(event["data"]["plan"], "pro");

    assert!(matches!(
        schedules::hooked(&w.intake(), &token, json!({"plan": "pro"}), None).await,
        Err(Error::Invalid(_))
    ));
    // A new address replaces the old.
    let newer = schedules::new_hook(&w.pool, w.tenant, id, "test", w.clock.now())
        .await
        .unwrap();
    assert!(matches!(
        schedules::hooked(&w.intake(), &token, body.clone(), None).await,
        Err(Error::NotFound(_))
    ));
    assert!(
        schedules::hooked(&w.intake(), &newer, json!({"contact": {"id": "bob"}}), Some("k1"))
            .await
            .is_ok()
    );
}

#[test]
fn mistakes_in_timing_are_named() {
    let bad = |nodes: Value| {
        let g = json!({"trigger": {"kind": "api"}, "entry": "a", "nodes": nodes});
        pyoutreach::graph::Graph::parse_and_validate(&g).unwrap_err()
    };
    let issues = bad(
        json!([{"id": "a", "kind": "message", "channel": "email", "template": "t", "wait_for": "opened", "next": "end"}, end()]),
    );
    assert_eq!(issues[0].code, "wait_for");
    let issues = bad(json!([{"id": "a", "kind": "delay", "at": "25:00", "next": "end"}, end()]));
    assert_eq!(issues[0].code, "wait_length");
    let issues = bad(json!([{"id": "a", "kind": "end", "wait": {}}]));
    assert_eq!(issues[0].code, "wait");
    let issues = bad(json!([{"id": "a", "kind": "webhook", "url": "ftp://x", "next": "end"}, end()]));
    assert_eq!(issues[0].code, "webhook");
    let g = json!({"trigger": {"kind": "schedule", "start": "2030-01-01T00:00:00Z", "every": 30, "unit": "minutes"}, "entry": "end", "nodes": [end()]});
    let issues = pyoutreach::graph::Graph::parse_and_validate(&g).unwrap_err();
    assert!(issues.iter().any(|i| i.message.contains("every hour")));
    assert!(issues.iter().any(|i| i.message.contains("audience")));
    // The old way to write a delay still works.
    let old = json!({"trigger": {"kind": "api"}, "entry": "a", "nodes": [{"id": "a", "kind": "delay", "seconds": 60, "next": "end"}, end()]});
    assert!(pyoutreach::graph::Graph::parse_and_validate(&old).is_ok());
}

/// Engagement history: `n` events of `name` at `at`, each for its own message.
async fn history(w: &World, customer: &str, name: &str, at: chrono::DateTime<Utc>, n: usize, sent_before: Option<i64>) {
    for _ in 0..n {
        let message = Uuid::new_v4();
        let mut rows = vec![(name.to_string(), at)];
        if let Some(s) = sent_before {
            rows.push(("message.sent".to_string(), at - Duration::seconds(s)));
        }
        for (event, t) in rows {
            sqlx::query(
                "INSERT INTO analytics_events (tenant_id, event_id, origin, event_name, occurred_at, received_at, customer_id, channel, message_id)
                 VALUES ($1, $2, 'pyoutreach', $3, $4, $4, $5, 'email', $6)",
            )
            .bind(w.tenant)
            .bind(Uuid::new_v4().to_string())
            .bind(event)
            .bind(t)
            .bind(customer)
            .bind(message)
            .execute(&w.pool)
            .await
            .unwrap();
        }
    }
}

async fn ready_at(w: &World, id: Uuid) -> chrono::DateTime<Utc> {
    sqlx::query_scalar("SELECT ready_at FROM executions WHERE id=$1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn sends_at_the_hour_each_customer_reads(pool: PgPool) {
    use chrono::Timelike;
    pyoutreach::sendtime::forget();
    let w = World::new(pool);
    // A Wednesday morning, so both hours below fall on a weekday whenever
    // the test runs.
    let wednesday = {
        let today = w.clock.now().date_naive();
        let ahead = (7 + 2 - today.weekday().num_days_from_monday() as i64) % 7 + 7;
        (today + Duration::days(ahead)).and_hms_opt(6, 30, 0).unwrap().and_utc()
    };
    w.clock.advance(wednesday - w.clock.now());
    let now = w.clock.now();
    // Ann reads ten hours from now, Bob three. History is whole weeks back,
    // so it is the same kind of day (weekday or weekend) as today.
    let ann_hour = now
        .with_minute(0)
        .unwrap()
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap()
        + Duration::hours(10);
    let bob_hour = ann_hour - Duration::hours(7);
    history(&w, "ann", "message.opened", ann_hour - Duration::days(7), 3, None).await;
    history(
        &w,
        "ann",
        "message.clicked",
        ann_hour - Duration::days(14),
        2,
        Some(3600),
    )
    .await;
    // A mail scanner opens everything as it arrives: it does not count.
    history(&w, "ann", "message.opened", bob_hour - Duration::days(7), 20, Some(30)).await;
    history(&w, "bob", "message.opened", bob_hour - Duration::days(7), 2, None).await;

    let graph = on(
        "go",
        "mail",
        json!([
            {"id": "mail", "kind": "message", "channel": "email", "template": "mail", "next": "end",
             "wait": {"best_time": {"within_hours": 24}}},
            end()
        ]),
    );
    w.publish("j", graph).await;
    let ann = entered(&w.event("ann", "go", json!({})).await);
    let bob = entered(&w.event("bob", "go", json!({})).await);
    // Cara has no history of her own: she gets everyone's, where Ann's
    // seven engagements outweigh Bob's two.
    let cara = entered(&w.event("cara", "go", json!({})).await);
    w.settle().await;
    assert!(w.sent().is_empty());
    assert_eq!(ready_at(&w, ann).await, ann_hour);
    assert_eq!(ready_at(&w, bob).await, bob_hour);
    assert_eq!(ready_at(&w, cara).await, ann_hour);
    let waiting = &w.look(cara).await.steps[0];
    assert_eq!(waiting.detail["best_time"]["basis"], "everyone", "{:?}", waiting.detail);

    w.later(Duration::hours(3) + Duration::minutes(1)).await;
    assert_eq!(w.sent(), ["email:mail"]);
    w.later(Duration::hours(7)).await;
    assert_eq!(w.sent().len(), 3);
    assert_eq!(path(&w.look(ann).await), ["mail", "end"]);
}

#[sqlx::test]
async fn best_time_without_history_keeps_the_plan_and_respects_limits(pool: PgPool) {
    pyoutreach::sendtime::forget();
    let w = World::new(pool);
    let graph = on(
        "go",
        "mail",
        json!([
            {"id": "mail", "kind": "message", "channel": "email", "template": "mail", "next": "end",
             "wait": {"amount": 2, "unit": "hours", "best_time": {"within_hours": 12}}},
            end()
        ]),
    );
    w.publish("j", graph).await;
    let start = w.clock.now();
    let id = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    let t = ready_at(&w, id).await;
    assert!(
        (t - (start + Duration::hours(2))).num_seconds().abs() < 5,
        "{t} vs {start}"
    );
    w.later(Duration::hours(2) + Duration::seconds(10)).await;
    assert_eq!(w.sent(), ["email:mail"]);

    // Asking for both an hour and the best hour, or too long a reach, is refused.
    for wait in [
        json!({"at": "09:00", "best_time": {}}),
        json!({"best_time": {"within_hours": 500}}),
        json!({"best_time": {"avoid_hours": [25]}}),
    ] {
        let g = on(
            "go",
            "mail",
            json!([
                {"id": "mail", "kind": "message", "channel": "email", "template": "mail", "next": "end", "wait": wait},
                end()
            ]),
        );
        let issues = pyoutreach::graph::Graph::parse_and_validate(&g).unwrap_err();
        assert!(issues.iter().any(|i| i.code == "wait"), "{issues:?}");
    }
}

#[sqlx::test]
async fn the_canvas_layout_is_kept_and_ignored(pool: PgPool) {
    let w = World::new(pool);
    let mut graph = on("go", "mail", json!([msg("mail", "email", "end"), end()]));
    graph["layout"] = json!({"__start": [60, 30], "mail": [60, 180], "end": [60, 330]});
    let id = w.publish("drawn", graph).await;
    let versions = w.journeys().versions(id).await.unwrap();
    assert_eq!(versions[0].graph["layout"]["mail"], json!([60, 180]));
    entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    assert_eq!(w.sent(), ["email:mail"]);
}

#[sqlx::test]
async fn weekends_are_learned_apart_and_days_can_be_chosen(pool: PgPool) {
    use chrono::{Datelike, NaiveTime, TimeZone, Weekday};
    pyoutreach::sendtime::forget();
    let w = World::new(pool);
    // Next Friday at 20:00 UTC.
    let now = w.clock.now();
    let mut friday = now.date_naive() + Duration::days(1);
    while friday.weekday() != Weekday::Fri {
        friday += Duration::days(1);
    }
    let at =
        |d: chrono::NaiveDate, h: u32| Utc.from_utc_datetime(&d.and_time(NaiveTime::from_hms_opt(h, 0, 0).unwrap()));
    let start = at(friday, 20);
    w.clock.advance(start - now);
    // Dee reads at 8 on weekdays and at 11 at the weekend.
    for week in 1..=3 {
        let monday = friday - Duration::days(4 + 7 * week);
        for d in 0..5 {
            history(&w, "dee", "message.opened", at(monday + Duration::days(d), 8), 2, None).await;
        }
        for d in 5..7 {
            history(&w, "dee", "message.opened", at(monday + Duration::days(d), 11), 5, None).await;
        }
    }
    let wait = |days: &str| json!({"best_time": {"within_hours": 72, "days": days}});
    for (key, days) in [("any", "any"), ("weekdays", "weekdays")] {
        let graph = on(
            &format!("go_{key}"),
            "mail",
            json!([{"id": "mail", "kind": "message", "channel": "email", "template": "mail", "next": "end", "wait": wait(days)}, end()]),
        );
        w.publish(key, graph).await;
    }
    let any = entered(&w.event("dee", "go_any", json!({})).await);
    let weekdays = entered(&w.event("dee", "go_weekdays", json!({})).await);
    w.settle().await;
    // Saturday at 11, not 8, which is her weekday hour.
    assert_eq!(ready_at(&w, any).await, at(friday + Duration::days(1), 11));
    let step = &w.look(any).await.steps[0];
    assert_eq!(step.detail["best_time"]["day"], "weekend", "{:?}", step.detail);
    // Only weekdays: Monday at 8.
    assert_eq!(ready_at(&w, weekdays).await, at(friday + Duration::days(3), 8));
}

#[sqlx::test]
async fn later_steps_can_ask_whether_a_message_was_opened(pool: PgPool) {
    let w = World::new(pool);
    let graph = on(
        "go",
        "mail",
        json!([
            msg("mail", "email", "later"),
            {"id": "later", "kind": "delay", "amount": 1, "unit": "days", "next": "check"},
            {"id": "check", "kind": "condition",
             "condition": {"engaged": {"step": "mail", "reached": "opened", "ignore_scanner_opens": true}},
             "if_true": "thanks", "if_false": "nudge"},
            msg("thanks", "email", "end"),
            msg("nudge", "email", "end"),
            end()
        ]),
    );
    w.publish("j", graph).await;
    let ids: Vec<Uuid> = {
        let mut ids = vec![];
        for c in ["ann", "bob", "cara", "dee"] {
            ids.push(entered(&w.event(c, "go", json!({})).await));
        }
        ids
    };
    w.settle().await;
    // Ann's mail scanner opens it as it arrives; Bob opens it an hour later;
    // Cara's provider marks her open as a machine; Dee never opens it.
    w.event(
        "ann",
        "email.opened",
        json!({"message_id": message_id(&w, "ann").await}),
    )
    .await;
    w.later(Duration::hours(1)).await;
    w.event(
        "bob",
        "email.opened",
        json!({"message_id": message_id(&w, "bob").await}),
    )
    .await;
    w.event(
        "cara",
        "email.opened",
        json!({"message_id": message_id(&w, "cara").await, "machine_open": true}),
    )
    .await;
    w.later(Duration::days(1)).await;
    let mut paths = vec![];
    for id in &ids {
        let p = path(&w.look(*id).await);
        paths.push(p[p.len() - 2].clone());
    }
    assert_eq!(paths, ["nudge", "thanks", "nudge", "nudge"]);
    let check = w.look(ids[1]).await;
    let step = check
        .steps
        .iter()
        .find(|s| s.node_id == "check" && s.phase == "done")
        .unwrap();
    assert_eq!(step.detail["result"], true, "{:?}", step.detail);
}

#[sqlx::test]
async fn opens_reported_late_still_count_within_the_late_window(pool: PgPool) {
    let w = World::new(pool);
    let graph = on(
        "go",
        "mail",
        json!([
            {"id": "mail", "kind": "message", "channel": "email", "template": "mail",
             "wait_for": "opened", "within": {"amount": 1, "unit": "days"}, "late_minutes": 120,
             "on_timeout": "nudge", "next": "thanks"},
            msg("nudge", "email", "end"),
            msg("thanks", "email", "end"),
            end()
        ]),
    );
    w.publish("j", graph).await;
    let start = w.clock.now();
    let dan = entered(&w.event("dan", "go", json!({})).await);
    let eve = entered(&w.event("eve", "go", json!({})).await);
    w.settle().await;
    let waiting = w.look(dan).await;
    let step = waiting.steps.iter().find(|s| s.phase == "waiting").unwrap();
    assert!(step.detail.get("late_until").is_some(), "{:?}", step.detail);
    // Past the day: no decision yet, late reports may still come.
    w.later(Duration::days(1) + Duration::minutes(30)).await;
    assert_eq!(status(&w, dan).await, "waiting");
    // Dan opened it in time, reported half an hour late: it counts.
    w.event_at(
        "dan",
        "email.opened",
        json!({"message_id": message_id(&w, "dan").await}),
        start + Duration::hours(23),
    )
    .await;
    // Eve opened it after the day: it does not.
    w.event(
        "eve",
        "email.opened",
        json!({"message_id": message_id(&w, "eve").await}),
    )
    .await;
    w.settle().await;
    assert_eq!(path(&w.look(dan).await), ["mail", "thanks", "end"]);
    assert_eq!(status(&w, eve).await, "waiting");
    w.later(Duration::hours(2)).await;
    assert_eq!(path(&w.look(eve).await), ["mail", "nudge", "end"]);
}

#[sqlx::test]
async fn event_waits_take_events_reported_late(pool: PgPool) {
    let w = World::new(pool);
    let graph = on(
        "go",
        "wait",
        json!([
            {"id": "wait", "kind": "wait_for_event", "branches": [{"event_type": "order.paid", "next": "bought"}],
             "timeout_seconds": 3600, "late_minutes": 30, "on_timeout": "remind"},
            msg("bought", "email", "end"),
            msg("remind", "email", "end"),
            end()
        ]),
    );
    w.publish("j", graph).await;
    let start = w.clock.now();
    let ann = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    w.later(Duration::minutes(70)).await;
    assert_eq!(status(&w, ann).await, "waiting");
    w.event_at("ann", "order.paid", json!({}), start + Duration::minutes(50))
        .await;
    w.settle().await;
    assert_eq!(path(&w.look(ann).await), ["wait", "bought", "end"]);

    // Without a late window the timeout is the timeout.
    let bob = entered(&w.event("bob", "go", json!({})).await);
    w.settle().await;
    w.later(Duration::minutes(91)).await;
    assert_eq!(path(&w.look(bob).await), ["wait", "remind", "end"]);
}

#[test]
fn engagement_checks_and_late_windows_are_checked() {
    let bad = |trigger: Value, nodes: Value| {
        let g = json!({"trigger": trigger, "entry": "a", "nodes": nodes});
        pyoutreach::graph::Graph::parse_and_validate(&g).unwrap_err()
    };
    let api = json!({"kind": "api"});
    let engaged = json!({"engaged": {"step": "nope", "reached": "opened"}});
    let issues = bad(
        api.clone(),
        json!([{"id": "a", "kind": "condition", "condition": engaged, "if_true": "end", "if_false": "end"}, end()]),
    );
    assert!(
        issues.iter().any(|i| i.message.contains("not a message step")),
        "{issues:?}"
    );
    let issues = bad(
        json!({"kind": "event", "event_type": "go", "condition": {"engaged": {"step": "a", "reached": "opened"}}}),
        json!([msg("a", "email", "end"), end()]),
    );
    assert!(
        issues.iter().any(|i| i.message.contains("trigger cannot ask")),
        "{issues:?}"
    );
    let issues = bad(
        api.clone(),
        json!([{"id": "a", "kind": "message", "channel": "email", "template": "t", "ignore_scanner_opens": true, "next": "end"}, end()]),
    );
    assert_eq!(issues[0].code, "wait_for");
    let issues = bad(
        api,
        json!([{"id": "a", "kind": "wait_for_event", "branches": [{"event_type": "x", "next": "end"}],
                "timeout_seconds": 60, "late_minutes": 5000, "on_timeout": "end"}, end()]),
    );
    assert!(issues.iter().any(|i| i.message.contains("late_minutes")), "{issues:?}");
}

#[sqlx::test]
async fn an_endless_webhook_answer_is_dropped_once_it_passes_the_limit(pool: PgPool) {
    std::env::set_var("PYOUTREACH_PRIVATE_WEBHOOKS", "1");
    let w = World::new(pool);
    // Answers 200 and then streams JSON-looking bytes without end.
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(|| async {
            let chunks = futures::stream::repeat_with(|| {
                Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(vec![b' '; 16 * 1024]))
            });
            axum::body::Body::from_stream(chunks)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let graph = on(
        "go",
        "call",
        json!([
            {"id": "call", "kind": "webhook", "url": format!("http://{addr}/hook"),
             "save_as": "crm", "next": "end"},
            end()
        ]),
    );
    w.publish("j", graph).await;
    let id = entered(&w.event("ann", "go", json!({})).await);
    let started = std::time::Instant::now();
    w.settle().await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(path(&w.look(id).await), ["call", "end"]);
    assert!(vars(&w, id).await.get("crm").is_none_or(|v| v.is_null()));
}

#[sqlx::test]
async fn an_unreadable_scheduled_journey_does_not_stop_the_others(pool: PgPool) {
    let w = World::new(pool);
    w.audience("ann", true, 0).await;
    let start = w.clock.now() + Duration::hours(1);
    let graph = |name: &str| {
        json!({
            "trigger": {"kind": "schedule", "audience_id": "aud", "start": start, "every": 1, "unit": "days"},
            "entry": "mail", "nodes": [msg("mail", "email", "end"), end()], "name": name
        })
    };
    let broken = w.publish("broken", graph("a")).await;
    let good = w.publish("good", graph("b")).await;
    // The first schedule's stored version can no longer be read.
    // (Published versions are immutable, so the guard trigger is
    // switched off for this one write.)
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("ALTER TABLE journey_versions DISABLE TRIGGER USER")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE journey_versions SET graph = '{\"trigger\": 7}'::jsonb WHERE journey_id = $1")
        .bind(broken)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE journey_versions ENABLE TRIGGER USER")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    w.later(Duration::hours(1)).await;
    assert_eq!(w.sent(), ["email:mail"]);
    let s = schedules::get(&w.pool, w.tenant, good).await.unwrap().unwrap();
    assert_eq!(s.entered, 1);
    let paused = schedules::get(&w.pool, w.tenant, broken).await.unwrap().unwrap();
    assert!(paused.next_run_at.is_none());
}
