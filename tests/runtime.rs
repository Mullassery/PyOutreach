//! Runs against a real Postgres. `sqlx::test` creates a database per test and
//! fails, rather than skips, when DATABASE_URL is missing.

mod support;
use std::sync::atomic::Ordering::SeqCst;

use chrono::Duration;
use pyoutreach::executions::{control, Control};
use pyoutreach::graph::Graph;
use pyoutreach::intake::{AudienceOutcome, Entry};
use pyoutreach::outbox::SendError;
use pyoutreach::Error;
use serde_json::{json, Value};
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

type Failure = fn() -> SendError;

fn one_email() -> Value {
    on("go", "mail", json!([msg("mail", "email", "end"), end()]))
}

// ---- Defects reproduced in PyCustomerHub's engine (report 11) ----

#[sqlx::test]
async fn j1_only_the_published_version_accepts_entries(pool: PgPool) {
    let w = World::new(pool);
    let id = w.publish("j", one_email()).await;
    let old = entered(&w.event("ann", "go", json!({})).await);
    w.journeys()
        .save_draft(id, &on("go", "end", json!([end()])), 1)
        .await
        .unwrap();
    assert_eq!(w.journeys().publish(id).await.unwrap().version, 2);

    let new = entered(&w.event("bob", "go", json!({})).await);
    assert_eq!(
        (w.look(old).await.execution.version, w.look(new).await.execution.version),
        (1, 2)
    );
    // The execution already under way still follows version 1.
    w.settle().await;
    assert_eq!(path(&w.look(old).await), ["mail", "end"]);
    assert_eq!(path(&w.look(new).await), ["end"]);

    // Versions cannot be changed, even by hand.
    let e = sqlx::query("UPDATE journey_versions SET graph='{}'")
        .execute(&w.pool)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("immutable"));
}

#[sqlx::test]
async fn j2_redelivered_events_do_nothing_more(pool: PgPool) {
    let w = World::new(pool);
    w.publish("j", one_email()).await;
    let id = Uuid::new_v4();
    let mut tasks = vec![];
    for _ in 0..8 {
        let w = w.clone();
        tasks.push(tokio::spawn(
            async move { w.event_as(id, "ann", "go", json!({})).await },
        ));
    }
    let mut entries = 0;
    for t in tasks {
        entries += t.await.unwrap().entries.len();
    }
    w.settle().await;
    assert_eq!(entries, 1);
    assert_eq!(w.sent().len(), 1);
}

/// A new worker for every step, and one that dies holding the lease before
/// every step. Nothing is lost or repeated.
#[sqlx::test]
async fn j3_a_worker_dying_at_any_step_loses_nothing(pool: PgPool) {
    let w = World::new(pool);
    let graph = on(
        "go",
        "a",
        json!([
            msg("a", "email", "d"),
            {"id": "d", "kind": "delay", "seconds": 3600, "next": "s"},
            {"id": "s", "kind": "split", "branches": [{"weight": 1, "next": "b"}]},
            msg("b", "sms", "end"), end()
        ]),
    );
    let parsed = Graph::parse_and_validate(&graph).unwrap();
    w.publish("j", graph).await;
    let id = entered(&w.event("ann", "go", json!({})).await);

    let mut deaths = 0;
    while w.look(id).await.execution.finished_at.is_none() {
        // Dies after claiming, before committing.
        if w.runner().claim(1).await.unwrap().is_empty() {
            w.clock.advance(Duration::minutes(10));
            continue;
        }
        deaths += 1;
        assert!(
            w.runner().claim(1).await.unwrap().is_empty(),
            "a live lease is respected"
        );
        w.clock.advance(Duration::seconds(61));
        // The next worker does exactly one step, then dies too.
        let claim = w.runner().claim(1).await.unwrap().remove(0);
        w.runner().step(&claim, &parsed).await.unwrap();
        w.clock.advance(Duration::seconds(61));
    }
    assert!(deaths >= 5);
    let i = w.look(id).await;
    assert_eq!(i.execution.status, "completed");
    assert_eq!(path(&i), ["a", "d", "s", "b", "end"]);
    assert_eq!(i.messages.len(), 2);
}

#[sqlx::test]
async fn j3_an_interrupted_send_is_never_reported_as_sent(pool: PgPool) {
    for dedup in [false, true] {
        let w = World::new(pool.clone());
        w.publish("j", one_email()).await;
        let id = entered(&w.event("ann", "go", json!({})).await);
        w.runner().run_due(10).await.unwrap();
        w.fake.dedup.store(dedup, SeqCst);
        // The worker got as far as `sending`, then died.
        sqlx::query("UPDATE outbox_messages SET status='sending', lease_until=now(), repeatable=$2 WHERE tenant_id=$1")
            .bind(w.tenant)
            .bind(dedup)
            .execute(&w.pool)
            .await
            .unwrap();
        w.later(Duration::seconds(61)).await;
        let m = w.look(id).await.messages.remove(0);
        let expected = if dedup { ("sent", 1) } else { ("unknown", 0) };
        assert_eq!((m.status.as_str(), w.sent().len()), expected);
    }
}

#[sqlx::test]
async fn j4_parallel_workers_run_each_step_once(pool: PgPool) {
    let w = World::new(pool);
    w.publish(
        "j",
        on(
            "go",
            "a",
            json!([msg("a", "email", "b"), msg("b", "email", "end"), end()]),
        ),
    )
    .await;
    let mut ids = vec![];
    for i in 0..40 {
        ids.push(entered(&w.event(&format!("c{i}"), "go", json!({})).await));
    }
    let workers: Vec<_> = (0..6)
        .map(|_| {
            let w = w.clone();
            tokio::spawn(async move { w.settle().await })
        })
        .collect();
    for t in workers {
        t.await.unwrap();
    }
    w.settle().await;
    for id in ids {
        let i = w.look(id).await;
        assert_eq!(path(&i), ["a", "b", "end"]);
        assert!(i.messages.iter().all(|m| m.status == "sent" && m.attempts == 1));
    }
    assert_eq!(w.sent().len(), 80);
}

/// A worker that stalls past its lease must not be able to write.
#[sqlx::test]
async fn j4_a_stalled_worker_is_fenced_off(pool: PgPool) {
    let w = World::new(pool);
    let graph = one_email();
    let parsed = Graph::parse_and_validate(&graph).unwrap();
    w.publish("j", graph).await;
    let id = entered(&w.event("ann", "go", json!({})).await);
    let stalled = w.runner().claim(1).await.unwrap().remove(0);
    w.later(Duration::seconds(61)).await;
    assert_eq!(w.look(id).await.execution.status, "completed");
    w.runner().step(&stalled, &parsed).await.unwrap();
    let i = w.look(id).await;
    assert_eq!((i.messages.len(), i.steps.len()), (1, 2));
}

/// Scenario 4: several journeys, several workers, one customer.
#[sqlx::test]
async fn j5_contact_limits_hold_across_parallel_journeys(pool: PgPool) {
    let w = World::new(pool);
    for (channel, max) in [(None, 3), (Some("sms"), 1)] {
        sqlx::query("INSERT INTO contact_limits VALUES (gen_random_uuid(),$1,$2,$3,86400,now())")
            .bind(w.tenant)
            .bind(channel)
            .bind(max)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    for i in 0..10 {
        let channel = if i < 5 { "sms" } else { "email" };
        w.publish(
            &format!("j{i}"),
            on("go", "m", json!([msg("m", channel, "end"), end()])),
        )
        .await;
    }
    assert_eq!(w.event("ann", "go", json!({})).await.entries.len(), 10);
    w.runner().run_due(50).await.unwrap();
    w.fake.delay_ms.store(30, SeqCst);
    let senders: Vec<_> = (0..4)
        .map(|_| {
            let w = w.clone();
            tokio::spawn(async move { w.outbox().deliver_due(3).await.unwrap() })
        })
        .collect();
    for t in senders {
        t.await.unwrap();
    }
    w.settle().await;
    let sent = w.sent();
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(sent.iter().filter(|s| s.starts_with("sms")).count() <= 1, "{sent:?}");
    // A day later there is room again.
    w.clock.advance(Duration::hours(25));
    w.event("ann", "go", json!({})).await;
    w.settle().await;
    assert_eq!(w.sent().len(), 6);
}

#[sqlx::test]
async fn j6_invalid_graphs_cannot_go_live_and_one_bad_run_blocks_nobody(pool: PgPool) {
    let w = World::new(pool);
    let bad = on(
        "go",
        "a",
        json!([{"id": "a", "kind": "delay", "seconds": 5, "next": "nope"}]),
    );
    let j = w.journeys().create("bad", &bad).await.unwrap();
    match w.journeys().publish(j.id).await {
        Err(Error::Issues(i)) => assert_eq!(i[0].code, "missing_target"),
        other => panic!("{other:?}"),
    }
    w.publish("ok", one_email()).await;
    let broken = entered(&w.event("ann", "go", json!({})).await);
    let healthy = entered(&w.event("bob", "go", json!({})).await);
    sqlx::query("UPDATE executions SET current_node='gone' WHERE id=$1")
        .bind(broken)
        .execute(&w.pool)
        .await
        .unwrap();
    w.settle().await;
    assert_eq!(w.look(healthy).await.execution.status, "completed");
    let b = w.look(broken).await;
    assert_eq!(b.execution.status, "failed");
    assert!(b.execution.last_error.unwrap().contains("gone"));
    assert_eq!(b.steps.last().unwrap().phase, "failed");
}

// ---- Waiting for events ----

fn cart() -> Value {
    on(
        "cart.updated",
        "mail",
        json!([
            msg("mail", "email", "wait1"),
            {"id": "wait1", "kind": "wait_for_event", "timeout_seconds": 86400, "on_timeout": "text",
             "branches": [{"event_type": "purchase", "next": "bought"}]},
            msg("text", "sms", "wait2"),
            {"id": "wait2", "kind": "wait_for_event", "timeout_seconds": 86400, "on_timeout": "end",
             "branches": [{"event_type": "purchase", "next": "bought"}]},
            {"id": "bought", "kind": "exit", "reason": "converted"}, end()
        ]),
    )
}

#[sqlx::test]
async fn scenario_1_abandoned_cart(pool: PgPool) {
    let w = World::new(pool);
    w.publish("cart", cart()).await;
    // Buys within the day: no SMS.
    let a = entered(&w.event("ann", "cart.updated", json!({})).await);
    w.settle().await;
    let i = w.look(a).await;
    assert_eq!(
        (i.execution.status.as_str(), i.waiting_for_events.as_slice()),
        ("waiting", &["purchase".to_string()][..])
    );
    w.clock.advance(Duration::hours(3));
    assert_eq!(w.event("ann", "purchase", json!({"total": 9})).await.woken, 1);
    w.settle().await;
    let i = w.look(a).await;
    assert_eq!(i.execution.exit_reason.as_deref(), Some("converted"));
    assert_eq!(i.execution.event.unwrap()["data"]["total"], 9);
    assert!(i.waiting_for_events.is_empty());
    assert_eq!(w.sent(), ["email:mail"]);

    // Never buys: email, SMS, then completes.
    let b = entered(&w.event("bob", "cart.updated", json!({})).await);
    w.settle().await;
    w.later(Duration::hours(25)).await;
    assert_eq!(w.look(b).await.execution.current_node, "wait2");
    w.later(Duration::hours(25)).await;
    assert_eq!(path(&w.look(b).await), ["mail", "wait1", "text", "wait2", "end"]);
    assert_eq!(w.sent(), ["email:mail", "email:mail", "sms:text"]);
}

#[sqlx::test]
async fn scenario_2_onboarding_branches_on_the_profile(pool: PgPool) {
    let w = World::new(pool);
    w.publish(
        "onboarding",
        on(
            "registered",
            "welcome",
            json!([
                msg("welcome", "email", "wait"),
                {"id": "wait", "kind": "wait_for_event", "timeout_seconds": 172800, "on_timeout": "check",
                 "branches": [{"event_type": "activated", "next": "active"}]},
                {"id": "check", "kind": "condition", "if_true": "tips", "if_false": "nudge", "condition":
                    {"compare": {"source": "profile", "path": ["core/person@1.0", "first_name"], "op": "exists"}}},
                msg("tips", "email", "end"), msg("nudge", "email", "end"),
                {"id": "active", "kind": "exit", "reason": "activated"}, end()
            ]),
        ),
    )
    .await;
    let a = entered(&w.event("ann", "registered", json!({})).await);
    let b = entered(&w.event("bob", "registered", json!({})).await);
    w.settle().await;
    w.event("ann", "activated", json!({})).await;
    *w.fake.profile.lock().unwrap() = json!({"core/person@1.0": {"first_name": "Bob"}});
    w.later(Duration::hours(49)).await;
    assert_eq!(w.look(a).await.execution.exit_reason.as_deref(), Some("activated"));
    let i = w.look(b).await;
    assert_eq!(path(&i), ["welcome", "wait", "check", "tips", "end"]);
    // The debugger can show what was compared.
    let check = i.steps.iter().find(|s| s.node_id == "check").unwrap();
    assert_eq!(check.detail["trace"]["compared"]["actual"], "Bob");
}

#[sqlx::test]
async fn scenario_3_renewal_routes_failed_payment_to_recovery(pool: PgPool) {
    let w = World::new(pool);
    w.publish("renewal", on("renewal.due", "notice", json!([
        msg("notice", "email", "pay"),
        {"id": "pay", "kind": "wait_for_event", "timeout_seconds": 604800, "on_timeout": "recover", "branches": [
            {"event_type": "payment", "next": "paid", "condition":
                {"compare": {"source": "event", "path": ["status"], "op": "eq", "value": "succeeded"}}},
            {"event_type": "payment", "next": "recover", "condition":
                {"compare": {"source": "event", "path": ["status"], "op": "eq", "value": "failed"}}}]},
        msg("recover", "sms", "end"),
        {"id": "paid", "kind": "exit", "reason": "renewed"}, end()
    ]))).await;
    let mut ids = vec![];
    for (c, status) in [("ann", "succeeded"), ("bob", "failed"), ("cid", "processing")] {
        ids.push(entered(&w.event(c, "renewal.due", json!({})).await));
        w.settle().await;
        w.event(c, "payment", json!({"status": status})).await;
    }
    w.settle().await;
    let mut ends = vec![];
    for id in &ids {
        let i = w.look(*id).await;
        ends.push((i.execution.status, i.execution.exit_reason));
    }
    assert_eq!(ends[0], ("exited".into(), Some("renewed".into())));
    assert_eq!(ends[1], ("completed".into(), None));
    assert_eq!(ends[2].0, "waiting", "an event that matches no branch changes nothing");
    assert_eq!(w.sent().iter().filter(|s| *s == "sms:recover").count(), 1);
}

#[sqlx::test]
async fn an_event_before_the_wait_begins_still_counts(pool: PgPool) {
    let w = World::new(pool);
    w.publish("cart", cart()).await;
    let id = entered(&w.event("ann", "cart.updated", json!({})).await);
    // Arrives while the email step is still to run.
    w.event("ann", "purchase", json!({})).await;
    w.settle().await;
    assert_eq!(w.look(id).await.execution.exit_reason.as_deref(), Some("converted"));
}

/// Event and wait racing on separate connections must never miss each other.
#[sqlx::test]
async fn events_racing_the_wait_are_never_missed(pool: PgPool) {
    let w = World::new(pool);
    w.publish("cart", cart()).await;
    let mut ids = vec![];
    for i in 0..40 {
        ids.push((
            format!("c{i}"),
            entered(&w.event(&format!("c{i}"), "cart.updated", json!({})).await),
        ));
    }
    let runner = {
        let w = w.clone();
        tokio::spawn(async move { w.settle().await })
    };
    let buyers: Vec<_> = ids
        .iter()
        .cloned()
        .map(|(c, _)| {
            let w = w.clone();
            tokio::spawn(async move { w.event(&c, "purchase", json!({})).await })
        })
        .collect();
    for b in buyers {
        b.await.unwrap();
    }
    runner.await.unwrap();
    w.settle().await;
    for (c, id) in ids {
        assert_eq!(
            w.look(id).await.execution.exit_reason.as_deref(),
            Some("converted"),
            "{c}"
        );
    }
}

#[sqlx::test]
async fn one_event_satisfies_only_one_wait(pool: PgPool) {
    let w = World::new(pool);
    let wait = |id: &str, next: &str| {
        json!({"id": id, "kind": "wait_for_event", "timeout_seconds": 60, "on_timeout": "end",
               "branches": [{"event_type": "visit", "next": next}]})
    };
    w.publish(
        "j",
        on(
            "go",
            "first",
            json!([wait("first", "second"), wait("second", "twice"),
        {"id": "twice", "kind": "exit", "reason": "two visits"}, end()]),
        ),
    )
    .await;
    let id = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    w.event("ann", "visit", json!({})).await;
    w.settle().await;
    assert_eq!(w.look(id).await.execution.current_node, "second");
    w.event("ann", "visit", json!({})).await;
    w.settle().await;
    assert_eq!(w.look(id).await.execution.exit_reason.as_deref(), Some("two visits"));
}

/// Workers were down over the deadline: arrival time decides, not when the
/// worker got round to it.
#[sqlx::test]
async fn a_late_worker_does_not_change_the_outcome(pool: PgPool) {
    let w = World::new(pool);
    w.publish("cart", cart()).await;
    let mut ids = vec![];
    for c in ["in time", "too late"] {
        ids.push(entered(&w.event(c, "cart.updated", json!({})).await));
    }
    w.settle().await;
    w.clock.advance(Duration::hours(23));
    w.event("in time", "purchase", json!({})).await;
    w.clock.advance(Duration::hours(2));
    w.event("too late", "purchase", json!({})).await;
    w.runner().run_due(10).await.unwrap();
    assert_eq!(path(&w.look(ids[0]).await), ["mail", "wait1", "bought"]);
    assert_eq!(&path(&w.look(ids[1]).await)[..3], ["mail", "wait1", "text"]);
}

// ---- Entry rules ----

#[sqlx::test]
async fn reentry_rules(pool: PgPool) {
    let w = World::new(pool);
    let with = |mode: Value| {
        let mut g = on(
            "go",
            "d",
            json!([{"id": "d", "kind": "delay", "seconds": 60, "next": "end"}, end()]),
        );
        g["reentry"] = mode;
        g
    };
    let names = ["once", "after", "always"];
    let modes = [
        json!({"mode": "once"}),
        json!({"mode": "after_exit", "cooldown_seconds": 3600}),
        json!({"mode": "always"}),
    ];
    let mut ids = vec![];
    for (n, m) in names.iter().zip(modes) {
        ids.push(w.publish(n, with(m)).await);
    }
    let enter = || async {
        let r = w.event("ann", "go", json!({})).await;
        ids.iter()
            .map(|id| {
                r.entries
                    .iter()
                    .any(|e| matches!(e, Entry::Entered { journey_id, .. } if journey_id == id))
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(enter().await, [true, true, true]);
    assert_eq!(enter().await, [false, false, true], "while still inside");
    w.settle().await;
    w.later(Duration::seconds(61)).await;
    assert_eq!(enter().await, [false, false, true], "during the cooldown");
    w.later(Duration::seconds(3600)).await;
    assert_eq!(enter().await, [false, true, true], "after the cooldown");
}

/// Two appointments, one cancelled: only that one reacts.
#[sqlx::test]
async fn keyed_journeys_do_not_mix(pool: PgPool) {
    let w = World::new(pool);
    let mut g = on(
        "booked",
        "wait",
        json!([
            {"id": "wait", "kind": "wait_for_event", "timeout_seconds": 3600, "on_timeout": "remind",
             "branches": [{"event_type": "cancelled", "next": "gone"}]},
            msg("remind", "sms", "end"), {"id": "gone", "kind": "exit", "reason": "cancelled"}, end()
        ]),
    );
    g["trigger"]["key"] = json!(["appointment_id"]);
    w.publish("reminder", g).await;
    let a = entered(&w.event("ann", "booked", json!({"appointment_id": 1})).await);
    let b = entered(&w.event("ann", "booked", json!({"appointment_id": 2})).await);
    let again = w.event("ann", "booked", json!({"appointment_id": 2})).await;
    assert!(matches!(again.entries[0], Entry::NotEligible { .. }));
    assert!(matches!(
        w.event("ann", "booked", json!({})).await.entries[0],
        Entry::NotEligible { .. }
    ));
    w.settle().await;
    w.event("ann", "cancelled", json!({"appointment_id": 1})).await;
    w.settle().await;
    w.later(Duration::hours(2)).await;
    assert_eq!(w.look(a).await.execution.exit_reason.as_deref(), Some("cancelled"));
    assert_eq!(path(&w.look(b).await), ["wait", "remind", "end"]);
    assert_eq!(w.sent().len(), 1);
}

#[sqlx::test]
async fn triggers_by_api_and_condition(pool: PgPool) {
    let w = World::new(pool);
    let api = json!({"trigger": {"kind": "api"}, "entry": "c", "nodes": [
        {"id": "c", "kind": "condition", "if_true": "yes", "if_false": "end", "condition":
            {"compare": {"source": "vars", "path": ["vip"], "op": "eq", "value": true}}},
        {"id": "yes", "kind": "exit", "reason": "vip"}, end()]});
    let id = w.publish("api", api).await;
    let t = |key: &'static str| {
        let w = w.clone();
        async move {
            w.intake()
                .trigger(w.tenant, id, "ann", key, json!({"vip": true}))
                .await
                .unwrap()
        }
    };
    let Entry::Entered { execution_id, .. } = t("k1").await else {
        panic!()
    };
    assert!(matches!(t("k1").await, Entry::Duplicate { .. }));
    w.settle().await;
    assert_eq!(w.look(execution_id).await.execution.exit_reason.as_deref(), Some("vip"));

    w.journeys().unpublish(id).await.unwrap();
    assert!(matches!(
        w.intake().trigger(w.tenant, id, "bob", "k", json!({})).await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        w.intake().trigger(Uuid::new_v4(), id, "bob", "k", json!({})).await,
        Err(Error::NotFound(_))
    ));

    let mut big = one_email();
    big["trigger"]["condition"] = json!({"compare": {"source": "event", "path": ["total"], "op": "gte", "value": 100}});
    w.publish("big spenders", big).await;
    assert!(w.event("ann", "go", json!({"total": 99})).await.entries.is_empty());
    assert_eq!(w.event("ann", "go", json!({"total": 100})).await.entries.len(), 1);
}

// ---- Audiences, by PyReverseETL or PyCustomerHub ----

#[sqlx::test]
async fn audience_changes_start_journeys_only_on_real_transitions(pool: PgPool) {
    let w = World::new(pool);
    w.publish(
        "vip",
        json!({"trigger": {"kind": "audience_entered", "audience_id": "aud"}, "reentry": {"mode": "always"},
        "entry": "wait", "nodes": [
        {"id": "wait", "kind": "wait_for_event", "timeout_seconds": 3600, "on_timeout": "end",
         "branches": [{"event_type": "audience.exited", "next": "left"}]},
        {"id": "left", "kind": "exit", "reason": "left the audience"}, end()]}),
    )
    .await;
    let AudienceOutcome::Changed(r) = w.audience("ann", true, 10).await else {
        panic!()
    };
    let id = entered(&r);
    // A full refresh, a retry, and an old row arriving late.
    assert_eq!(w.audience("ann", true, 10).await, AudienceOutcome::Unchanged);
    assert_eq!(w.audience("ann", true, 50).await, AudienceOutcome::Unchanged);
    assert_eq!(w.audience("ann", false, 5).await, AudienceOutcome::Stale);
    w.settle().await;
    assert!(matches!(
        w.audience("ann", false, 60).await,
        AudienceOutcome::Changed(_)
    ));
    w.settle().await;
    assert_eq!(
        w.look(id).await.execution.exit_reason.as_deref(),
        Some("left the audience")
    );
    assert_eq!(w.audience("ann", true, 55).await, AudienceOutcome::Stale);
    assert!(matches!(w.audience("ann", true, 70).await, AudienceOutcome::Changed(r) if r.entries.len() == 1));
    // Leaving an audience never joined is not a change.
    assert_eq!(w.audience("bob", false, 1).await, AudienceOutcome::Unchanged);
}

// ---- Governance ----

#[sqlx::test]
async fn consent_denied_suppresses_and_unknown_consent_holds(pool: PgPool) {
    let w = World::new(pool);
    w.publish("j", one_email()).await;
    w.fake.denied.store(true, SeqCst);
    let a = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    let m = w.look(a).await.messages.remove(0);
    assert_eq!(m.status, "suppressed");
    assert_eq!(m.detail.unwrap()["detail"][0]["kind"], "consent_missing");

    w.fake.denied.store(false, SeqCst);
    w.fake.hub_down.store(true, SeqCst);
    let b = entered(&w.event("bob", "go", json!({})).await);
    let c = entered(&w.event("cid", "go", json!({})).await);
    w.settle().await;
    let m = w.look(b).await.messages.remove(0);
    assert_eq!((m.status.as_str(), w.sent().len()), ("queued", 0));
    w.fake.hub_down.store(false, SeqCst);
    sqlx::query("UPDATE outbox_messages SET expires_at=now() WHERE execution_id=$1")
        .bind(c)
        .execute(&w.pool)
        .await
        .unwrap();
    w.later(Duration::seconds(61)).await;
    assert_eq!(w.look(b).await.messages[0].status, "sent");
    assert_eq!(
        w.look(c).await.messages[0].status,
        "expired",
        "a message held too long is not sent late"
    );
}

#[sqlx::test]
async fn provider_failures(pool: PgPool) {
    let w = World::new(pool);
    w.publish("j", one_email()).await;
    let cases: [(Failure, &str); 2] = [
        (|| SendError::Rejected("bad address".into()), "failed"),
        (|| SendError::NoAnswer("timeout".into()), "unknown"),
    ];
    for (i, (f, status)) in cases.into_iter().enumerate() {
        *w.fake.fail_with.lock().unwrap() = Some(f);
        let id = entered(&w.event(&format!("c{i}"), "go", json!({})).await);
        w.settle().await;
        assert_eq!(w.look(id).await.messages[0].status, status);
    }
    // Rate limited: retried with the same message, then delivered once.
    *w.fake.fail_with.lock().unwrap() = Some(|| SendError::NotAccepted("429".into()));
    let id = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    assert_eq!(w.look(id).await.messages[0].status, "queued");
    *w.fake.fail_with.lock().unwrap() = None;
    w.later(Duration::minutes(5)).await;
    let m = w.look(id).await.messages.remove(0);
    assert_eq!((m.status.as_str(), m.attempts, w.sent().len()), ("sent", 2, 1));
    // And never accepted: goes on until the message is too old to send.
    *w.fake.fail_with.lock().unwrap() = Some(|| SendError::NotAccepted("429".into()));
    let id = entered(&w.event("bob", "go", json!({})).await);
    w.settle().await;
    for _ in 0..25 {
        w.later(Duration::hours(1)).await;
    }
    assert_eq!(w.look(id).await.messages[0].status, "expired");
    // Giving up after a lost answer is not a failure: it may have arrived.
    w.fake.dedup.store(true, SeqCst);
    *w.fake.fail_with.lock().unwrap() = Some(|| SendError::NoAnswer("timeout".into()));
    let id = entered(&w.event("cat", "go", json!({})).await);
    w.settle().await;
    *w.fake.fail_with.lock().unwrap() = Some(|| SendError::NotAccepted("429".into()));
    for _ in 0..25 {
        w.later(Duration::hours(1)).await;
    }
    assert_eq!(w.look(id).await.messages[0].status, "unknown");
}

// ---- Operating ----

#[sqlx::test]
async fn profile_outage_retries_then_fails_and_can_be_retried(pool: PgPool) {
    let w = World::new(pool);
    w.publish(
        "j",
        on(
            "go",
            "c",
            json!([
        {"id": "c", "kind": "condition", "if_true": "end", "if_false": "end", "condition":
            {"compare": {"source": "profile", "path": ["x"], "op": "exists"}}}, end()]),
        ),
    )
    .await;
    w.fake.hub_down.store(true, SeqCst);
    let id = entered(&w.event("ann", "go", json!({})).await);
    w.settle().await;
    let e = w.look(id).await.execution;
    assert_eq!((e.status.as_str(), e.attempts), ("pending", 1));
    assert!(e.last_error.unwrap().contains("hub is down"));
    // Half a day without it loses nobody.
    for _ in 0..12 {
        w.later(Duration::hours(1)).await;
    }
    assert_eq!(w.look(id).await.execution.status, "pending");
    for _ in 0..80 {
        w.later(Duration::hours(1)).await;
    }
    let e = w.look(id).await.execution;
    assert_eq!(e.status, "failed");
    assert!(e.last_error.unwrap().contains("hub is down"));
    w.fake.hub_down.store(false, SeqCst);
    control(&w.pool, w.tenant, id, Control::Retry, "op", w.clock.now())
        .await
        .unwrap();
    w.settle().await;
    assert_eq!(w.look(id).await.execution.status, "completed");
}

#[sqlx::test]
async fn pause_resume_cancel(pool: PgPool) {
    let w = World::new(pool);
    w.publish("cart", cart()).await;
    let id = entered(&w.event("ann", "cart.updated", json!({})).await);
    w.settle().await;
    let act = |c| {
        let w = w.clone();
        async move { control(&w.pool, w.tenant, id, c, "op", w.clock.now()).await }
    };
    act(Control::Pause).await.unwrap();
    w.event("ann", "purchase", json!({})).await;
    w.later(Duration::hours(1)).await;
    assert_eq!(w.look(id).await.execution.status, "paused");
    assert!(matches!(act(Control::Retry).await, Err(Error::Conflict(_))));
    act(Control::Resume).await.unwrap();
    w.settle().await;
    assert_eq!(
        w.look(id).await.execution.exit_reason.as_deref(),
        Some("converted"),
        "events while paused still count"
    );

    let id = entered(&w.event("bob", "cart.updated", json!({})).await);
    w.runner().run_due(5).await.unwrap();
    control(&w.pool, w.tenant, id, Control::Cancel, "op", w.clock.now())
        .await
        .unwrap();
    w.later(Duration::hours(30)).await;
    let i = w.look(id).await;
    assert_eq!(
        (i.execution.status.as_str(), i.messages[0].status.as_str()),
        ("cancelled", "cancelled")
    );
    let other = control(&w.pool, Uuid::new_v4(), id, Control::Cancel, "op", w.clock.now()).await;
    assert!(
        matches!(other, Err(Error::NotFound(_))),
        "another tenant cannot touch it"
    );
}

#[sqlx::test]
async fn merged_profiles_keep_their_journeys(pool: PgPool) {
    let w = World::new(pool);
    w.publish("cart", cart()).await;
    w.publish(
        "other",
        on(
            "other",
            "d",
            json!([{"id": "d", "kind": "delay", "seconds": 60, "next": "end"}, end()]),
        ),
    )
    .await;
    let anon = entered(&w.event("anon", "cart.updated", json!({})).await);
    let kept = entered(&w.event("ann", "other", json!({})).await);
    let doubled = entered(&w.event("anon", "other", json!({})).await);
    w.settle().await;
    let merge = |a: &'static str, b: &'static str| {
        let w = w.clone();
        async move { w.intake().merge_customers(w.tenant, a, b).await.unwrap() }
    };
    merge("anon", "ann").await;
    merge("anon", "ann").await; // redelivered
    assert_eq!(
        w.look(doubled).await.execution.exit_reason.as_deref(),
        Some("profile_merged")
    );
    assert_eq!(w.look(kept).await.execution.status, "waiting");
    // The purchase arrives under the surviving id, then a late one under the old id.
    merge("ann", "final").await;
    merge("anon", "ann").await; // redelivered after the second merge
    w.event("anon", "purchase", json!({})).await;
    w.settle().await;
    let e = w.look(anon).await.execution;
    assert_eq!(
        (e.customer_id.as_str(), e.exit_reason.as_deref()),
        ("final", Some("converted"))
    );
}

#[sqlx::test]
async fn erasure_leaves_nothing_behind(pool: PgPool) {
    let w = World::new(pool);
    w.publish("cart", cart()).await;
    w.event("alias-zqx", "cart.updated", json!({"email": "person-zqx@example.com"}))
        .await;
    w.audience("alias-zqx", true, 1).await;
    sqlx::query("INSERT INTO topics VALUES ($1,'offers','Offers','',false,now(),NULL)")
        .bind(w.tenant)
        .execute(&w.pool)
        .await
        .unwrap();
    let no = serde_json::from_value(json!({"topics": {"offers": false}})).unwrap();
    pyoutreach::preferences::choose(&w.pool, w.tenant, "alias-zqx", &no, "page", chrono::Utc::now())
        .await
        .unwrap();
    w.settle().await;
    w.intake()
        .merge_customers(w.tenant, "alias-zqx", "person-zqx")
        .await
        .unwrap();
    w.event("bob", "cart.updated", json!({})).await;
    assert_eq!(
        w.intake().erase_customer(w.tenant, "person-zqx", "dsr").await.unwrap(),
        1
    );
    let tables: Vec<String> = sqlx::query_scalar("SELECT tablename::text FROM pg_tables WHERE schemaname='public'")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    for t in tables {
        let n: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {t} x WHERE x::text LIKE '%zqx%'"))
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "{t} still mentions the erased person");
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM executions")
            .fetch_one(&w.pool)
            .await
            .unwrap(),
        1
    );
}

#[sqlx::test]
async fn drafts_detect_conflicting_edits(pool: PgPool) {
    let w = World::new(pool);
    let j = w.journeys().create("j", &json!({"anything": "goes"})).await.unwrap();
    assert_eq!(
        w.journeys()
            .save_draft(j.id, &one_email(), 1)
            .await
            .unwrap()
            .draft_revision,
        2
    );
    assert!(matches!(
        w.journeys().save_draft(j.id, &one_email(), 1).await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        w.journeys().create("j", &json!({})).await,
        Err(Error::Conflict(_))
    ));
    let copy = w.journeys().duplicate(j.id, "copy").await.unwrap();
    assert_eq!((copy.draft, copy.published_version), (one_email(), None));
}

#[sqlx::test]
async fn after_an_outage_everything_goes_on_from_where_it_was(pool: PgPool) {
    use pyoutreach::recovery::{backlog, resend, retry_runs, Resend, RetryRuns};
    let w = World::new(pool);
    let j = w
        .publish(
            "j",
            on(
                "go",
                "m",
                json!([{"id": "m", "kind": "message", "channel": "email", "template": "hello", "next": "end"}, end()]),
            ),
        )
        .await;
    *w.fake.fail_with.lock().unwrap() = Some(|| SendError::NotAccepted("no connection".into()));
    for who in ["ann", "bob"] {
        w.event(who, "go", json!({})).await;
    }
    w.settle().await;
    let look = || async { backlog(&w.pool, w.tenant, w.clock.now()).await.unwrap() };
    let b = look().await;
    assert_eq!(
        (&b["waiting"][0]["messages"], &b["waiting"][0]["reason"]),
        (&json!(2), &json!("retrying")),
        "{b}"
    );
    // Offline for longer than a message may wait.
    for _ in 0..30 {
        w.later(Duration::hours(1)).await;
    }
    let b = look().await;
    assert_eq!(
        (&b["waiting"], &b["gave_up"][0]["status"]),
        (&json!([]), &json!("expired")),
        "{b}"
    );

    *w.fake.fail_with.lock().unwrap() = None;
    let ask = |v: Value| {
        let w = w.clone();
        async move {
            let r: Resend = serde_json::from_value(v).unwrap();
            resend(&w.pool, w.tenant, &r, "op", w.clock.now()).await
        }
    };
    assert!(ask(json!({})).await.is_err());
    assert!(ask(json!({"journey_id": j, "statuses": ["unknown"]})).await.is_err());
    assert_eq!(ask(json!({"journey_id": j})).await.unwrap(), 2);
    w.settle().await;
    // Asked twice, sent once.
    assert_eq!(ask(json!({"journey_id": j})).await.unwrap(), 0);
    w.settle().await;
    assert_eq!(w.sent().len(), 2);
    let none = retry_runs(&w.pool, w.tenant, &RetryRuns { journey_id: None }, "op", w.clock.now()).await;
    assert_eq!(none.unwrap(), 0);
}

#[sqlx::test]
async fn messages_wait_as_long_as_the_tenant_says(pool: PgPool) {
    use pyoutreach::quality::{save_settings, Settings};
    let w = World::new(pool);
    let long = Settings {
        message_lifetime_hours: 72,
        ..Settings::default()
    };
    save_settings(&w.pool, w.tenant, &long, "op", w.clock.now())
        .await
        .unwrap();
    w.publish(
        "j",
        on(
            "go",
            "m",
            json!([{"id": "m", "kind": "message", "channel": "email", "template": "hello", "next": "end"}, end()]),
        ),
    )
    .await;
    *w.fake.fail_with.lock().unwrap() = Some(|| SendError::NotAccepted("no connection".into()));
    w.event("ann", "go", json!({})).await;
    for _ in 0..60 {
        w.later(Duration::hours(1)).await;
    }
    *w.fake.fail_with.lock().unwrap() = None;
    w.later(Duration::hours(1)).await;
    assert_eq!(w.sent().len(), 1);
}
