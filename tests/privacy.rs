//! Consent records, restrictions and erasure: what may be sent, and who may
//! not come back. tests/integration/test_privacy.py covers the wire formats
//! with the real PyConsent and PyDSR packages.

mod support;

use std::sync::atomic::Ordering;

use chrono::Duration;
use pyoutreach::analytics::events::{from_pytagshield, TagEvent};
use pyoutreach::consent::{self, Applied};
use pyoutreach::intake::{AudienceChange, Event, Intake};
use pyoutreach::push::{self, Platform, Registration};
use pyoutreach::quality::Received;
use pyoutreach::{privacy, Error};
use serde_json::{json, Value};
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

fn record(subject: &str, revision: i64, purposes: Value) -> Value {
    json!({"schema": "consent.v1", "consent_id": "c1", "subject_id": subject, "source": "cmp", "policy_version": "1",
        "consent_revision": revision, "status": "active", "purposes": purposes,
        "collected_at": "2026-01-01T00:00:00Z", "effective_at": "2026-01-01T00:00:00Z"})
}
fn change(subject: &str, revision: i64, kind: &str, extra: Value) -> Value {
    let mut e = json!({"schema": "consent-event.v1", "event_id": Uuid::new_v4().to_string(), "event_type": kind,
        "consent_id": "c1", "subject_id": subject, "consent_revision": revision, "policy_version": "1",
        "effective_at": "2026-01-02T00:00:00Z", "source": "cmp"});
    extra.as_object().unwrap().iter().for_each(|(k, v)| e[k] = v.clone());
    e
}
fn message(id: &str, channel: &str, purpose: &str, next: &str) -> Value {
    json!({"id": id, "kind": "message", "channel": channel, "template": id, "purpose": purpose, "next": next})
}

impl World {
    async fn statuses(&self, id: Uuid) -> Vec<(String, String)> {
        let i = self.look(id).await;
        i.messages
            .iter()
            .map(|m| (m.node_id.clone(), m.status.clone()))
            .collect()
    }
    async fn restrict(&self, customer: &str, scope: &str) {
        privacy::restrict(
            &self.pool,
            self.tenant,
            customer,
            &[scope.into()],
            "r1",
            self.clock.now(),
        )
        .await
        .unwrap()
    }
    async fn all_messages(&self) -> Uuid {
        let nodes = json!([
            message("mail", "email", "marketing", "text"), message("text", "sms", "marketing", "receipt"),
            message("receipt", "email", "transactional", "end"), {"id": "end", "kind": "end"}
        ]);
        self.publish("all", on("go", "mail", nodes)).await
    }
}
fn pairs(want: &[(&str, &str)]) -> Vec<(String, String)> {
    want.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

#[sqlx::test(migrations = "./migrations")]
async fn the_strictest_answer_wins(pool: PgPool) {
    let w = World::new(pool);
    w.all_messages().await;
    let now = w.clock.now();
    let put = |customer: &'static str, purposes: Value| {
        let (pool, tenant) = (w.pool.clone(), w.tenant);
        async move {
            let r = consent::put_record(&pool, tenant, customer, &record(customer, 1, purposes), now).await;
            assert_eq!(r.unwrap().status, Applied::Applied);
        }
    };
    put("yes", json!({"marketing_email": "granted"})).await;
    put("no", json!({"marketing_email": "denied"})).await;
    put("unasked", json!({"analytics": "granted"})).await;

    // PyCustomerHub allows everything: only PyConsent can stop something.
    for (customer, mail) in [
        ("yes", "sent"),
        ("no", "suppressed"),
        ("unasked", "suppressed"),
        ("unknown", "sent"),
    ] {
        let id = entered(&w.event(customer, "go", json!({})).await);
        w.settle().await;
        let want = pairs(&[("mail", mail), ("text", "sent"), ("receipt", "sent")]);
        assert_eq!(w.statuses(id).await, want, "{customer}");
    }
    // PyCustomerHub denies: a granted record does not override it, and a
    // receipt needs no marketing consent.
    w.fake.denied.store(true, Ordering::SeqCst);
    let p = w.publish("again", on("go2", "mail", json!([
        message("mail", "email", "marketing", "receipt"), message("receipt", "email", "transactional", "end"), {"id": "end", "kind": "end"}
    ]))).await;
    let _ = p;
    let id = entered(&w.event("yes", "go2", json!({})).await);
    w.settle().await;
    assert_eq!(
        w.statuses(id).await,
        pairs(&[("mail", "suppressed"), ("receipt", "sent")])
    );
}

#[sqlx::test(migrations = "./migrations")]
async fn without_a_hub_only_a_record_permits(pool: PgPool) {
    let w = World::new(pool);
    w.fake.no_hub.store(true, Ordering::SeqCst);
    w.all_messages().await;
    let now = w.clock.now();
    let granted = json!({"marketing_email": "granted"});
    consent::put_record(&w.pool, w.tenant, "yes", &record("yes", 1, granted), now)
        .await
        .unwrap();
    let yes = entered(&w.event("yes", "go", json!({})).await);
    let unknown = entered(&w.event("unknown", "go", json!({})).await);
    w.settle().await;
    // A record cannot permit SMS, which PyConsent has no purpose for.
    assert_eq!(
        w.statuses(yes).await,
        pairs(&[("mail", "sent"), ("text", "queued"), ("receipt", "sent")])
    );
    let want = pairs(&[("mail", "queued"), ("text", "queued"), ("receipt", "queued")]);
    assert_eq!(w.statuses(unknown).await, want, "held, and the receipt waits its turn");
    // Permission arrives, and the held message goes out.
    consent::put_record(
        &w.pool,
        w.tenant,
        "unknown",
        &record("u", 1, json!({"marketing_email": true})),
        now,
    )
    .await
    .unwrap();
    w.later(Duration::minutes(2)).await;
    assert_eq!(w.statuses(unknown).await[0].1, "sent");
}

#[sqlx::test(migrations = "./migrations")]
async fn withdrawal_stops_messages_at_once_and_gaps_hold_them(pool: PgPool) {
    let w = World::new(pool);
    let now = w.clock.now();
    w.publish(
        "j",
        on(
            "go",
            "mail",
            json!([message("mail", "email", "marketing", "text"),
        message("text", "sms", "marketing", "end"), {"id": "end", "kind": "end"}]),
        ),
    )
    .await;
    let apply = |e: Value| {
        let (pool, tenant) = (w.pool.clone(), w.tenant);
        async move { consent::apply(&pool, tenant, &e, now).await.unwrap() }
    };
    let granted = record("s1", 1, json!({"marketing_email": "granted"}));
    let first = apply(change("s1", 1, "consent.created", json!({"record": granted}))).await;
    assert_eq!((first.status, first.customer_id), (Applied::Applied, None));
    consent::link(&w.pool, w.tenant, "s1", "ann", now).await.unwrap();

    // Revision 2 never came, so the record may be out of date: wait.
    let r = apply(change(
        "s1",
        3,
        "consent.updated",
        json!({"changes": {"purposes": {"analytics": "granted"}}}),
    ))
    .await;
    assert_eq!((r.status, r.needs_reconciliation), (Applied::Gap, true));
    let id = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    assert_eq!(w.statuses(id).await[0].1, "queued");
    let full = record("s1", 3, json!({"marketing_email": "granted"}));
    apply(change("s1", 3, "consent.reconciled", json!({"record": full}))).await;
    w.later(Duration::minutes(2)).await;
    assert_eq!(w.statuses(id).await[0].1, "sent");

    // A full withdrawal stops every channel, even across a gap, and even for
    // a message a worker is already preparing.
    let id = entered(&w.event("ann", "go", json!({})).await);
    while w.runner().run_due(50).await.unwrap() > 0 {}
    w.fake.delay_ms.store(0, Ordering::SeqCst);
    let withdrawn = apply(change("s1", 9, "consent.withdrawn", json!({}))).await;
    assert_eq!(withdrawn.status, Applied::Applied);
    w.settle().await;
    assert_eq!(
        w.statuses(id).await,
        pairs(&[("mail", "suppressed"), ("text", "suppressed")])
    );
    let seen: String = sqlx::query_scalar("SELECT detail::text FROM outbox_messages WHERE execution_id=$1 LIMIT 1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(seen.contains("withdrawn"), "{seen}");
}

#[sqlx::test(migrations = "./migrations")]
async fn restrictions_and_objections(pool: PgPool) {
    let w = World::new(pool);
    w.all_messages().await;
    w.restrict("obj", "direct_marketing").await;
    let id = entered(&w.event("obj", "go", json!({})).await);
    w.settle().await;
    assert_eq!(
        w.statuses(id).await,
        pairs(&[("mail", "suppressed"), ("text", "suppressed"), ("receipt", "sent")])
    );

    let j = w
        .publish(
            "wait",
            on(
                "start",
                "d",
                json!([
        {"id": "d", "kind": "delay", "seconds": 60, "next": "mail"},
        message("mail", "email", "transactional", "end"), {"id": "end", "kind": "end"}]),
            ),
        )
        .await;
    let id = entered(&w.event("rex", "start", json!({})).await);
    w.settle().await;
    w.restrict("rex", "all").await;
    w.later(Duration::hours(1)).await;
    let i = w.look(id).await;
    assert_eq!((i.execution.status.as_str(), i.messages.len()), ("exited", 0));
    let refused = w.intake().trigger(w.tenant, j, "rex", "k", json!({})).await.unwrap();
    assert!(format!("{refused:?}").contains("restricted"), "{refused:?}");
    privacy::lift(&w.pool, w.tenant, "rex", "all", "ops", w.clock.now())
        .await
        .unwrap();
    let back = w.intake().trigger(w.tenant, j, "rex", "k2", json!({})).await.unwrap();
    assert!(format!("{back:?}").contains("Entered"), "{back:?}");
    // It follows the person when PyCustomerHub merges two profiles.
    w.restrict("old", "all").await;
    w.intake().merge_customers(w.tenant, "old", "new").await.unwrap();
    let refused = w.intake().trigger(w.tenant, j, "new", "k3", json!({})).await.unwrap();
    assert!(format!("{refused:?}").contains("restricted"), "{refused:?}");
}

#[sqlx::test(migrations = "./migrations")]
async fn transactional_messages_neither_use_nor_need_contact_limits(pool: PgPool) {
    let w = World::new(pool);
    sqlx::query(
        "INSERT INTO contact_limits (id, tenant_id, channel, max_messages, window_seconds, created_at) VALUES ($1,$2,NULL,1,86400,now())",
    )
    .bind(Uuid::new_v4())
    .bind(w.tenant)
    .execute(&w.pool)
    .await
    .unwrap();
    let id = {
        let nodes = json!([message("r1", "email", "transactional", "m1"), message("m1", "email", "marketing", "m2"),
            message("m2", "email", "marketing", "r2"), message("r2", "email", "transactional", "end"), {"id": "end", "kind": "end"}]);
        w.publish("j", on("go", "r1", nodes)).await;
        entered(&w.event("c", "go", json!({})).await)
    };
    w.settle().await;
    let want = pairs(&[("r1", "sent"), ("m1", "sent"), ("m2", "suppressed"), ("r2", "sent")]);
    assert_eq!(w.statuses(id).await, want);
}

#[sqlx::test(migrations = "./migrations")]
async fn an_erased_person_stays_erased(pool: PgPool) {
    let w = World::new(pool);
    let j = w.all_messages().await;
    let now = w.clock.now();
    w.intake().merge_customers(w.tenant, "old-id", "ann").await.unwrap();
    consent::put_record(
        &w.pool,
        w.tenant,
        "ann",
        &record("s1", 1, json!({"marketing_email": true})),
        now,
    )
    .await
    .unwrap();
    w.event("ann", "go", json!({"email": "ann@example.com"})).await;
    w.settle().await;
    w.intake().erase_customer(w.tenant, "ann", "test").await.unwrap();

    for id in ["ann", "old-id"] {
        let e = Event {
            event_id: Uuid::new_v4(),
            event_type: "go".into(),
            customer_id: id.into(),
            occurred_at: now,
            data: json!(null),
            batch_id: None,
        };
        // Broken data about them must not land in quarantine either.
        assert!(matches!(
            w.intake().receive(w.tenant, "t", e).await.unwrap(),
            Received::Erased
        ));
        let c = AudienceChange {
            audience_id: "a".into(),
            customer_id: id.into(),
            entered: true,
            occurred_at: now,
            seed: false,
            batch_id: None,
        };
        assert!(matches!(
            w.intake().receive_audience_change(w.tenant, "t", c).await.unwrap(),
            Received::Erased
        ));
        assert!(matches!(
            w.intake().trigger(w.tenant, j, id, "k", json!({})).await,
            Err(Error::Erased)
        ));
        // A push token issued before the erasure is still valid for an hour.
        let secret = "0123456789abcdef0123456789abcdef";
        let who = push::read_client_token(secret, &push::client_token(secret, w.tenant, id).0).unwrap();
        let device = Registration {
            platform: Platform::Android,
            token: "t".into(),
            keys: None,
        };
        assert!(matches!(
            push::register(&w.pool, &[], &who, &device).await,
            Err(Error::Erased)
        ));
    }
    let e = change(
        "s1",
        2,
        "consent.updated",
        json!({"changes": {"purposes": {"analytics": true}}}),
    );
    assert_eq!(
        consent::apply(&w.pool, w.tenant, &e, now).await.unwrap().status,
        Applied::Erased
    );

    // Nothing anywhere still names them.
    let tables: Vec<String> = sqlx::query_scalar("SELECT tablename::text FROM pg_tables WHERE schemaname='public'")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    for t in tables {
        let rows: Vec<String> = sqlx::query_scalar(&format!("SELECT t::text FROM \"{t}\" t"))
            .fetch_all(&w.pool)
            .await
            .unwrap();
        for r in rows {
            assert!(
                !["ann@", "\"ann\"", "(ann,", ",ann,", "old-id", "s1"]
                    .iter()
                    .any(|x| r.contains(x)),
                "{t}: {r}"
            );
        }
    }
    privacy::forget_erasure(&w.intake(), w.tenant, "ann", "ops")
        .await
        .unwrap();
    entered(&w.event("ann", "go", json!({})).await);
}

/// What PyTagShield sends for this id under the salt "salt".
fn scrambled(id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{}", hex::encode(Sha256::digest(format!("salt\u{1f}{id}"))))
}

struct Tags {
    w: World,
    intake: Intake,
}
impl Tags {
    fn new(pool: PgPool, salt: Option<&str>) -> Self {
        let w = World::new(pool);
        let intake = Intake {
            tag_salt: salt.map(String::from),
            ..w.intake()
        };
        Tags { w, intake }
    }
    /// A visit as PyTagShield reports it; what became of it.
    async fn visit(&self, visitor: &str, customer: Option<&str>) -> String {
        let properties = customer.map_or(json!({}), |c| json!({"customer_id": c}));
        let e: TagEvent = serde_json::from_value(json!({"schema": "pytagshield.event.v1", "event_id": Uuid::new_v4(),
            "event": "page_view", "distinct_id": visitor, "timestamp": self.w.clock.now(), "properties": properties}))
        .unwrap();
        let done = from_pytagshield(&self.intake, self.w.tenant, false, e).await.unwrap();
        done["result"].as_str().unwrap().to_string()
    }
    async fn ask(&self, kind: &str, subject: &str, identifiers: Value) -> privacy::Answer {
        let task = json!({"schema": "dsr-task.v1", "task_id": "t", "request_id": "r", "request_type": kind,
            "subject_id": subject, "identifiers": identifiers});
        let task = serde_json::from_value(task).unwrap();
        privacy::handle(&self.intake, self.w.tenant, &task).await.unwrap()
    }
    async fn visitors(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT DISTINCT anonymous_id FROM analytics_events WHERE tenant_id=$1 AND anonymous_id IS NOT NULL ORDER BY 1",
        )
        .bind(self.w.tenant)
        .fetch_all(&self.w.pool)
        .await
        .unwrap()
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn erasure_finds_visits_under_a_scrambled_id(pool: PgPool) {
    for salt in [None, Some("salt")] {
        let t = Tags::new(pool.clone(), salt);
        t.w.event("ann", "go", json!({"anonymous_id": "browser-1"})).await;
        // By the customer id, and by a browser id only PyOutreach knows about.
        let hers = [scrambled("ann"), scrambled("browser-1")];
        for v in &hers {
            assert_eq!(t.visit(v, None).await, "accepted");
        }
        t.visit(&scrambled("bob"), None).await;

        let found = t.ask("access", "ann", json!({"profile_id": "ann"})).await.data.unwrap();
        let shown = found["analytics"].as_array().unwrap().len();
        assert_eq!(shown, if salt.is_some() { 3 } else { 1 }, "{found}");

        let answer = t.ask("erasure", "ann", json!({"profile_id": "ann"})).await;
        assert_eq!(answer.outcome, "done");
        let left = t.visitors().await;
        if salt.is_none() {
            assert_eq!(left.len(), 3, "the gap the setting closes");
            continue;
        }
        assert_eq!(left, [scrambled("bob")]);
        for v in &hers {
            assert_eq!(t.visit(v, None).await, "erased");
        }
        assert_eq!(t.visit(&scrambled("bob"), None).await, "accepted");

        // She comes back, and so do her visits.
        privacy::forget_erasure(&t.intake, t.w.tenant, "ann", "ops")
            .await
            .unwrap();
        assert_eq!(t.visit(&scrambled("ann"), Some("ann")).await, "accepted");
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn an_id_in_the_request_finds_its_scrambled_visits(pool: PgPool) {
    let t = Tags::new(pool, Some("salt"));
    // Nothing else is known about this person.
    t.visit(&scrambled("s-1"), None).await;
    assert_eq!(t.ask("erasure", "s-1", json!({})).await.outcome, "done");
    assert_eq!(t.ask("erasure", "s-1", json!({})).await.outcome, "not_found");
    assert_eq!(t.visit(&scrambled("s-1"), None).await, "erased");

    // The visits say which customer the person in the request is.
    t.visit(&scrambled("Cy@Example.com"), Some("cy")).await;
    t.w.event("cy", "go", json!({})).await;
    let answer = t.ask("erasure", "s-2", json!({"email": "Cy@Example.com"})).await;
    assert_eq!(answer.outcome, "done");
    assert_eq!(t.visitors().await, Vec::<String>::new());
    let again = t.intake.receive(
        t.w.tenant,
        "t",
        Event {
            event_id: Uuid::new_v4(),
            event_type: "go".into(),
            customer_id: "cy".into(),
            occurred_at: t.w.clock.now(),
            data: json!({}),
            batch_id: None,
        },
    );
    assert!(matches!(again.await.unwrap(), Received::Erased));

    // An address that finds nobody is still not "not found".
    let answer = t.ask("erasure", "s-3", json!({"email": "no@example.com"})).await;
    assert_eq!(answer.outcome, "failed");
}

#[sqlx::test(migrations = "./migrations")]
async fn a_shared_browser_known_as_someone_else_stays(pool: PgPool) {
    let t = Tags::new(pool, Some("salt"));
    t.w.event("ann", "go", json!({"anonymous_id": "browser-1"})).await;
    let shared = scrambled("browser-1");
    t.visit(&shared, Some("bob")).await;
    t.w.intake()
        .merge_customers(t.w.tenant, "ann-old", "ann")
        .await
        .unwrap();
    t.visit(&scrambled("ann-old"), None).await;

    let identifiers = json!({"profile_id": "ann", "anonymous_id": "browser-1"});
    let found = t.ask("access", "ann", identifiers.clone()).await.data.unwrap();
    assert!(!found.to_string().contains(&shared), "{found}");
    assert_eq!(t.ask("erasure", "ann", identifiers).await.outcome, "done");
    assert_eq!(t.visitors().await, std::slice::from_ref(&shared));
    assert_eq!(t.visit(&shared, None).await, "accepted");
    assert_eq!(t.visit(&scrambled("ann-old"), None).await, "erased");
}
