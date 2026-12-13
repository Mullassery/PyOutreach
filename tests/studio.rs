//! Email Studio against a real Postgres: from design to the message a
//! customer gets.

mod support;

use std::collections::BTreeMap;

use chrono::Utc;
use pyoutreach::analytics;
use pyoutreach::quality::{save_settings, Settings};
use pyoutreach::studio::compile::{Brand, Component};
use pyoutreach::studio::render::{PREFERENCES, UNSUBSCRIBE};
use pyoutreach::studio::{Change, NewEmail, Studio, STARTERS};
use pyoutreach::{templates, Error};
use serde_json::{json, Value};
use sqlx::PgPool;
use support::*;

// Borrowed, never leaked: a leaked World keeps its pool, and sqlx gets the
// connections it lent that pool back only when the pool is dropped.
fn studio<'a>(w: &'a World, actor: &'static str, approver: bool) -> Studio<'a> {
    Studio {
        pool: &w.pool,
        tenant: w.tenant,
        actor,
        now: Utc::now(),
        approver,
    }
}
fn admin(w: &World) -> Studio<'_> {
    studio(w, "ops", true)
}
fn new(key: &str, starter: Option<&str>, design: Option<Value>) -> NewEmail {
    NewEmail {
        key: key.into(),
        name: format!("Email {key}"),
        starter: starter.map(String::from),
        design,
        ..Default::default()
    }
}
/// A journey that sends `key` on `go`.
async fn sends(w: &World, key: &str) {
    sends_on(w, key, "go").await
}
async fn sends_on(w: &World, key: &str, event: &str) {
    let g = on(
        event,
        "m",
        json!([{"id": "m", "kind": "message", "channel": "email", "template": key, "next": "end"}, end()]),
    );
    let id = w.journeys().create(&format!("send {key}"), &g).await.unwrap().id;
    w.journeys().publish(id).await.unwrap();
}
/// What the customer got, as stored when it was sent.
async fn got(w: &World, customer: &str) -> (Value, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT rendered, variant, language FROM outbox_messages WHERE tenant_id=$1 AND customer_id=$2 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(w.tenant)
    .bind(customer)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}
fn fill_images(v: &mut Value) {
    match v {
        Value::Object(o) => {
            if o.get("type") == Some(&json!("image")) && o.get("src").is_none_or(|s| s == "") {
                o.insert("src".into(), json!("https://cdn.shop.example/picture.png"));
            }
            o.values_mut().for_each(fill_images);
        }
        Value::Array(a) => a.iter_mut().for_each(fill_images),
        _ => {}
    }
}
fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}
fn email(blocks: Value) -> Value {
    json!({"subject": "Hello {{ customer.first_name | default: 'you' }}", "preheader": "p",
        "sections": [{"id": "main", "columns": [{"blocks": blocks}]},
            {"id": "foot", "columns": [{"blocks": [{"type": "address", "text": "1 High St"}, {"type": "unsubscribe", "text": "Stop"}]}]}]})
}

#[sqlx::test]
async fn every_starter_publishes_and_reaches_a_customer(pool: PgPool) {
    let w = World::new(pool);
    let s = admin(&w);
    s.save_brand(
        "shop",
        &Brand {
            name: "Shop".into(),
            logo: "https://cdn.shop.example/logo.png".into(),
            address: "1 High St".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO products VALUES ($1,'p1','Green tea','https://shop.example/1','https://cdn.shop.example/1.png',12.5,15,'EUR','{tea}',2,true,now()),
                 ($1,'p2','Mug','https://shop.example/2',NULL,8,NULL,'EUR','{kitchen}',9,true,now()),
                 ($1,'p3','Gone','https://shop.example/3',NULL,1,NULL,'EUR','{tea}',99,false,now())")
        .bind(w.tenant).execute(&w.pool).await.unwrap();
    *w.fake.profile.lock().unwrap() = json!({"core/contact@1.0": {"email": "asha@example.com"},
        "core/person@1.0": {"first_name": "Asha & Co"}, "shop/loyalty@1.0": {"membership_tier": "Gold", "interest_category": "tea"}});
    let starters: Vec<Value> = serde_json::from_str(STARTERS).unwrap();
    for (i, st) in starters.iter().enumerate() {
        let key = st["key"].as_str().unwrap();
        let mut n = new(key, Some(key), None);
        n.brand = Some("shop".into());
        let e = s.create(&n).await.unwrap();
        // As a person would: pick the images the starter leaves open.
        let mut d = serde_json::to_value(&e.design).unwrap();
        fill_images(&mut d);
        let change = Change {
            name: None,
            design: d,
            expected_revision: e.revision,
        };
        s.save(key, &change).await.unwrap();
        let p = s
            .publish(key, w.tenant)
            .await
            .unwrap_or_else(|e| panic!("{key}: {e:?}"));
        assert_eq!(p.version, 1);
        sends_on(&w, key, key).await;
        let event = json!({"order_id": "1042", "total": 1499, "currency": "INR", "title": "Launch", "cart_url": "https://shop.example/cart",
            "items": [{"name": "Linen shirt", "price": 49, "currency": "EUR", "url": "https://shop.example/p/1", "quantity": 2}]});
        let customer = format!("c{i}");
        w.event(&customer, key, event).await;
        w.settle().await;
        let (r, variant, _) = got(&w, &customer).await;
        let body = r["body"].as_str().unwrap_or_else(|| panic!("{key} was not sent: {r}"));
        assert!(!body.contains("{{") && !body.contains("{%"), "{key}: {body}");
        assert_eq!(variant.as_deref(), Some("A"));
        assert!(r["text"].as_str().unwrap().len() > 10, "{key}");
        match key {
            "welcome" => {
                assert_eq!(r["subject"], "Welcome, Asha & Co");
                assert!(body.contains("Welcome aboard, Asha &amp; Co"), "escaped once");
            }
            "promotion" => {
                assert!(
                    body.contains("Green tea")
                        && body.contains("€12.50")
                        && !body.contains("Mug")
                        && !body.contains("Gone"),
                    "{body}"
                );
                assert!(body.contains("Gold member"), "the Gold-only text");
                assert!(
                    body.contains(UNSUBSCRIBE) && body.contains(PREFERENCES),
                    "filled in only when sent"
                );
            }
            "cart" => assert!(body.contains("Linen shirt") && body.contains("€49.00")),
            "receipt" => {
                assert!(
                    body.contains("₹1,499.00")
                        && !body.contains("2 × Notebook")
                        && body.contains("2 &times; Linen shirt"),
                    "{body}"
                );
                assert!(!body.contains(UNSUBSCRIBE));
            }
            _ => {}
        }
    }
    // Not Gold, and nothing in their category: other content, the best products.
    *w.fake.profile.lock().unwrap() =
        json!({"email": "bo@example.com", "first_name": "Bo", "interest_category": "garden"});
    w.event("bo", "promotion", json!({})).await;
    w.settle().await;
    let promotion = sqlx::query_scalar::<_, Value>(
        "SELECT rendered FROM outbox_messages WHERE customer_id='bo' AND template='promotion'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    let body = promotion["body"].as_str().unwrap();
    assert!(
        !body.contains("Gold member") && body.contains("Mug") && body.contains("Green tea"),
        "{body}"
    );
    assert!(
        body.find("Mug").unwrap() < body.find("Green tea").unwrap(),
        "best ranked first"
    );
}

fn refused<T>(r: Result<T, Error>) -> bool {
    matches!(r, Err(Error::Conflict(_)))
}

#[sqlx::test]
async fn approval_versions_and_locks(pool: PgPool) {
    let w = World::new(pool);
    let settings = Settings {
        require_email_approval: true,
        ..Default::default()
    };
    save_settings(&w.pool, w.tenant, &settings, "t", Utc::now())
        .await
        .unwrap();
    let (designer, reviewer, ops) = (studio(&w, "dee", false), studio(&w, "rae", true), admin(&w));
    let mut design = email(json!([text_block("<p>One</p>")]));
    design["sections"][1]["locked"] = json!(true);
    let e = designer.create(&new("news", None, Some(design.clone()))).await.unwrap();
    assert_eq!(e.state, "draft");

    // Nothing goes out without a second person's approval.

    assert!(refused(ops.publish("news", w.tenant).await));
    assert!(refused(designer.publish("news", w.tenant).await));
    let t = templates::NewTemplate {
        channel: pyoutreach::graph::Channel::Email,
        subject: Some("s".into()),
        body: "b".into(),
        text: None,
        link: None,
    };
    assert!(
        refused(templates::save(&w.pool, w.tenant, "news", &t, "t", Utc::now()).await),
        "not around the studio"
    );
    assert!(
        refused(templates::save(&w.pool, w.tenant, "other", &t, "t", Utc::now()).await),
        "nor any email"
    );
    designer.submit("news").await.unwrap();
    let asker = studio(&w, "rae", true);
    asker
        .save(
            "news",
            &Change {
                name: None,
                design: design.clone(),
                expected_revision: designer.email("news").await.unwrap().revision,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        designer.email("news").await.unwrap().state,
        "in_review",
        "saving the same thing changes nothing"
    );
    assert!(refused(designer.approve("news", None).await));
    let rejected = reviewer.reject("news", "Shorter please").await.unwrap();
    assert_eq!(
        (rejected.state.as_str(), rejected.review_note.as_deref()),
        ("draft", Some("Shorter please"))
    );
    designer.submit("news").await.unwrap();
    assert!(
        refused(studio(&w, "dee", true).approve("news", None).await),
        "not by whoever asked"
    );
    reviewer.approve("news", Some("ok")).await.unwrap();
    assert_eq!(ops.publish("news", w.tenant).await.unwrap().version, 1);
    sends(&w, "news").await;

    // A locked section is only for approvers, and an edit needs approval again.
    let mut changed = design.clone();
    changed["sections"][1]["columns"][0]["blocks"][0]["text"] = json!("2 Low St");
    let revision = designer.email("news").await.unwrap().revision;
    let e = designer
        .save(
            "news",
            &Change {
                name: None,
                design: changed.clone(),
                expected_revision: revision,
            },
        )
        .await;
    assert!(matches!(e, Err(Error::Conflict(m)) if m.contains("locked")));
    changed = design.clone();
    changed["sections"][0]["columns"][0]["blocks"][0]["text"] = json!("<p>Two</p>");
    let e = designer
        .save(
            "news",
            &Change {
                name: Some("Renamed".into()),
                design: changed.clone(),
                expected_revision: revision,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (e.state.as_str(), e.name.as_str(), e.published_version),
        ("draft", "Renamed", Some(1))
    );
    assert!(
        matches!(designer.save("news", &Change { name: None, design: changed.clone(), expected_revision: revision }).await,
        Err(Error::Conflict(m)) if m.contains("revision"))
    );
    designer.submit("news").await.unwrap();
    reviewer.approve("news", None).await.unwrap();
    assert_eq!(ops.publish("news", w.tenant).await.unwrap().version, 2);

    // The journey published earlier keeps sending version 1.
    *w.fake.profile.lock().unwrap() = json!({"email": "a@example.com"});
    w.event("ann", "go", json!({})).await;
    w.settle().await;
    let (r, _, _) = got(&w, "ann").await;
    assert!(r["body"].as_str().unwrap().contains("One"));
    let versions = ops.versions("news").await.unwrap();
    assert_eq!(versions.iter().map(|v| v.version).collect::<Vec<_>>(), [2, 1]);
    let back = ops.restore("news", 1).await.unwrap();
    assert_eq!(back.design.sections[0].columns[0].blocks[0].str("text"), "<p>One</p>");
    assert!(
        sqlx::query("UPDATE templates SET body='x' WHERE key='news'")
            .execute(&w.pool)
            .await
            .is_err(),
        "versions never change"
    );

    // Archived: kept, not published.
    ops.archive("news", true).await.unwrap();
    assert!(refused(ops.publish("news", w.tenant).await));
    assert!(ops.emails(&Default::default()).await.unwrap().is_empty());
    ops.archive("news", false).await.unwrap();
}

#[sqlx::test]
async fn errors_stop_publishing(pool: PgPool) {
    let w = World::new(pool);
    let s = admin(&w);
    s.create(&new(
        "bad",
        None,
        Some(json!({"subject": "x", "sections": [{"columns": [{"blocks": [
        {"type": "button", "text": "Go"}, {"type": "text", "text": "{{ custmer.name }}"}]}]}]})),
    ))
    .await
    .unwrap();
    let Err(Error::Issues(issues)) = s.publish("bad", w.tenant).await else {
        panic!()
    };
    let codes: Vec<&str> = issues.iter().map(|i| i.code).collect();
    assert!(
        codes.contains(&"link") && codes.contains(&"variable") && codes.contains(&"unsubscribe"),
        "{codes:?}"
    );
    assert!(issues.iter().any(|i| i.node.is_some()), "a block is named");
    assert!(matches!(
        templates::get(&w.pool, w.tenant, "bad", None).await,
        Err(Error::NotFound(_))
    ));
}

#[sqlx::test]
async fn variants_and_languages_per_customer(pool: PgPool) {
    let w = World::new(pool);
    let s = admin(&w);
    let mut d = email(
        json!([{"type": "text", "id": "hi", "text": "<p>Hello</p>"}, {"type": "button", "id": "go", "text": "Shop", "href": "https://shop.example"}]),
    );
    d["experiment"] = json!({"weight": 50, "metric": "clicked", "min_people": 100,
        "variants": [{"name": "B", "weight": 50, "subject": "Last chance, {{ customer.first_name | default: 'you' }}"}]});
    d["translations"] = json!({"de": {"subject": "Hallo", "hi.text": "<p>Guten Tag</p>", "go.text": "Kaufen"}});
    s.create(&new("offer", None, Some(d))).await.unwrap();
    s.publish("offer", w.tenant).await.unwrap();
    sends(&w, "offer").await;
    let mut seen = BTreeMap::new();
    for i in 0..400 {
        let language = if i % 4 == 0 { "de-AT" } else { "en" };
        *w.fake.profile.lock().unwrap() =
            json!({"email": format!("p{i}@example.com"), "first_name": "Kim", "language": language});
        let c = format!("p{i}");
        w.event(&c, "go", json!({})).await;
        w.settle().await;
        let (r, variant, lang) = got(&w, &c).await;
        let variant = variant.unwrap();
        let german = lang.as_deref() == Some("de");
        assert_eq!(german, i % 4 == 0);
        let subject = r["subject"].as_str().unwrap();
        match (variant.as_str(), german) {
            ("A", false) => assert_eq!(subject, "Hello Kim"),
            ("B", false) => assert_eq!(subject, "Last chance, Kim"),
            // German is translated from A; B only changed the subject.
            (_, true) => assert!(subject == "Hallo" || subject == "Last chance, Kim", "{subject}"),
            _ => unreachable!(),
        }
        if german {
            assert!(
                r["body"].as_str().unwrap().contains("Guten Tag") && r["body"].as_str().unwrap().contains("Kaufen")
            );
        }
        // The same person always gets the same variant.
        w.event(&c, "go", json!({})).await;
        w.settle().await;
        assert_eq!(got(&w, &c).await.1.unwrap(), variant);
        seen.entry(variant.clone()).or_insert_with(Vec::new).push(c);
    }
    assert!((150..=250).contains(&seen["A"].len()), "{}", seen["A"].len());

    // B gets clicked far more: a winner, once both have enough people.
    let clicks = |who: &[String], every: usize| {
        let w = w.clone();
        let who: Vec<String> = who.iter().step_by(every).cloned().collect();
        async move {
            for c in who {
                let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM outbox_messages WHERE customer_id=$1 LIMIT 1")
                    .bind(&c)
                    .fetch_one(&w.pool)
                    .await
                    .unwrap();
                w.event(&c, "email.clicked", json!({"message_id": id})).await;
            }
        }
    };
    clicks(&seen["A"], 10).await;
    clicks(&seen["B"], 2).await;
    let p = |more: Value| {
        serde_json::from_value::<analytics::Params>(
            json!({"template": "offer"})
                .as_object()
                .unwrap()
                .clone()
                .into_iter()
                .chain(more.as_object().unwrap().clone())
                .collect::<serde_json::Map<_, _>>()
                .into(),
        )
        .unwrap()
    };
    let r = analytics::run(&w.pool, w.tenant, Utc::now(), "experiment", &p(json!({})))
        .await
        .unwrap();
    assert_eq!(r["winner"], "B", "{r}");
    let b = &r["variants"][1];
    assert_eq!(b["people"], json!(seen["B"].len()));
    assert!((b["click_rate"].as_f64().unwrap() - 0.5).abs() < 0.01, "{b}");
    assert_eq!(b["messages"], json!(seen["B"].len() * 2));
    // Keeping it ends the experiment.
    let e = s.keep_variant("offer", "B").await.unwrap();
    assert!(e.design.experiment.is_none() && e.design.subject.starts_with("Last chance"));
}

#[sqlx::test]
async fn too_few_people_have_no_winner(pool: PgPool) {
    let w = World::new(pool);
    let s = admin(&w);
    let mut d = email(json!([text_block("<p>x</p>")]));
    d["experiment"] = json!({"weight": 1, "variants": [{"name": "B", "weight": 1, "preheader": "other"}]});
    s.create(&new("small", None, Some(d))).await.unwrap();
    s.publish("small", w.tenant).await.unwrap();
    sends(&w, "small").await;
    for i in 0..30 {
        *w.fake.profile.lock().unwrap() = json!({"email": "x@example.com"});
        w.event(&format!("s{i}"), "go", json!({})).await;
    }
    w.settle().await;
    let p: analytics::Params = serde_json::from_value(json!({"template": "small"})).unwrap();
    let r = analytics::run(&w.pool, w.tenant, Utc::now(), "experiment", &p)
        .await
        .unwrap();
    assert_eq!(r["winner"], Value::Null);
    assert!(
        r["reason"].as_str().unwrap().contains("of the 500 people needed"),
        "{r}"
    );
}

#[sqlx::test]
async fn components_are_shared_and_rolled_out(pool: PgPool) {
    let w = World::new(pool);
    let (s, designer) = (admin(&w), studio(&w, "dee", false));
    let footer = |text: &str| -> Component {
        serde_json::from_value(
            json!({"name": "Footer", "fields": [{"name": "note", "label": "Note", "default": "Thanks & bye"}],
            "section": {"columns": [{"blocks": [{"type": "text", "text": format!("<p>{text} [[note]]</p>")},
                {"type": "address", "text": "1 High St"}, {"type": "unsubscribe", "text": "Stop"}]}]}}),
        )
        .unwrap()
    };
    s.save_component("footer", footer("v1")).await.unwrap();
    let with = |fields: Value, version: Value| {
        json!({"subject": "s", "preheader": "p", "sections": [
        {"columns": [{"blocks": [text_block("<p>Body</p>")]}]}, {"id": "f", "component": "footer", "fields": fields, "version": version}]})
    };
    s.create(&new(
        "follows",
        None,
        Some(with(json!({"note": "<see you>"}), Value::Null)),
    ))
    .await
    .unwrap();
    s.create(&new("pinned", None, Some(with(json!({}), json!(1)))))
        .await
        .unwrap();
    s.create(&new("draft", None, Some(with(json!({}), Value::Null))))
        .await
        .unwrap();
    for k in ["follows", "pinned"] {
        s.publish(k, w.tenant).await.unwrap();
    }
    let body = |k: &'static str| {
        let w = w.clone();
        async move { templates::get(&w.pool, w.tenant, k, None).await.unwrap().content.body }
    };
    assert!(
        body("follows").await.contains("v1 &lt;see you&gt;") && body("pinned").await.contains("v1 Thanks &amp; bye")
    );

    s.save_component("footer", footer("v2")).await.unwrap();
    // Nothing published changes by itself.
    assert!(body("follows").await.contains("v1"));
    let u = s.usage("footer").await.unwrap();
    assert_eq!(u["emails"], json!(["draft", "follows", "pinned"]));
    let r = s.roll_out("footer").await.unwrap();
    assert_eq!(r.published, ["follows"]);
    assert_eq!(r.skipped.keys().collect::<Vec<_>>(), ["draft", "pinned"]);
    assert!(body("follows").await.contains("v2") && body("pinned").await.contains("v1"));
    let v = templates::get(&w.pool, w.tenant, "follows", None).await.unwrap();
    assert_eq!(v.studio.unwrap().components["footer"], 2);

    // Locked components are for approvers; other brands' need sharing.
    let mut locked = footer("v3");
    locked.section.locked = true;
    s.save_component("footer", locked).await.unwrap();
    assert!(matches!(
        designer.save_component("footer", footer("v4")).await,
        Err(Error::Conflict(_))
    ));
    s.save_brand(
        "a",
        &Brand {
            name: "A".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    s.save_brand(
        "b",
        &Brand {
            name: "B".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut own = footer("A's");
    own.brand = Some("a".into());
    s.save_component("a-footer", own).await.unwrap();
    let mut d = with(json!({}), Value::Null);
    d["sections"][1]["component"] = json!("a-footer");
    d["brand"] = json!("b");
    s.create(&new("crossed", None, Some(d))).await.unwrap();
    assert!(matches!(s.publish("crossed", w.tenant).await, Err(Error::Invalid(m)) if m.contains("not shared")));
    s.save_brand(
        "a",
        &Brand {
            name: "A".into(),
            shared: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    s.publish("crossed", w.tenant).await.unwrap();
}

#[sqlx::test]
async fn an_unsubscribe_link_needs_somewhere_to_go(pool: PgPool) {
    let w = World::new(pool);
    let s = admin(&w);
    s.create(&new("m", None, Some(email(json!([text_block("<p>Hi</p>")])))))
        .await
        .unwrap();
    s.publish("m", w.tenant).await.unwrap();
    let t = templates::get(&w.pool, w.tenant, "m", None).await.unwrap();
    let choice = t.choose("c", &json!({})).unwrap();
    let data = templates::Data {
        customer_id: "c",
        profile: &json!({}),
        event: &Value::Null,
        vars: &Value::Null,
        more: &json!({"unsubscribe_url": UNSUBSCRIBE, "preferences_url": PREFERENCES}),
    };
    let r = t.render(Some(choice), &data).unwrap();
    assert!(pyoutreach::tracking::fill_links(&r, None, None).is_err());
    let filled = pyoutreach::tracking::fill_links(&r, Some("https://x.example/u?a=1&b=2"), None).unwrap();
    assert!(filled.body.contains("https://x.example/u?a=1&amp;b=2") && !filled.body.contains(UNSUBSCRIBE));
    assert!(filled.text.unwrap().contains("Stop: https://x.example/u?a=1&b=2"));
}

#[sqlx::test]
async fn adaptive_experiments_send_more_people_the_better_variant(pool: PgPool) {
    pyoutreach::variants::forget();
    let w = World::new(pool);
    let s = admin(&w);
    let mut d = email(json!([text_block("<p>x</p>")]));
    d["experiment"] = json!({"weight": 50, "mode": "adaptive", "explore_percent": 20,
        "variants": [{"name": "B", "weight": 50, "subject": "Other"}]});
    s.create(&new("smart", None, Some(d.clone()))).await.unwrap();
    s.publish("smart", w.tenant).await.unwrap();
    sends(&w, "smart").await;
    *w.fake.profile.lock().unwrap() = json!({"email": "x@example.com"});
    let mut first: BTreeMap<String, String> = BTreeMap::new();
    for i in 0..200 {
        let c = format!("p{i}");
        w.event(&c, "go", json!({})).await;
        w.settle().await;
        first.insert(c.clone(), got(&w, &c).await.1.unwrap());
    }
    let b = first.values().filter(|v| *v == "B").count();
    assert!((70..=130).contains(&b), "warming up keeps the weights: {b}");

    // Read a day later: B is clicked by half its people, A by one in twenty.
    w.later(chrono::Duration::hours(13)).await;
    for (i, (c, v)) in first.iter().enumerate() {
        if (v == "B" && i % 2 == 0) || (v == "A" && i % 20 == 0) {
            let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM outbox_messages WHERE customer_id=$1 LIMIT 1")
                .bind(c)
                .fetch_one(&w.pool)
                .await
                .unwrap();
            w.event(c, "email.clicked", json!({"message_id": id})).await;
        }
    }
    pyoutreach::variants::forget();
    let mut later = 0;
    for i in 0..200 {
        let c = format!("q{i}");
        w.event(&c, "go", json!({})).await;
        w.settle().await;
        later += usize::from(got(&w, &c).await.1.unwrap() == "B");
    }
    // 10% of people still explore A; the rest go to B.
    assert!(later >= 160, "B got {later} of 200");
    // Nobody switches: the first ones keep theirs.
    for c in ["p0", "p1", "p2", "p3"] {
        w.event(c, "go", json!({})).await;
        w.settle().await;
        assert_eq!(got(&w, c).await.1.unwrap(), first[c]);
    }
    let p: analytics::Params = serde_json::from_value(json!({"template": "smart"})).unwrap();
    let r = analytics::run(&w.pool, w.tenant, w.clock.now(), "experiment", &p)
        .await
        .unwrap();
    assert_eq!(r["mode"], "adaptive");
    assert_eq!(r["adaptive"]["phase"], "adaptive", "{r}");
    assert!(r["adaptive"]["arms"][1]["chance_best"].as_f64().unwrap() > 0.99, "{r}");

    // Conversions come too late to steer by.
    d["experiment"]["metric"] = json!("converted");
    assert!(s.create(&new("late", None, Some(d))).await.is_err());
}
