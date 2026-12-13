//! Analytics against a real Postgres: numbers worked out by hand, and a
//! comparison with a slow, obvious recalculation over random histories.

mod support;

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use pyoutreach::analytics::{self, events, Goal};
use pyoutreach::graph::held_out;
use pyoutreach::intake::Entry;
use pyoutreach::{privacy, Error};
use serde_json::{json, Value};
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

const DAY: i64 = 86_400;

fn t0() -> DateTime<Utc> {
    "2026-03-02T00:00:00Z".parse().unwrap()
}
fn at(seconds: i64) -> DateTime<Utc> {
    t0() + Duration::seconds(seconds)
}
fn close(a: &Value, b: f64) {
    assert!((a.as_f64().unwrap() - b).abs() < 1e-6, "{a} is not {b}");
}

async fn goal(w: &World, key: &str, config: Value) {
    let g: Goal = serde_json::from_value(config).unwrap();
    analytics::save_goal(&w.pool, w.tenant, key, &g, "test", Utc::now())
        .await
        .unwrap();
}
async fn purchase_goal(w: &World) {
    goal(w, "buy", json!({"name": "Purchase", "event": "order.paid"})).await;
}
async fn take(w: &World, events: Vec<Value>) -> events::Taken {
    events::take(&w.pool, w.tenant, "api:test", None, events, Utc::now())
        .await
        .unwrap()
}
async fn try_report(w: &World, now: DateTime<Utc>, name: &str, p: Value) -> Result<Value, Error> {
    analytics::run(&w.pool, w.tenant, now, name, &serde_json::from_value(p).unwrap()).await
}
async fn report(w: &World, now: DateTime<Utc>, name: &str, p: Value) -> Value {
    try_report(w, now, name, p).await.unwrap()
}
/// `who` starting with `~` is a visitor.
fn ev(name: &str, who: &str, seconds: i64, more: Value) -> Value {
    let mut e = json!({"event_id": Uuid::new_v4(), "event_name": name, "event_timestamp": at(seconds)});
    e[if who.starts_with('~') {
        "anonymous_id"
    } else {
        "customer_id"
    }] = json!(who);
    e.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    e
}
fn group(r: &Value, want: Value) -> &Value {
    let found = r["groups"].as_array().unwrap().iter().find(|g| g["group"] == want);
    found.unwrap_or_else(|| panic!("no {want} in {r}"))
}
fn paid(amount: f64) -> Value {
    json!({"revenue": amount, "currency": "eur"})
}

#[sqlx::test]
async fn cohorts_conversion_and_speed(pool: PgPool) {
    let w = World::new(pool);
    purchase_goal(&w).await;
    let google = json!({"source": "google", "campaign_id": "spring"});
    let mail = json!({"source": "newsletter"});
    let order = json!({"conversion_id": "order-1", "revenue": 10, "currency": "EUR"});
    let taken = take(
        &w,
        vec![
            ev("page", "a", 0, google.clone()),
            ev("page", "b", 0, google.clone()),
            ev("page", "c", 0, google.clone()),
            ev("page", "d", 0, google.clone()),
            ev("page", "e", 0, mail.clone()),
            // First touch decides, not a later one.
            ev("page", "a", 60, mail),
            ev("order.paid", "a", 3600, order.clone()),
            // The same order reported twice, by the shop and by the browser.
            ev("order.paid", "~browser", 3605, order),
            ev("order.paid", "a", 2 * DAY, paid(5.5)),
            ev("order.paid", "b", 10 * DAY, json!({"revenue": 7, "currency": "USD"})),
            // Too late for a 30 day window, and before the start.
            ev("order.paid", "c", 31 * DAY, paid(100.0)),
            ev("order.paid", "d", -60, paid(100.0)),
            // Someone who never had a first touch is not in this cohort.
            ev("order.paid", "stranger", 60, paid(1.0)),
        ],
    )
    .await;
    assert_eq!((taken.accepted, taken.rejected.len()), (13, 0));

    let p = json!({"goal": "buy", "from": t0(), "to": at(DAY), "by": "source"});
    let r = report(&w, at(60 * DAY), "cohorts", p.clone()).await;
    let g = group(&r, json!({"source": "google"}));
    assert_eq!(
        (&g["members"], &g["converted"], &g["conversions"]),
        (&json!(4), &json!(2), &json!(3))
    );
    close(&g["conversion_rate"], 0.5);
    assert_eq!(
        g["revenue"],
        json!({"EUR": 15.5, "USD": 7.0}),
        "currencies are never added up"
    );
    let speed = &g["time_to_convert"];
    close(&speed["average_seconds"], (3600.0 + 10.0 * DAY as f64) / 2.0);
    close(&speed["p75_seconds"], 3600.0 + 0.75 * (10.0 * DAY as f64 - 3600.0));
    close(&g["converted_within"]["24h"], 0.25);
    close(&g["converted_within"]["7d"], 0.25);
    close(&g["converted_within"]["30d"], 0.5);
    assert_eq!(r["overall"]["members"], 5);
    assert_eq!(group(&r, json!({"source": "newsletter"}))["converted"], 0);

    // The same, after five days: nobody's 30 days are over.
    let r = report(&w, at(5 * DAY), "cohorts", p.clone()).await;
    assert_eq!(group(&r, json!({"source": "google"}))["still_open"], 2);

    // Filtered, and cut by two dimensions.
    let mut q = p.clone();
    q["by"] = json!("campaign,week");
    q["where"] = json!("{\"source\": \"google\"}");
    let r = report(&w, at(60 * DAY), "cohorts", q).await;
    assert_eq!(
        r["groups"],
        json!([group(&r, json!({"campaign": "spring", "week": "2026-W10"}))])
    );
    assert_eq!(r["overall"]["members"], 4);

    let mut q = p.clone();
    q["window_days"] = json!(10);
    q["by"] = json!("");
    let v = report(&w, at(60 * DAY), "velocity", q).await;
    let curve = v["overall"]["curve"].as_array().unwrap();
    assert_eq!(curve.len(), 10);
    close(&curve[0]["share"], 0.2);
    // The tenth day ends just before b's order at exactly day 10.
    close(&curve[9]["share"], 0.2);

    for (bad, why) in [
        (json!({"by": "source"}), "name a 'goal'"),
        (json!({"goal": "buy", "by": "colour"}), "unknown dimension"),
        (json!({"goal": "buy", "start": "birth"}), "unknown start"),
        (json!({"goal": "buy", "where": "source=google"}), "JSON object"),
        (json!({"goal": "buy", "from": at(DAY), "to": t0()}), "before 'to'"),
        (json!({"goal": "buy", "window_days": 0}), "1 to 366"),
        (json!({"goal": "nope"}), "goal not found"),
    ] {
        let e = try_report(&w, Utc::now(), "cohorts", bad)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains(why), "{e}");
    }
}

#[sqlx::test]
async fn every_start_for_time_to_conversion(pool: PgPool) {
    let w = World::new(pool);
    purchase_goal(&w).await;
    let id = w
        .publish(
            "welcome",
            on(
                "signup",
                "hi",
                json!([msg("hi", "sms", "wait"), {"id": "wait", "kind": "delay", "seconds": 600, "next": "more"},
                msg("more", "sms", "end"), end()]),
            ),
        )
        .await;
    let before = w.clock.now() - Duration::days(1);
    let visit = |name: &str, when: DateTime<Utc>| json!({"event_id": Uuid::new_v4(), "event_name": name, "event_timestamp": when, "customer_id": "ann", "source": "ads"});
    take(&w, vec![visit("page", before)]).await;
    let run = entered(&w.event("ann", "signup", json!({})).await);
    w.settle().await;
    w.later(Duration::seconds(600)).await;
    let messages = w.look(run).await.messages;
    let reply = |m: usize| json!({"message_id": messages[m].id});
    w.clock.advance(Duration::seconds(100));
    w.event("ann", "sms.replied", reply(0)).await;
    w.clock.advance(Duration::seconds(100));
    w.event("ann", "sms.clicked", reply(1)).await;
    w.clock.advance(Duration::seconds(100));
    w.event("ann", "order.paid", json!({"revenue": 20, "currency": "EUR"}))
        .await;
    // After converting: not the interaction that led to it.
    w.clock.advance(Duration::seconds(100));
    w.event("ann", "sms.opened", reply(1)).await;

    for (start, seconds) in [
        ("first_touch", 86_400.0 + 900.0),
        ("event:signup", 900.0),
        ("journey_entry", 900.0),
        ("first_interaction", 200.0),
        ("last_interaction", 100.0),
    ] {
        let p = json!({"goal": "buy", "start": start, "journey_id": if start == "event:signup" || start == "first_touch" { Value::Null } else { json!(id) }});
        let r = report(&w, w.clock.now(), "cohorts", p).await;
        assert_eq!(
            (&r["overall"]["members"], &r["overall"]["converted"]),
            (&json!(1), &json!(1)),
            "{start}"
        );
        let took = r["overall"]["time_to_convert"]["median_seconds"].as_f64().unwrap();
        assert!((took - seconds).abs() < 5.0, "{start}: {took}");
    }

    // Cut by journey from a start outside any journey.
    take(
        &w,
        vec![visit("page", before)]
            .into_iter()
            .map(|mut e| {
                e["customer_id"] = json!("bob");
                e
            })
            .collect(),
    )
    .await;
    let r = report(
        &w,
        w.clock.now(),
        "cohorts",
        json!({"goal": "buy", "by": "journey,source"}),
    )
    .await;
    assert_eq!(
        group(&r, json!({"journey": "welcome", "source": "ads"}))["converted"],
        1
    );
    assert_eq!(group(&r, json!({"journey": "none", "source": "ads"}))["converted"], 0);
    assert_eq!(r["overall"]["members"], 2);

    // Messages count once each, however often they were opened.
    let r = report(&w, w.clock.now(), "journeys", json!({"goal": "buy", "by": "version"})).await;
    let j = &r["journeys"][0];
    assert_eq!(
        (&j["version"], &j["entries"], &j["completed"], &j["active"]),
        (&json!(1), &json!(1), &json!(1), &json!(0))
    );
    let sms = &j["messages"]["sms"];
    assert_eq!(
        (&sms["sent"], &sms["replied"], &sms["clicked"], &sms["opened"]),
        (&json!(2), &json!(1), &json!(1), &json!(1))
    );
    close(&sms["click_rate"], 0.5);
    assert_eq!(j["conversion"]["revenue"], json!({"EUR": 20.0}));
    close(&j["completion_rate"], 1.0);
}

#[sqlx::test]
async fn credit_is_shared_between_touches(pool: PgPool) {
    let w = World::new(pool);
    purchase_goal(&w).await;
    let from = |s: &str| json!({"source": s});
    take(
        &w,
        vec![
            ev("page", "a", 0, from("google")),
            // Page views of one visit are one touch.
            ev("page", "a", 600, from("google")),
            ev("page", "a", 1200, from("google")),
            ev("page", "a", 5 * DAY, from("ads")),
            ev("page", "a", 9 * DAY, from("partner")),
            ev("order.paid", "a", 10 * DAY, paid(100.0)),
            ev("page", "a", 11 * DAY, from("later")),
            ev("order.paid", "b", 10 * DAY, paid(50.0)),
            // Older than the look-back.
            ev("page", "b", -25 * DAY, from("google")),
        ],
    )
    .await;
    let p = json!({"goal": "buy", "from": t0(), "to": at(20 * DAY), "half_life_days": 5, "weights": "1,2,1"});
    let r = report(&w, at(20 * DAY), "attribution", p.clone()).await;
    assert_eq!(
        (&r["total"]["conversions"], &r["attributed"]["conversions"]),
        (&json!(2.0), &json!(1.0))
    );
    assert_eq!(r["total"]["revenue"], json!({"EUR": 150.0}));
    assert_eq!(r["groups"].as_array().unwrap().len(), 3);
    let credit = |source: &str, model: &str| {
        group(&r, json!({"source": source}))["models"][model]["revenue"]["EUR"]
            .as_f64()
            .unwrap()
    };
    assert_eq!(credit("google", "first_touch"), 100.0);
    assert_eq!(credit("partner", "last_touch"), 100.0);
    assert!((credit("ads", "linear") - 100.0 / 3.0).abs() < 1e-6);
    assert!((credit("ads", "position_based") - 20.0).abs() < 1e-6);
    assert!((credit("ads", "custom") - 50.0).abs() < 1e-6);
    // Ages 10 (less 20 minutes), 5 and 1 days with a half-life of 5.
    let w3 = [-(10.0 - 1200.0 / DAY as f64) / 5.0, -1.0, -0.2].map(f64::exp2);
    assert!((credit("google", "time_decay") - 100.0 * w3[0] / w3.iter().sum::<f64>()).abs() < 1e-6);

    let r = report(
        &w,
        at(20 * DAY),
        "paths",
        json!({"goal": "buy", "from": t0(), "to": at(20 * DAY)}),
    )
    .await;
    assert_eq!(r["paths"][0]["path"], json!(["google", "ads", "partner"]));
    assert_eq!((&r["conversions"], &r["without_touches"]), (&json!(2), &json!(1)));
}

#[sqlx::test]
async fn visitors_become_customers_and_late_events_count(pool: PgPool) {
    let w = World::new(pool);
    purchase_goal(&w).await;
    take(
        &w,
        vec![ev(
            "page",
            "~v1",
            0,
            json!({"properties": {"utm_source": "google", "utm_campaign": "spring"}}),
        )],
    )
    .await;
    take(&w, vec![ev("order.paid", "ann", 100, paid(9.0))]).await;
    let p = json!({"goal": "buy", "from": t0(), "to": at(DAY)});
    let r = report(&w, at(DAY), "attribution", p.clone()).await;
    assert_eq!(
        r["attributed"]["conversions"], 0.0,
        "not yet known to be the same person"
    );

    // A live event names both, and the past follows.
    w.event("ann", "login", json!({"anonymous_id": "~v1"})).await;
    let r = report(&w, at(DAY), "attribution", p.clone()).await;
    assert_eq!(group(&r, json!({"source": "google"}))["conversions_involved"], 1);
    // What arrives later about the visitor too, months late and out of order.
    take(&w, vec![ev("page", "~v1", 50, json!({"source": "ads"}))]).await;
    let r = report(&w, at(DAY), "attribution", p.clone()).await;
    assert_eq!(
        group(&r, json!({"source": "ads"}))["models"]["last_touch"]["conversions"],
        1.0
    );

    // Two profiles turn out to be one person.
    take(&w, vec![ev("page", "ann-2", 80, json!({"source": "partner"}))]).await;
    w.intake().merge_customers(w.tenant, "ann-2", "ann").await.unwrap();
    take(&w, vec![ev("page", "ann-2", 85, json!({"source": "tv"}))]).await;
    let r = report(&w, at(DAY), "attribution", p.clone()).await;
    assert_eq!(
        group(&r, json!({"source": "tv"}))["models"]["last_touch"]["conversions"],
        1.0
    );

    // Sent twice, counted once; unusable ones are refused one by one.
    let twice = ev("page", "bob", 0, json!({}));
    let nobody = json!({"event_id": "x", "event_name": "page", "event_timestamp": at(0)});
    let future = json!({"event_id": "y", "event_name": "page", "event_timestamp": Utc::now() + Duration::days(2), "customer_id": "bob"});
    let t = take(&w, vec![twice.clone(), twice, nobody, future, json!({"event_id": 1})]).await;
    assert_eq!((t.accepted, t.duplicates, t.rejected.len()), (1, 1, 3));
    assert_eq!(t.rejected.iter().map(|r| r.index).collect::<Vec<_>>(), [2, 3, 4]);

    // Restricted: kept, but not looked at. Erased: gone, and stays gone.
    let now = Utc::now();
    privacy::restrict(&w.pool, w.tenant, "ann", &["all".into()], "r1", now)
        .await
        .unwrap();
    assert_eq!(
        report(&w, at(DAY), "attribution", p.clone()).await["total"]["conversions"],
        0.0
    );
    privacy::lift(&w.pool, w.tenant, "ann", "all", "t", now).await.unwrap();
    assert_eq!(report(&w, at(DAY), "attribution", p).await["total"]["conversions"], 1.0);
    w.intake().erase_customer(w.tenant, "ann", "t").await.unwrap();
    let held: i64 =
        sqlx::query_scalar("SELECT count(*) FROM analytics_events WHERE customer_id='ann' OR anonymous_id='~v1'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(held, 0);
    let t = take(
        &w,
        vec![
            ev("page", "~v1", 0, json!({})),
            ev("page", "ann", 0, json!({})),
            ev("page", "ann-2", 0, json!({})),
        ],
    )
    .await;
    assert_eq!((t.accepted, t.erased), (0, 3));
}

#[sqlx::test]
async fn goals_fit_the_events_you_already_have(pool: PgPool) {
    let w = World::new(pool);
    // A Squid-CRM deal: `updated` comes for every edit, amounts in millionths.
    goal(&w, "won", json!({"name": "Deal won", "event": "opportunity.updated", "match": {"stage": "CUSTOMER"}, "unique_by": ["id"],
        "revenue_path": ["amount", "amountMicros"], "revenue_scale": 0.000001, "currency_path": ["amount", "currencyCode"]})).await;
    let deal = |id: &str, stage: &str, micros: i64| json!({"id": id, "stage": stage, "amount": {"amountMicros": micros, "currencyCode": "EUR"}});
    w.event("ann", "page", json!({"utm_source": "ads"})).await;
    w.clock.advance(Duration::seconds(5));
    for (id, stage) in [
        ("d1", "PROPOSAL"),
        ("d1", "CUSTOMER"),
        ("d1", "CUSTOMER"),
        ("d2", "CUSTOMER"),
    ] {
        w.event("ann", "opportunity.updated", deal(id, stage, 2_500_000_000))
            .await;
    }
    let now = w.clock.now() + Duration::seconds(1);
    let r = report(&w, now, "cohorts", json!({"goal": "won"})).await;
    assert_eq!(
        (&r["overall"]["conversions"], &r["overall"]["revenue"]),
        (&json!(2), &json!({"EUR": 5000.0}))
    );
    let o = report(
        &w,
        now,
        "overview",
        json!({"goal": "won", "from": now - Duration::days(1)}),
    )
    .await;
    let total: i64 = o["days"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["conversions"].as_i64().unwrap())
        .sum();
    assert_eq!(total, 2);

    let bad = |g: Value| {
        let (w, g) = (w.clone(), serde_json::from_value::<Goal>(g).unwrap());
        async move {
            analytics::save_goal(&w.pool, w.tenant, "k", &g, "t", Utc::now())
                .await
                .is_err()
        }
    };
    assert!(bad(json!({"name": "", "event": "x"})).await);
    assert!(bad(json!({"name": "x", "event": "x", "match": ["a"]})).await);
    assert!(bad(json!({"name": "x", "event": "x", "revenue_scale": 0})).await);
    analytics::remove_goal(&w.pool, w.tenant, "won", "t", Utc::now())
        .await
        .unwrap();
    assert!(analytics::goals(&w.pool, w.tenant).await.unwrap().is_empty());
}

#[sqlx::test]
async fn where_people_stop_in_a_journey(pool: PgPool) {
    let w = World::new(pool);
    purchase_goal(&w).await;
    let id = w
        .publish(
            "onboarding",
            on(
                "signup",
                "wait",
                json!([
                {"id": "wait", "kind": "wait_for_event", "timeout_seconds": 3600, "on_timeout": "nudge",
                    "branches": [{"event_type": "activated", "next": "end"}]},
                msg("nudge", "sms", "end"), end()]),
            ),
        )
        .await;
    let mut runs = vec![];
    for who in ["a", "b", "c", "d"] {
        runs.push(entered(&w.event(who, "signup", json!({})).await));
    }
    w.settle().await;
    w.event("a", "activated", json!({})).await;
    w.settle().await;
    pyoutreach::executions::control(
        &w.pool,
        w.tenant,
        runs[3],
        pyoutreach::executions::Control::Cancel,
        "t",
        w.clock.now(),
    )
    .await
    .unwrap();
    let p = json!({"journey_id": id, "goal": "buy"});
    let step = |r: &Value, id: &str| {
        r["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["step"] == id)
            .unwrap()
            .clone()
    };
    let r = report(&w, w.clock.now() + Duration::seconds(1), "steps", p.clone()).await;
    let s = step(&r, "wait");
    assert_eq!(
        (&s["reached"], &s["waiting"], &s["stopped_here"], &s["went_on_to"]),
        (&json!(4), &json!(2), &json!(1), &json!({"end": 1}))
    );
    assert_eq!(step(&r, "nudge")["reached"], 0);

    w.later(Duration::hours(2)).await;
    w.event("b", "order.paid", paid(5.0)).await;
    let now = w.clock.now() + Duration::seconds(1);
    let r = report(&w, now, "steps", p).await;
    let s = step(&r, "wait");
    assert_eq!(
        (&s["waiting"], &s["went_on_to"], &s["converted_after"]),
        (&json!(0), &json!({"end": 1, "nudge": 2}), &json!(1))
    );
    close(&step(&r, "nudge")["reached_share"], 0.5);
    close(&step(&r, "nudge")["conversion_rate_after"], 0.5);

    let r = report(&w, now, "funnel", json!({"steps": "signup,activated,order.paid"})).await;
    let n: Vec<&Value> = r["steps"].as_array().unwrap().iter().map(|s| &s["people"]).collect();
    assert_eq!(n, [4, 1, 0], "b bought without activating first");
    let r = report(&w, now, "funnel", json!({"steps": "signup,order.paid"})).await;
    assert_eq!(r["steps"][1]["people"], 1);
    assert!(try_report(&w, now, "funnel", json!({"steps": "signup"})).await.is_err());

    w.publish(
        "second",
        on(
            "order.paid",
            "d",
            json!([{"id": "d", "kind": "delay", "seconds": 60, "next": "end"}, end()]),
        ),
    )
    .await;
    w.event("b", "order.paid", paid(5.0)).await;
    let r = report(&w, now, "overlap", json!({})).await;
    assert_eq!(
        (&r["pairs"][0]["customers"], r["pairs"].as_array().unwrap().len()),
        (&json!(1), 1)
    );
    let r = report(&w, now, "frequency", json!({"goal": "buy"})).await;
    assert_eq!(
        r["groups"],
        json!([{"messages": "1", "customers": 2, "converted": 1, "conversion_rate": 0.5, "clicks_per_message": 0.0,
        "unsubscribed": 0, "unsubscribe_rate": 0.0}])
    );

    // Undoing a bad load takes its entries back out of the numbers.
    let mut e = pyoutreach::intake::Event {
        event_id: Uuid::new_v4(),
        event_type: "signup".into(),
        customer_id: "wrong".into(),
        occurred_at: w.clock.now(),
        data: json!({}),
        batch_id: Some("load-7".into()),
    };
    w.intake().event(w.tenant, e.clone()).await.unwrap();
    (e.event_id, e.customer_id) = (Uuid::new_v4(), "wrong-2".into());
    w.intake().event(w.tenant, e).await.unwrap();
    let entries = |r: &Value| {
        r["journeys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["journey"] == "onboarding")
            .unwrap()["entries"]
            .clone()
    };
    assert_eq!(entries(&report(&w, now, "journeys", json!({})).await), 6);
    w.intake().cancel_batch(w.tenant, "load-7", "t").await.unwrap();
    assert_eq!(entries(&report(&w, now, "journeys", json!({})).await), 4);
}

#[sqlx::test]
async fn holdouts_show_what_a_journey_changes(pool: PgPool) {
    let w = World::new(pool);
    purchase_goal(&w).await;
    let mut graph = on("signup", "hi", json!([msg("hi", "sms", "end"), end()]));
    graph["holdout_percent"] = json!(20);
    let id = w.publish("welcome", graph.clone()).await;
    let (mut kept, mut out) = (vec![], vec![]);
    for i in 0..900 {
        let who = format!("c{i}");
        match &w.event(&who, "signup", json!({})).await.entries[..] {
            [Entry::Entered { .. }] => kept.push(who),
            [Entry::HeldOut { .. }] => out.push(who),
            other => panic!("{other:?}"),
        }
    }
    assert!((130..=230).contains(&out.len()), "{} held out", out.len());
    assert!(out.iter().all(|c| held_out(20, c, id)));
    // Asking again changes nothing: the same person stays out.
    assert!(matches!(
        w.event(&out[0], "signup", json!({})).await.entries[..],
        [Entry::HeldOut { .. }]
    ));
    w.settle().await;
    assert_eq!(w.sent().len(), kept.len(), "held-out customers get nothing");

    // 30% of one, 10% of the other, buy for 10 euros.
    w.clock.advance(Duration::hours(1));
    for (people, every) in [(&kept, 3), (&out, 10)] {
        for c in people.iter().step_by(every) {
            w.event(c, "order.paid", json!({"revenue": 10, "currency": "EUR"}))
                .await;
        }
    }
    let now = w.clock.now() + Duration::seconds(1);
    let r = report(&w, now, "lift", json!({"goal": "buy", "journey_id": id})).await;
    let (base, j) = (&r["baseline"], &r["compared"][0]);
    assert_eq!(
        (&base["arm"], &base["customers"]),
        (&json!("held_out"), &json!(out.len()))
    );
    assert_eq!(j["customers"], json!(kept.len()));
    let expected = j["conversion_rate"].as_f64().unwrap() - base["conversion_rate"].as_f64().unwrap();
    close(&j["lift"]["rate_difference"], expected);
    assert_eq!(j["lift"]["verdict"], "higher");
    close(&j["incremental_conversions"], expected * kept.len() as f64);
    close(&j["incremental_revenue"]["EUR"], expected * 10.0 * kept.len() as f64);

    // A new version without a holdout has nothing to compare.
    graph.as_object_mut().unwrap().remove("holdout_percent");
    let draft = w.journeys().get(id).await.unwrap();
    w.journeys().save_draft(id, &graph, draft.draft_revision).await.unwrap();
    w.journeys().publish(id).await.unwrap();
    let e = try_report(&w, now, "lift", json!({"goal": "buy", "journey_id": id}))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("no holdout"), "{e}");
    let r = report(&w, now, "lift", json!({"goal": "buy", "journey_id": id, "version": 1})).await;
    assert_eq!(r["baseline"]["customers"], json!(out.len()));

    // A receipt must reach everyone.
    graph["holdout_percent"] = json!(20);
    graph["nodes"][0]["purpose"] = json!("transactional");
    let (issues, _) = w.journeys().check(&graph).await.unwrap();
    assert_eq!(issues[0].code, "holdout");
}

#[sqlx::test]
async fn branches_of_a_split_are_compared(pool: PgPool) {
    let w = World::new(pool);
    purchase_goal(&w).await;
    let id = w
        .publish(
            "offer",
            on("signup", "ab", json!([
                {"id": "ab", "kind": "split", "branches": [{"weight": 1, "next": "plain"}, {"weight": 1, "next": "discount"}]},
                msg("plain", "sms", "end"), msg("discount", "sms", "end"), end()])),
        )
        .await;
    for i in 0..60 {
        w.event(&format!("c{i}"), "signup", json!({})).await;
    }
    w.settle().await;
    let now = w.clock.now() + Duration::seconds(1);
    let r = report(&w, now, "lift", json!({"goal": "buy", "journey_id": id, "split": "ab"})).await;
    assert_eq!(
        (&r["baseline"]["arm"], &r["compared"][0]["arm"]),
        (&json!("plain"), &json!("discount"))
    );
    let n = |v: &Value| v["customers"].as_i64().unwrap();
    assert_eq!(n(&r["baseline"]) + n(&r["compared"][0]), 60);
    assert_eq!(r["compared"][0]["lift"]["verdict"], "too_few_people");
    assert!(try_report(
        &w,
        now,
        "lift",
        json!({"goal": "buy", "journey_id": id, "split": "plain"})
    )
    .await
    .is_err());
}

#[sqlx::test]
async fn unusual_days_and_returning_people(pool: PgPool) {
    let w = World::new(pool);
    purchase_goal(&w).await;
    let mut events = vec![];
    for d in 0..40 {
        let orders = if d == 35 { 40 } else { 5 };
        (0..orders).for_each(|i| events.push(ev("order.paid", &format!("p{d}-{i}"), d * DAY + i, paid(1.0))));
    }
    // Four people start in the first week; two come back a week later.
    for p in ["a", "b", "c", "d"] {
        events.push(ev("signup", p, 100, json!({})));
    }
    events.push(ev("login", "a", 8 * DAY, json!({})));
    events.push(ev("login", "a", 9 * DAY, json!({})));
    events.push(ev("login", "b", 7 * DAY + 100, json!({})));
    events.push(ev("login", "c", 7 * DAY + 99, json!({})));
    take(&w, events).await;
    let r = report(
        &w,
        at(40 * DAY + 5),
        "overview",
        json!({"goal": "buy", "from": t0(), "to": at(40 * DAY)}),
    )
    .await;
    assert_eq!(r["days"].as_array().unwrap().len(), 40);
    assert_eq!(
        r["unusual"],
        json!([{"day": "2026-04-06", "metric": "conversions", "value": 40.0, "expected": 5.0}])
    );
    assert_eq!(r["days"][0]["revenue"], json!({"EUR": 5.0}));

    let p = json!({"start": "event:signup", "event": "login", "from": t0(), "to": at(7 * DAY), "window_days": 28});
    let r = report(&w, at(16 * DAY), "retention", p).await;
    let c = &r["cohorts"][0];
    assert_eq!((&c["cohort"], &c["members"]), (&json!("2026-W10"), &json!(4)));
    // Only weeks that are over for everyone counted are shown.
    assert_eq!(c["weeks"].as_array().unwrap().len(), 2);
    assert_eq!(
        (&c["weeks"][0]["returned"], &c["weeks"][1]["returned"]),
        (&json!(2), &json!(0))
    );

    let names = report(&w, at(40 * DAY), "event-names", json!({})).await;
    assert_eq!(names["events"][1]["event_name"], "order.paid");
    assert!(matches!(
        try_report(&w, at(0), "nope", json!({})).await,
        Err(Error::NotFound(_))
    ));
}

/// Random histories, worked out again the slow way.
#[sqlx::test]
async fn agrees_with_a_naive_recalculation(pool: PgPool) {
    let w = World::new(pool);
    purchase_goal(&w).await;
    let mut seed = 7u64;
    let mut next = move |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    type Seen = (i64, Option<&'static str>, f64);
    let mut history: BTreeMap<String, Vec<Seen>> = BTreeMap::new();
    let mut events = vec![];
    for i in 0..900 {
        let who = format!("p{}", next(120));
        // Never two at once, so the order is not in doubt.
        let t = (next(80) * 86_400 + next(86_400 / 1000) * 1000 + i) as i64;
        if next(4) == 0 {
            let amount = next(90) as f64 + 1.0;
            events.push(ev("order.paid", &who, t, paid(amount)));
            history.entry(who).or_default().push((t, None, amount));
        } else {
            let source = ["google", "ads", "partner", "tv"][next(4) as usize];
            events.push(ev("page", &who, t, json!({"source": source})));
            history.entry(who).or_default().push((t, Some(source), 0.0));
        }
    }
    assert_eq!(take(&w, events).await.accepted, 900);
    history.values_mut().for_each(|h| h.sort_by_key(|e| e.0));
    let (from, to, window, lookback) = (10 * DAY, 60 * DAY, 14 * DAY, 20 * DAY);

    let mut members: BTreeMap<&str, (u64, u64, u64, f64)> = BTreeMap::new();
    let mut last_touch: BTreeMap<&str, (f64, f64)> = BTreeMap::new();
    let mut linear: BTreeMap<&str, f64> = BTreeMap::new();
    for h in history.values() {
        if let Some((start, Some(source), _)) = h.iter().find(|e| e.1.is_some()) {
            if (from..to).contains(start) {
                let bought: Vec<f64> = h
                    .iter()
                    .filter(|e| e.1.is_none() && e.0 >= *start && e.0 < start + window)
                    .map(|e| e.2)
                    .collect();
                let m = members.entry(source).or_default();
                m.0 += 1;
                m.1 += u64::from(!bought.is_empty());
                m.2 += bought.len() as u64;
                m.3 += bought.iter().sum::<f64>();
            }
        }
        for c in h.iter().filter(|e| e.1.is_none() && (from..to).contains(&e.0)) {
            let mut touches: Vec<(i64, &str)> = vec![];
            for (t, source, _) in h.iter().filter(|e| e.0 <= c.0 && e.0 > c.0 - lookback) {
                let Some(s) = source else { continue };
                match touches.last_mut() {
                    Some(l) if l.1 == *s && t - l.0 < 1800 => l.0 = *t,
                    _ => touches.push((*t, s)),
                }
            }
            if let Some(l) = touches.last() {
                let e = last_touch.entry(l.1).or_default();
                (e.0, e.1) = (e.0 + 1.0, e.1 + c.2);
            }
            for t in &touches {
                *linear.entry(t.1).or_default() += 1.0 / touches.len() as f64;
            }
        }
    }
    let p = |more: Value| {
        let mut p = json!({"goal": "buy", "by": "source", "from": at(from), "to": at(to)});
        p.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        p
    };
    let r = report(&w, at(100 * DAY), "cohorts", p(json!({"window_days": 14}))).await;
    assert_eq!(r["groups"].as_array().unwrap().len(), members.len());
    for (source, m) in members {
        let g = group(&r, json!({"source": source}));
        assert_eq!(
            (&g["members"], &g["converted"], &g["conversions"]),
            (&json!(m.0), &json!(m.1), &json!(m.2)),
            "{source}"
        );
        close(&g["revenue"]["EUR"], m.3);
        // With everyone watched to the end, expected and actual agree.
        close(&g["expected_rate"], m.1 as f64 / m.0 as f64);
    }
    let r = report(&w, at(100 * DAY), "attribution", p(json!({"lookback_days": 20}))).await;
    for (source, (n, money)) in last_touch {
        let m = &group(&r, json!({"source": source}))["models"];
        close(&m["last_touch"]["conversions"], n);
        close(&m["last_touch"]["revenue"]["EUR"], money);
        close(&m["linear"]["conversions"], linear[source]);
    }
}

async fn load(w: &World, now: DateTime<Utc>, rows: events::Rows<'_>, batch: &str) -> events::Backfilled {
    events::backfill(&w.pool, w.tenant, "api:import", batch, rows, now)
        .await
        .unwrap()
}

#[sqlx::test]
async fn late_data_is_loaded_counted_and_flagged(pool: PgPool) {
    let w = World::new(pool);
    let now = w.clock.now();
    let graph = json!({"trigger": {"kind": "event", "event_type": "order.paid", "max_event_age_hours": 24},
        "entry": "mail", "nodes": [msg("mail", "email", "end"), end()]});
    w.publish("thanks", graph).await;

    // An order three days old starts nothing; one from an hour ago does.
    let old = w
        .event_at("ann", "order.paid", json!({}), now - Duration::days(3))
        .await;
    assert!(
        matches!(&old.entries[..], [Entry::NotEligible { reason, .. }] if reason.contains("hours old")),
        "{:?}",
        old.entries
    );
    entered(
        &w.event_at("ann", "order.paid", json!({}), now - Duration::hours(1))
            .await,
    );
    w.settle().await;
    let message: Uuid = sqlx::query_scalar("SELECT id FROM outbox_messages WHERE customer_id='ann'")
        .fetch_one(&w.pool)
        .await
        .unwrap();

    // The open, reported later to analytics, belongs to that message.
    let open = json!({"event_id": "open-1", "event_name": "email.opened", "event_timestamp": now,
        "customer_id": "ann", "properties": {"message_id": message}});
    let taken = events::take(&w.pool, w.tenant, "api:esp", None, vec![open.clone()], now)
        .await
        .unwrap();
    assert_eq!((taken.accepted, taken.duplicates), (1, 0));
    let (name, journey): (String, Option<Uuid>) =
        sqlx::query_as("SELECT event_name, journey_id FROM analytics_events WHERE event_id='open-1'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(name, "message.opened");
    assert!(journey.is_some());
    let again = events::take(&w.pool, w.tenant, "api:esp", None, vec![open], now)
        .await
        .unwrap();
    assert_eq!(again.duplicates, 1);

    // A backfill, in each format, starts no journey even of the trigger's event.
    let runs = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM executions")
            .fetch_one(&w.pool)
            .await
            .unwrap()
    };
    let before = runs().await;
    let day = |d: i64| (now - Duration::days(d)).to_rfc3339();
    let csv = format!(
        "event_id,event_name,event_timestamp,customer_id,revenue,currency,plan\n\
         o-1,order.paid,{},bea,12.5,eur,pro\n\
         o-2,order.paid,{},cy,8,EUR,\n\
         o-3,order.paid,not a time,dee,1,EUR,\n",
        day(200),
        day(100)
    );
    let b = load(&w, now, events::Rows::Csv(csv.as_bytes()), "history-1").await;
    assert_eq!((b.taken.accepted, b.rejected_total), (2, 1));
    assert_eq!(b.taken.rejected[0].index, 2);
    assert_eq!(b.earliest.unwrap().to_rfc3339(), day(200));
    let (plan, revenue): (Value, f64) =
        sqlx::query_as("SELECT properties, revenue::float8 FROM analytics_events WHERE event_id='o-1'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((plan["plan"].as_str(), revenue), (Some("pro"), 12.5));
    let ndjson = format!(
        "{{\"event_id\": \"o-4\", \"event_name\": \"order.paid\", \"event_timestamp\": \"{}\", \"customer_id\": \"eve\"}}\n\n",
        day(50)
    );
    assert_eq!(
        load(&w, now, events::Rows::Ndjson(ndjson.as_bytes()), "history-2")
            .await
            .taken
            .accepted,
        1
    );
    let list = json!({"events": [{"event_id": "o-1", "event_name": "order.paid", "event_timestamp": day(200), "customer_id": "bea"}]});
    let again = load(&w, now, events::Rows::Json(list.to_string().as_bytes()), "history-3").await;
    assert_eq!(again.taken.duplicates, 1);
    assert!(
        events::backfill(&w.pool, w.tenant, "api:import", "x", events::Rows::Json(b"[]"), now)
            .await
            .is_err()
    );
    assert_eq!(runs().await, before);

    // Taken back as a whole.
    w.intake().cancel_batch(w.tenant, "history-1", "t").await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM analytics_events WHERE event_id IN ('o-1','o-2')")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);

    // How late things come: nine clicks a minute late, one six hours late.
    let mut late = vec![];
    for i in 0..9 {
        late.push(
            json!({"event_id": format!("c-{i}"), "event_name": "page.viewed", "customer_id": "fay",
            "event_timestamp": now - Duration::seconds(60)}),
        );
    }
    late.push(
        json!({"event_id": "c-9", "event_name": "page.viewed", "customer_id": "fay",
        "event_timestamp": now - Duration::hours(6)}),
    );
    events::take(&w.pool, w.tenant, "api:web", None, late, now)
        .await
        .unwrap();
    let f = report(&w, now + Duration::seconds(1), "freshness", json!({})).await;
    let page = f["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event_name"] == "page.viewed")
        .unwrap();
    assert_eq!(page["count"], 10);
    assert_eq!(page["p50_late_seconds"], 60.0);
    close(&page["late_over_1h_share"], 0.1);
    // History loads (the backfill above) are not lateness.
    let paid = f["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event_name"] == "order.paid");
    assert_eq!(paid.map(|p| p["history_loaded"].clone()), Some(json!(1)));
    assert!(f["provisional_since"].as_str().is_some(), "{f}");
    let o = report(&w, now + Duration::seconds(1), "overview", json!({})).await;
    assert_eq!(o["provisional_since"], f["provisional_since"]);
}
