//! What happens around a message: outages, engagement, providers' reports,
//! rate limits, retention and what an operator can see.

mod support;

use chrono::{DateTime, Duration, Utc};
use pyoutreach::outbox::SendError;
use pyoutreach::tracking::{self, Kind};
use serde_json::{json, Value};
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

async fn mailed(w: &World, customer: &str) -> Uuid {
    if w.journeys().list_some(false).await.unwrap().is_empty() {
        w.publish("mail", on("go", "m", json!([msg("m", "email", "end"), end()])))
            .await;
    }
    *w.fake.profile.lock().unwrap() = json!({"email": format!("{customer}@example.com")});
    w.event(customer, "go", json!({})).await;
    w.settle().await;
    sqlx::query_scalar("SELECT id FROM outbox_messages WHERE customer_id=$1 ORDER BY created_at DESC LIMIT 1")
        .bind(customer)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn state(w: &World, message: Uuid) -> (String, Value) {
    sqlx::query_as("SELECT status, detail FROM outbox_messages WHERE id=$1")
        .bind(message)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_provider_outage_of_hours_loses_nothing(pool: PgPool) {
    let w = World::new(pool);
    *w.fake.fail_with.lock().unwrap() = Some(|| SendError::NotAccepted("connection refused".into()));
    let m = mailed(&w, "ann").await;
    for _ in 0..36 {
        w.later(Duration::minutes(10)).await;
    }
    assert_eq!(state(&w, m).await.0, "queued", "{:?}", state(&w, m).await);
    *w.fake.fail_with.lock().unwrap() = None;
    w.later(Duration::minutes(15)).await;
    assert_eq!(state(&w, m).await.0, "sent");
    assert_eq!(w.sent().len(), 1);
}

#[sqlx::test]
async fn an_outage_longer_than_a_day_ends_with_the_reason(pool: PgPool) {
    let w = World::new(pool);
    *w.fake.fail_with.lock().unwrap() = Some(|| SendError::NotAccepted("connection refused".into()));
    let m = mailed(&w, "ann").await;
    for _ in 0..26 {
        w.later(Duration::hours(1)).await;
    }
    let (status, detail) = state(&w, m).await;
    assert_eq!(status, "expired");
    assert!(
        detail["error"].as_str().unwrap().contains("connection refused"),
        "{detail}"
    );
}

async fn opens(w: &World) -> Vec<(DateTime<Utc>, Value)> {
    sqlx::query_as("SELECT occurred_at, data FROM event_inbox WHERE event_type='email.opened' ORDER BY seq")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_scanners_open_does_not_hide_the_readers(pool: PgPool) {
    let w = World::new(pool);
    let m = mailed(&w, "ann").await;
    w.clock.advance(Duration::seconds(5));
    tracking::record(&w.intake(), Kind::Opened, m, "").await.unwrap();
    w.clock.advance(Duration::hours(3));
    for _ in 0..3 {
        tracking::record(&w.intake(), Kind::Opened, m, "").await.unwrap();
    }
    let seen = opens(&w).await;
    assert_eq!(seen.len(), 2, "the scanner's and the reader's: {seen:?}");
    assert!(seen[1].0 - seen[0].0 > Duration::hours(2));
}

#[sqlx::test]
async fn calls_to_one_server_are_spread_out(pool: PgPool) {
    use std::sync::{Arc, Mutex};
    std::env::set_var("PYOUTREACH_PRIVATE_WEBHOOKS", "1");
    let w = World::new(pool);
    let calls: Arc<Mutex<usize>> = Arc::default();
    let count = calls.clone();
    let app = axum::Router::new().fallback(move || async move { *count.lock().unwrap() += 1 });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = serde_json::from_value(json!({"webhook_calls_per_minute": 10})).unwrap();
    pyoutreach::quality::save_settings(&w.pool, w.tenant, &s, "t", w.clock.now())
        .await
        .unwrap();
    let call = json!([{"id": "call", "kind": "webhook", "url": url, "next": "end"}, end()]);
    w.publish("j", on("go", "call", call)).await;
    for n in 0..100 {
        w.event(&format!("c{n}"), "go", json!({})).await;
    }
    w.settle().await;
    assert_eq!(*calls.lock().unwrap(), 10);
    let mut before = 10;
    for minute in 1..=9 {
        for _ in 0..12 {
            w.later(Duration::seconds(5)).await;
        }
        let now = *calls.lock().unwrap();
        // The clock moves a little by itself as well.
        assert!(now - before <= 12, "minute {minute}: {before} to {now}");
        before = now;
    }
    for _ in 0..6 {
        w.later(Duration::minutes(1)).await;
    }
    // Waiting far longer than its attempts would allow is not failing.
    let ended: Vec<(String, i64)> = sqlx::query_as("SELECT status, count(*) FROM executions GROUP BY 1")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(ended, [("completed".to_string(), 100)]);
    assert_eq!(*calls.lock().unwrap(), 100);
    server.abort();
}

#[sqlx::test]
async fn history_is_deleted_by_age_without_letting_anyone_in_twice(pool: PgPool) {
    use pyoutreach::archive::{self, Policy};
    let w = World::new(pool);
    let policy = |v: Value| serde_json::from_value::<Policy>(v).unwrap();
    let save = |p: Policy| {
        let (pool, tenant, now) = (w.pool.clone(), w.tenant, w.clock.now());
        async move { archive::save_policy(&pool, tenant, &p, "t", now).await }
    };
    for bad in [
        json!({"executions_after_days": 30, "delete_history_after_days": 89}),
        json!({"delete_history_after_days": 100}),
        json!({"executions_after_days": 200, "delete_history_after_days": 100}),
        json!({"delete_analytics_after_days": 10}),
    ] {
        assert!(save(policy(bad.clone())).await.is_err(), "{bad}");
    }
    let mut once = on("go", "m", json!([msg("m", "email", "end"), end()]));
    once["reentry"] = json!({"mode": "once"});
    w.publish("once", once).await;
    w.publish("free", on("go", "n", json!([msg("n", "email", "end"), end()])))
        .await;
    let waiting = json!([{"id": "w", "kind": "delay", "seconds": 86400 * 300, "next": "end"}, end()]);
    w.publish("long", on("begin", "w", waiting)).await;
    w.event("bob", "begin", json!({"kept": true})).await;
    w.event("ann", "go", json!({"secret": 1})).await;
    w.settle().await;
    save(policy(
        json!({"executions_after_days": 30, "delete_history_after_days": 120, "delete_analytics_after_days": 120}),
    ))
    .await
    .unwrap();
    let count = |sql: &'static str| sqlx::query_scalar::<_, i64>(sql).fetch_one(&w.pool);
    let sweep = || archive::sweep_all(&w.pool, w.clock.now(), 50);
    w.clock.advance(Duration::days(60));
    sweep().await.unwrap();
    assert_eq!(count("SELECT count(*) FROM archived_messages").await.unwrap(), 2);
    w.clock.advance(Duration::days(70));
    // Her event, and the end of both her runs.
    let plan = archive::preview(&w.pool, w.tenant, w.clock.now()).await.unwrap();
    assert_eq!(plan["delete"], json!({"archived_executions": 1, "events": 3}), "{plan}");
    sweep().await.unwrap();
    assert_eq!(sweep().await.unwrap(), 0, "it comes to an end");
    assert_eq!(count("SELECT count(*) FROM archived_messages").await.unwrap(), 0);
    let left: Vec<(String, Value, Value, Option<Value>)> =
        sqlx::query_as("SELECT customer_id, steps, vars, event FROM archived_executions")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(left, [("ann".to_string(), json!([]), json!({}), None)]);
    // Bob is still in a journey that can look back at his event.
    let kept: Vec<String> = sqlx::query_scalar("SELECT customer_id FROM event_inbox")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(kept, ["bob"]);
    assert_eq!(count("SELECT count(*) FROM analytics_events").await.unwrap(), 0);
    // The journey that takes everyone once still remembers her.
    let before = w.sent().len();
    w.event("ann", "go", json!({})).await;
    w.settle().await;
    assert_eq!(w.sent()[before..], ["email:n"]);
}

#[test]
fn apple_loads_images_in_advance() {
    assert!(tracking::loaded_in_advance("Mozilla/5.0"));
    assert!(!tracking::loaded_in_advance(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)"
    ));
    assert!(!tracking::loaded_in_advance(
        "Mozilla/5.0 (Windows NT 5.1) Firefox/11.0 (via ggpht.com GoogleImageProxy)"
    ));
}
