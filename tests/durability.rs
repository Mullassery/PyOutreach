//! Journeys that run for months, with events that arrive late, workers that
//! die, versions that change and history that is archived along the way.

mod support;

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, Duration, TimeZone, Timelike, Utc};
use pyoutreach::archive::{self, ArchiveJourney, Policy, Running};
use pyoutreach::executions::{self, Filter};
use pyoutreach::intake::{Entry, Event};
use pyoutreach::tracking::{self, Kind};
use serde_json::{json, Value};
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

const DAY: i64 = 86_400;

fn days(n: i64) -> Duration {
    Duration::days(n)
}

/// Welcome, two months of waiting for a second order, then one of two ways.
fn long_journey(welcome: &str) -> Value {
    on(
        "order.placed",
        welcome,
        json!([
            msg(welcome, "email", "rest"),
            {"id": "rest", "kind": "delay", "amount": 45, "unit": "days", "next": "again"},
            {"id": "again", "kind": "wait_for_event", "branches": [{"event_type": "order.placed", "next": "thanks"}],
             "timeout_seconds": 60 * DAY, "on_timeout": "winback"},
            msg("thanks", "email", "end"),
            msg("winback", "email", "end"),
            end()
        ]),
    )
}

async fn sweep(w: &World) -> u64 {
    archive::sweep_all(&w.pool, w.clock.now(), 50).await.unwrap()
}

async fn set_policy(w: &World, p: Policy) {
    archive::save_policy(&w.pool, w.tenant, &p, "t", w.clock.now())
        .await
        .unwrap();
}

async fn count(w: &World, sql: &str) -> i64 {
    sqlx::query_scalar(sql).bind(w.tenant).fetch_one(&w.pool).await.unwrap()
}

fn sent_per_customer(w: &World) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::<String, Vec<String>>::new();
    for (_, customer, what) in w.fake.sent.lock().unwrap().iter() {
        out.entry(customer.clone()).or_default().push(what.clone());
    }
    out
}

/// Moves the test clock to this moment.
fn travel(w: &World, to: DateTime<Utc>) {
    w.clock.advance(to - w.clock.now());
}

#[sqlx::test]
async fn months_long_journeys_survive_crashes_new_versions_and_archiving(pool: PgPool) {
    let w = World::new(pool);
    let id = w.publish("loyalty", long_journey("welcome")).await;
    // People join over a week.
    for i in 0..40 {
        w.event(&format!("c{i}"), "order.placed", json!({"order": i})).await;
        if i % 6 == 5 {
            w.later(days(1)).await;
        }
    }
    w.settle().await;
    // A new version halfway: people already in keep the version they entered.
    let v2 = long_journey("hello");
    w.templates_for(w.tenant, &v2).await;
    w.journeys().save_draft(id, &v2, 1).await.unwrap();
    w.journeys().publish(id).await.unwrap();
    // A worker takes everything due at day 46, then dies holding the leases.
    w.clock.advance(days(46));
    let claimed = w.runner().claim(100).await.unwrap();
    assert!(!claimed.is_empty());
    drop(claimed);
    // Half of them order again; the rest go quiet. Then two more months,
    // during which history is archived as it finishes.
    for i in (0..40).step_by(2) {
        w.event(&format!("c{i}"), "order.placed", json!({"order": 100 + i}))
            .await;
    }
    set_policy(
        &w,
        Policy {
            executions_after_days: Some(30),
            ..Default::default()
        },
    )
    .await;
    for _ in 0..12 {
        w.later(days(10)).await;
        sweep(&w).await;
    }
    let sent = sent_per_customer(&w);
    for i in 0..40 {
        let c = format!("c{i}");
        let mut got = sent[&c].clone();
        got.sort();
        // Each message once, from the version they entered. Customers who
        // ordered again also entered again, with the new version, which
        // later moved them on too.
        let then = if i % 2 == 0 { "email:thanks" } else { "email:winback" };
        assert!(got.contains(&"email:welcome".to_string()), "{c}: {got:?}");
        assert!(got.contains(&then.to_string()), "{c}: {got:?}");
        assert_eq!(got.iter().filter(|g| *g == "email:welcome").count(), 1, "{c}: {got:?}");
        assert_eq!(got.iter().filter(|g| *g == then).count(), 1, "{c}: {got:?}");
    }
    // Nothing left running from the first wave, and its history is in the archive.
    let first: i64 = count(
        &w,
        "SELECT count(*) FROM archived_executions WHERE tenant_id=$1 AND version=1 AND status='completed'",
    )
    .await;
    assert_eq!(first, 40);
    assert_eq!(
        count(&w, "SELECT count(*) FROM executions WHERE tenant_id=$1 AND version=1").await,
        0
    );
}

#[sqlx::test]
async fn late_and_replayed_events_months_later_change_nothing(pool: PgPool) {
    let w = World::new(pool);
    let mut j = long_journey("welcome");
    j["reentry"] = json!({"mode": "once"});
    w.publish("once", j).await;
    let first = Uuid::new_v4();
    let run = entered(&w.event_as(first, "ann", "order.placed", json!({})).await);
    w.settle().await;
    // Waiting for a second order until day 106. One placed on day 104 is only
    // reported on day 107: arrival decides, so it is too late.
    w.later(days(46)).await; // the wait for a second order starts
    w.later(days(58)).await;
    let placed = w.clock.now();
    w.later(days(3)).await;
    w.event_at("ann", "order.placed", json!({"late": true}), placed).await;
    w.settle().await;
    assert_eq!(path(&w.look(run).await), ["welcome", "rest", "again", "winback", "end"]);
    // Archived a month later.
    set_policy(
        &w,
        Policy {
            executions_after_days: Some(30),
            ..Default::default()
        },
    )
    .await;
    w.later(days(31)).await;
    sweep(&w).await;
    assert!(w.look(run).await.archived_at.is_some());
    // The first event delivered again, months on: still the same entry.
    match &w.event_as(first, "ann", "order.placed", json!({})).await.entries[..] {
        [] => {} // the inbox already knew the event id
        [Entry::Duplicate { execution_id, .. }] => assert_eq!(*execution_id, run),
        other => panic!("{other:?}"),
    }
    // A new order: this journey takes each customer once, archived or not.
    match &w.event("ann", "order.placed", json!({})).await.entries[..] {
        [Entry::NotEligible { reason, .. }] => assert!(reason.contains("one entry"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(w.sent().len(), 2);
}

#[sqlx::test]
async fn a_cooldown_spanning_archiving_still_holds(pool: PgPool) {
    let w = World::new(pool);
    let mut j = on("go", "m", json!([msg("m", "email", "end"), end()]));
    j["reentry"] = json!({"mode": "after_exit", "cooldown_seconds": 90 * DAY});
    w.publish("cool", j).await;
    entered(&w.event("bo", "go", json!({})).await);
    w.settle().await;
    set_policy(
        &w,
        Policy {
            executions_after_days: Some(30),
            ..Default::default()
        },
    )
    .await;
    w.later(days(40)).await;
    sweep(&w).await;
    assert_eq!(count(&w, "SELECT count(*) FROM executions WHERE tenant_id=$1").await, 0);
    match &w.event("bo", "go", json!({})).await.entries[..] {
        [Entry::NotEligible { reason, .. }] => assert!(reason.contains("too recently")),
        other => panic!("{other:?}"),
    }
    w.later(days(51)).await;
    entered(&w.event("bo", "go", json!({})).await);
}

#[sqlx::test]
async fn hundreds_waking_at_once_after_three_months_are_each_sent_once(pool: PgPool) {
    let w = World::new(pool);
    w.publish(
        "quarter",
        on(
            "go",
            "wait",
            json!([{"id": "wait", "kind": "delay", "amount": 90, "unit": "days", "next": "m"}, msg("m", "email", "end"), end()]),
        ),
    )
    .await;
    for i in 0..300 {
        w.event(&format!("p{i}"), "go", json!({})).await;
    }
    w.settle().await;
    w.clock.advance(days(91));
    // Four workers at once, as several servers would.
    let work = |w: World| async move {
        loop {
            let n = w.runner().run_due(25).await.unwrap() + w.outbox().deliver_due(25).await.unwrap();
            if n == 0 {
                break;
            }
        }
    };
    tokio::join!(work(w.clone()), work(w.clone()), work(w.clone()), work(w.clone()));
    w.settle().await;
    let sent = sent_per_customer(&w);
    assert_eq!(sent.len(), 300);
    assert!(sent.values().all(|v| v == &["email:m"]), "a message went twice");
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM executions WHERE tenant_id=$1 AND status='completed'"
        )
        .await,
        300
    );
}

#[sqlx::test]
async fn calendar_months_and_clock_changes_over_a_year(pool: PgPool) {
    let w = World::new(pool);
    // From 31 January, a month later is the end of February.
    travel(&w, Utc.with_ymd_and_hms(2027, 1, 31, 10, 0, 0).unwrap());
    let monthly = on(
        "go1",
        "wait",
        json!([{"id": "wait", "kind": "delay", "amount": 1, "unit": "months", "next": "m"}, msg("m", "email", "end"), end()]),
    );
    w.publish("monthly", monthly).await;
    let run = entered(&w.event("cy", "go1", json!({})).await);
    w.settle().await;
    let until = w.look(run).await.execution.deadline.unwrap();
    assert_eq!((until.month(), until.day()), (2, 28), "{until}");
    // 09:00 in Berlin stays 09:00 across the change to summer time.
    travel(&w, Utc.with_ymd_and_hms(2027, 3, 26, 12, 0, 0).unwrap());
    let morning = on(
        "go2",
        "wait",
        json!([{"id": "wait", "kind": "delay", "amount": 3, "unit": "days", "at": "09:00", "timezone": "Europe/Berlin", "next": "m"},
               msg("m", "email", "end"), end()]),
    );
    w.publish("morning", morning).await;
    let run = entered(&w.event("dee", "go2", json!({})).await);
    w.settle().await;
    let until = w.look(run).await.execution.deadline.unwrap();
    // Three days on is 29 March at 14:00 there, so the next 09:00 is on
    // 30 March, after the change: 09:00 CEST is 07:00 UTC, not 08:00.
    assert_eq!((until.day(), until.hour()), (30, 7), "{until}");
    // Nearly a year's wait is kept to the minute.
    let yearly = on(
        "go3",
        "wait",
        json!([{"id": "wait", "kind": "delay", "amount": 360, "unit": "days", "next": "m"}, msg("m", "email", "end"), end()]),
    );
    w.publish("yearly", yearly).await;
    let run = entered(&w.event("eve", "go3", json!({})).await);
    w.settle().await;
    w.later(days(359)).await;
    assert!(path(&w.look(run).await).is_empty(), "not yet");
    w.later(days(2)).await;
    assert_eq!(path(&w.look(run).await), ["wait", "m", "end"]);
}

#[sqlx::test]
async fn paused_for_weeks_then_resumed_takes_the_timeout_once(pool: PgPool) {
    let w = World::new(pool);
    w.publish("j", long_journey("welcome")).await;
    let run = entered(&w.event("fay", "order.placed", json!({})).await);
    w.settle().await;
    w.later(days(50)).await; // in the event wait
    executions::control(&w.pool, w.tenant, run, executions::Control::Pause, "t", w.clock.now())
        .await
        .unwrap();
    // The wait would have ended at day 105; an order comes in while paused,
    // after that deadline.
    w.later(days(70)).await;
    w.event("fay", "order.placed", json!({})).await;
    w.later(days(1)).await;
    executions::control(&w.pool, w.tenant, run, executions::Control::Resume, "t", w.clock.now())
        .await
        .unwrap();
    w.settle().await;
    let p = path(&w.look(run).await);
    assert_eq!(
        p.iter().filter(|s| *s == "winback" || *s == "thanks").count(),
        1,
        "{p:?}"
    );
}

// ---- Archiving ----

#[sqlx::test]
async fn finished_history_moves_out_and_stays_readable(pool: PgPool) {
    let w = World::new(pool);
    let journey = w
        .publish(
            "j",
            on(
                "go",
                "a",
                json!([msg("a", "email", "b"), msg("b", "email", "end"), end()]),
            ),
        )
        .await;
    let mut runs = vec![];
    for i in 0..12 {
        runs.push(entered(&w.event(&format!("r{i}"), "go", json!({"n": i})).await));
    }
    w.settle().await;
    let before = w.look(runs[3]).await;
    let report = |w: World| async move {
        let p = serde_json::from_value(json!({"journey_id": journey})).unwrap();
        pyoutreach::analytics::run(&w.pool, w.tenant, w.clock.now(), "journeys", &p)
            .await
            .unwrap()
    };
    let numbers = report(w.clone()).await["journeys"].clone();
    // Nothing is archived before the policy says so.
    set_policy(
        &w,
        Policy {
            executions_after_days: Some(30),
            ..Default::default()
        },
    )
    .await;
    w.later(days(29)).await;
    assert_eq!(sweep(&w).await, 0);
    w.later(days(2)).await;
    assert!(sweep(&w).await >= 12);
    assert_eq!(count(&w, "SELECT count(*) FROM executions WHERE tenant_id=$1").await, 0);
    assert_eq!(
        count(&w, "SELECT count(*) FROM outbox_messages WHERE tenant_id=$1").await,
        0
    );
    assert_eq!(count(&w, "SELECT count(*) FROM execution_steps").await, 0);
    let after = w.look(runs[3]).await;
    assert!(after.archived_at.is_some());
    assert_eq!(path(&after), path(&before));
    assert_eq!(after.execution.vars, before.execution.vars);
    assert_eq!(after.messages.len(), 2);
    assert!(after
        .messages
        .iter()
        .all(|m| m.rendered.is_none() && m.status == "sent"));
    // The same numbers in reports.
    assert_eq!(report(w.clone()).await["journeys"], numbers);
    let listed = executions::list(
        &w.pool,
        w.tenant,
        &Filter {
            archived: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(listed.len(), 12);
    // Archived runs cannot be retried or paused.
    assert!(executions::control(
        &w.pool,
        w.tenant,
        runs[0],
        executions::Control::Retry,
        "t",
        w.clock.now()
    )
    .await
    .is_err());
}

#[sqlx::test]
async fn late_engagement_and_unsubscribes_reach_archived_messages(pool: PgPool) {
    let w = World::new(pool);
    w.publish("j", on("go", "m", json!([msg("m", "email", "end"), end()])))
        .await;
    let run = entered(&w.event("gil", "go", json!({})).await);
    w.settle().await;
    let message = w.look(run).await.messages[0].id;
    set_policy(
        &w,
        Policy {
            executions_after_days: Some(30),
            ..Default::default()
        },
    )
    .await;
    w.later(days(45)).await;
    sweep(&w).await;
    assert!(w.look(run).await.archived_at.is_some());
    // The provider reports an open from weeks ago only now.
    let opened = w.clock.now() - days(40);
    w.event_at("gil", "email.opened", json!({"message_id": message}), opened)
        .await;
    let (name, journey): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT event_name, journey_id FROM analytics_events WHERE tenant_id=$1 AND message_id=$2 AND event_name LIKE '%opened'",
    )
    .bind(w.tenant)
    .bind(message)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(name, "message.opened");
    assert!(journey.is_some());
    // The unsubscribe link in that old email still works.
    assert!(tracking::record(&w.intake(), Kind::Unsubscribed, message, "")
        .await
        .unwrap());
    let allowed: bool = sqlx::query_scalar(
        "SELECT allowed FROM channel_permissions WHERE tenant_id=$1 AND customer_id='gil' AND channel='email'",
    )
    .bind(w.tenant)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(!allowed);
}

fn audience_journey() -> Value {
    json!({"trigger": {"kind": "audience_entered", "audience_id": "aud"}, "entry": "wait", "nodes": [
        {"id": "wait", "kind": "delay", "amount": 20, "unit": "days", "next": "m"}, msg("m", "email", "end"), end()]})
}

#[sqlx::test]
async fn archiving_a_journey_lets_people_finish_then_takes_its_audience(pool: PgPool) {
    let w = World::new(pool);
    let id = w.publish("vip", audience_journey()).await;
    for (i, c) in ["a1", "a2", "a3"].iter().enumerate() {
        w.audience(c, true, i as i64).await;
    }
    w.settle().await;
    let r = archive::archive_journey(
        &w.pool,
        w.tenant,
        id,
        &ArchiveJourney {
            running: Running::Finish,
            audiences: true,
        },
        "t",
        w.clock.now(),
    )
    .await
    .unwrap();
    assert_eq!((r.state, r.still_in_it), ("archiving", 3));
    // Nobody new, no editing, not in the list.
    assert!(matches!(&w.audience("a4", true, 10).await, o if format!("{o:?}").contains("entries: []")));
    assert!(w.journeys().publish(id).await.is_err());
    assert!(w.journeys().save_draft(id, &audience_journey(), 1).await.is_err());
    assert!(w.journeys().list().await.unwrap().iter().all(|j| j.id != id));
    assert_eq!(w.journeys().list_some(true).await.unwrap()[0].id, id);
    // The three finish; then the journey, its history and its audience are archived.
    w.later(days(21)).await;
    assert_eq!(w.sent().len(), 3);
    sweep(&w).await;
    let j = w.journeys().get(id).await.unwrap();
    assert!(j.archived_at.is_some());
    assert_eq!(count(&w, "SELECT count(*) FROM executions WHERE tenant_id=$1").await, 0);
    assert_eq!(
        count(&w, "SELECT count(*) FROM archived_executions WHERE tenant_id=$1").await,
        3
    );
    let a = pyoutreach::audiences::get(&w.pool, w.tenant, "aud").await.unwrap();
    assert!(a.archived_at.is_some() && a.retired_at.is_some());
    assert_eq!(a.members, 4, "members are set aside, not lost");
    assert_eq!(
        count(&w, "SELECT count(*) FROM audience_members WHERE tenant_id=$1").await,
        0
    );
    // Restored: listed and editable again, still stopped.
    archive::restore_journey(&w.pool, w.tenant, id, "t", w.clock.now())
        .await
        .unwrap();
    let j = w.journeys().get(id).await.unwrap();
    assert!(j.archived_at.is_none() && j.published_version.is_none());
    assert!(w.journeys().list().await.unwrap().iter().any(|j| j.id == id));
}

#[sqlx::test]
async fn archiving_with_cancel_stops_everyone_now(pool: PgPool) {
    let w = World::new(pool);
    let id = w.publish("j", long_journey("welcome")).await;
    for c in ["x", "y"] {
        w.event(c, "order.placed", json!({})).await;
    }
    w.settle().await;
    let r = archive::archive_journey(
        &w.pool,
        w.tenant,
        id,
        &ArchiveJourney {
            running: Running::Cancel,
            audiences: false,
        },
        "t",
        w.clock.now(),
    )
    .await
    .unwrap();
    assert_eq!((r.state, r.cancelled, r.still_in_it), ("archived", 2, 0));
    w.later(days(200)).await;
    assert_eq!(w.sent().len(), 2, "only the welcomes");
    sweep(&w).await;
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM archived_executions WHERE tenant_id=$1 AND exit_reason='journey_archived'"
        )
        .await,
        2
    );
}

#[sqlx::test]
async fn audiences_are_archived_and_restored_without_a_rush_of_entries(pool: PgPool) {
    let w = World::new(pool);
    let id = w.publish("vip", audience_journey()).await;
    for i in 0..5 {
        w.audience(&format!("m{i}"), true, i).await;
    }
    w.settle().await;
    // In use by a published journey: refused.
    assert!(archive::archive_audience(&w.pool, w.tenant, "aud", "t", w.clock.now())
        .await
        .is_err());
    w.journeys().unpublish(id).await.unwrap();
    let r = archive::archive_audience(&w.pool, w.tenant, "aud", "t", w.clock.now())
        .await
        .unwrap();
    assert_eq!(r["members_moved"], 5);
    // Changes while archived are ignored.
    w.audience("m9", true, 50).await;
    // Restored and reactivated: members are back, and only real changes
    // start the journey again.
    pyoutreach::audiences::reactivate(&w.pool, w.tenant, "aud", "t", w.clock.now())
        .await
        .unwrap();
    let a = pyoutreach::audiences::get(&w.pool, w.tenant, "aud").await.unwrap();
    assert!(a.archived_at.is_none() && a.retired_at.is_none());
    assert_eq!(a.members, 5);
    w.journeys().publish(id).await.unwrap();
    let again = w.audience("m0", true, 60).await;
    assert!(
        matches!(again, pyoutreach::intake::AudienceOutcome::Unchanged),
        "{again:?}"
    );
    let new = w.audience("m7", true, 61).await;
    assert!(format!("{new:?}").contains("Entered"), "{new:?}");
}

#[sqlx::test]
async fn events_lose_their_data_only_when_no_journey_can_need_it(pool: PgPool) {
    let w = World::new(pool);
    w.publish("j", long_journey("welcome")).await;
    // Hal is in a long wait; Ida never entered anything.
    w.event("hal", "order.placed", json!({"order": 1})).await;
    w.settle().await;
    let old = Uuid::new_v4();
    w.event_as(old, "ida", "page.viewed", json!({"page": "/"})).await;
    w.later(days(3)).await;
    w.event("hal", "page.viewed", json!({"page": "/shop"})).await;
    set_policy(
        &w,
        Policy {
            events_after_days: Some(7),
            ..Default::default()
        },
    )
    .await;
    w.later(days(10)).await;
    sweep(&w).await;
    let data = |who: &'static str| {
        let w = w.clone();
        async move {
            sqlx::query_scalar::<_, Value>(
                "SELECT data FROM event_inbox WHERE tenant_id=$1 AND customer_id=$2 ORDER BY seq",
            )
            .bind(w.tenant)
            .bind(who)
            .fetch_all(&w.pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(data("ida").await, vec![json!({})]);
    assert!(
        data("hal").await.iter().all(|d| d != &json!({})),
        "hal's run may still look back"
    );
    // A repeat of a compacted event is still a repeat.
    let again = w.event_as(old, "ida", "page.viewed", json!({"page": "/"})).await;
    assert!(again.duplicate);
    // Analytics kept its own copy.
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM analytics_events WHERE tenant_id=$1 AND event_name='page.viewed'"
        )
        .await,
        2
    );
}

#[sqlx::test]
async fn privacy_requests_and_load_undo_reach_the_archive(pool: PgPool) {
    let w = World::new(pool);
    w.publish("j", on("go", "m", json!([msg("m", "email", "end"), end()])))
        .await;
    let e = Event {
        event_id: Uuid::new_v4(),
        event_type: "go".into(),
        customer_id: "jo".into(),
        occurred_at: w.clock.now(),
        data: json!({}),
        batch_id: Some("load-1".into()),
    };
    w.intake().event(w.tenant, e).await.unwrap();
    w.settle().await;
    set_policy(
        &w,
        Policy {
            executions_after_days: Some(30),
            ..Default::default()
        },
    )
    .await;
    w.later(days(31)).await;
    sweep(&w).await;
    let task = |kind: &str| -> pyoutreach::privacy::Task {
        serde_json::from_value(
            json!({"schema": "dsr-task.v1", "task_id": kind, "request_id": "r", "request_type": kind,
            "subject_id": "jo", "identifiers": {"profile_id": "jo"}}),
        )
        .unwrap()
    };
    let access = pyoutreach::privacy::handle(&w.intake(), w.tenant, &task("access"))
        .await
        .unwrap();
    let data = access.data.unwrap();
    assert_eq!(data["archived_journeys"].as_array().unwrap().len(), 1, "{data}");
    assert_eq!(data["archived_messages"].as_array().unwrap().len(), 1);
    // Undoing the load months later still takes its entries out of reports.
    let undone = w.intake().cancel_batch(w.tenant, "load-1", "t").await.unwrap();
    assert_eq!(undone["executions_cancelled"], 0);
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM analytics_events WHERE tenant_id=$1 AND event_name LIKE 'journey.%'"
        )
        .await,
        0
    );
    pyoutreach::privacy::handle(&w.intake(), w.tenant, &task("erasure"))
        .await
        .unwrap();
    assert_eq!(
        count(&w, "SELECT count(*) FROM archived_executions WHERE tenant_id=$1").await,
        0
    );
    assert_eq!(
        count(&w, "SELECT count(*) FROM archived_messages WHERE tenant_id=$1").await,
        0
    );
}

#[sqlx::test]
async fn policies_that_would_lose_needed_history_are_refused(pool: PgPool) {
    let w = World::new(pool);
    let save = |p: Policy| {
        let w = w.clone();
        async move { archive::save_policy(&w.pool, w.tenant, &p, "t", w.clock.now()).await }
    };
    assert!(save(Policy {
        executions_after_days: Some(10),
        ..Default::default()
    })
    .await
    .is_err());
    assert!(save(Policy {
        events_after_days: Some(2),
        ..Default::default()
    })
    .await
    .is_err());
    sqlx::query("INSERT INTO contact_limits (id, tenant_id, channel, max_messages, window_seconds, created_at) VALUES ($1,$2,NULL,3,$3,now())")
        .bind(Uuid::new_v4())
        .bind(w.tenant)
        .bind(45 * DAY)
        .execute(&w.pool)
        .await
        .unwrap();
    let e = save(Policy {
        executions_after_days: Some(30),
        ..Default::default()
    })
    .await
    .unwrap_err();
    assert!(e.to_string().contains("contact limit"), "{e}");
    save(Policy {
        executions_after_days: Some(60),
        journeys_after_days: Some(90),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(
        archive::policy(&w.pool, w.tenant).await.unwrap().journeys_after_days,
        Some(90)
    );
}

#[sqlx::test]
async fn the_sweep_runs_safely_beside_busy_workers(pool: PgPool) {
    let w = World::new(pool);
    w.publish(
        "busy",
        on(
            "go",
            "a",
            json!([msg("a", "email", "w"), {"id": "w", "kind": "delay", "amount": 1, "unit": "days", "next": "b"},
            msg("b", "email", "end"), end()]),
        ),
    )
    .await;
    set_policy(
        &w,
        Policy {
            executions_after_days: Some(30),
            ..Default::default()
        },
    )
    .await;
    // Waves of customers, a month apart, while the sweep keeps running.
    for wave in 0..4 {
        for i in 0..40 {
            w.event(&format!("w{wave}-{i}"), "go", json!({})).await;
        }
        let (a, b) = tokio::join!(
            async {
                for _ in 0..5 {
                    w.later(days(2)).await;
                }
            },
            async {
                for _ in 0..5 {
                    archive::sweep_all(&w.pool, w.clock.now(), 5).await.unwrap();
                    tokio::task::yield_now().await;
                }
            }
        );
        let _ = (a, b);
        w.later(days(25)).await;
        sweep(&w).await;
    }
    w.later(days(40)).await;
    sweep(&w).await;
    let sent = sent_per_customer(&w);
    assert_eq!(sent.len(), 160);
    assert!(sent.values().all(|v| v == &["email:a", "email:b"]), "lost or doubled");
    assert_eq!(count(&w, "SELECT count(*) FROM executions WHERE tenant_id=$1").await, 0);
    assert_eq!(
        count(&w, "SELECT count(*) FROM archived_executions WHERE tenant_id=$1").await,
        160
    );
    let preview = archive::preview(&w.pool, w.tenant, w.clock.now()).await.unwrap();
    assert_eq!(preview["executions"], 0);
}

#[sqlx::test]
async fn the_policy_archives_stopped_journeys_and_retired_audiences_by_itself(pool: PgPool) {
    let w = World::new(pool);
    let stopped = w.publish("old campaign", audience_journey()).await;
    let live = w
        .publish("evergreen", on("go", "m", json!([msg("m", "email", "end"), end()])))
        .await;
    w.audience("z1", true, 0).await;
    w.event("z2", "go", json!({})).await;
    w.settle().await;
    w.later(days(21)).await;
    w.journeys().unpublish(stopped).await.unwrap();
    pyoutreach::audiences::retire(&w.pool, w.tenant, "aud", &Default::default(), "t", w.clock.now())
        .await
        .unwrap();
    set_policy(
        &w,
        Policy {
            journeys_after_days: Some(60),
            audiences_after_days: Some(60),
            ..Default::default()
        },
    )
    .await;
    w.later(days(30)).await;
    assert_eq!(sweep(&w).await, 0, "too recent");
    w.later(days(31)).await;
    let preview = archive::preview(&w.pool, w.tenant, w.clock.now()).await.unwrap();
    assert_eq!(preview["journeys"], json!(["old campaign"]));
    assert_eq!(preview["audiences"], json!(["aud"]));
    sweep(&w).await;
    assert!(w.journeys().get(stopped).await.unwrap().archived_at.is_some());
    assert!(
        w.journeys().get(live).await.unwrap().archived_at.is_none(),
        "a live journey stays"
    );
    let a = pyoutreach::audiences::get(&w.pool, w.tenant, "aud").await.unwrap();
    assert!(a.archived_at.is_some());
    assert_eq!(a.members, 1);
}
