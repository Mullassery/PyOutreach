#![allow(dead_code)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use pyoutreach::channels::meta::MetaCloudProvider;
use pyoutreach::channels::WhatsApp;
use pyoutreach::clock::Clock;
use pyoutreach::executions::{inspect, Inspection};
use pyoutreach::graph::Graph;
use pyoutreach::intake::{AudienceChange, AudienceOutcome, Entry, Event, Intake, Receipt};
use pyoutreach::journeys::Journeys;
use pyoutreach::outbox::{ChannelSender, ConsentSource, Decision, Message, Outbox, SendError};
use pyoutreach::runner::{ProfileSource, Runner, Scope};
use pyoutreach::templates::{self, NewTemplate};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

/// Stand-in for PyCustomerHub and the message transport.
#[derive(Default)]
pub struct Fake {
    pub profile: Mutex<Value>,
    pub hub_down: AtomicBool,
    pub denied: AtomicBool,
    pub no_hub: AtomicBool,
    pub dedup: AtomicBool,
    pub delay_ms: std::sync::atomic::AtomicU64,
    pub fail_with: Mutex<Option<fn() -> SendError>>,
    pub sent: Mutex<Vec<(Uuid, String, String)>>,
}

#[async_trait]
impl ProfileSource for Fake {
    async fn profile(&self, _: Uuid, _: &str) -> anyhow::Result<Value> {
        anyhow::ensure!(!self.hub_down.load(Ordering::SeqCst), "hub is down");
        Ok(self.profile.lock().unwrap().clone())
    }
}
#[async_trait]
impl ConsentSource for Fake {
    async fn decide(&self, _: Uuid, _: &str, _: &str, purpose: &str) -> anyhow::Result<Option<Decision>> {
        anyhow::ensure!(!self.hub_down.load(Ordering::SeqCst), "hub is down");
        if self.no_hub.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let allowed = purpose == "transactional" || !self.denied.load(Ordering::SeqCst);
        Ok(Some(Decision {
            allowed,
            reasons: json!([{"kind": "consent_missing", "purpose": "email"}]),
        }))
    }
}
#[async_trait]
impl ChannelSender for Fake {
    async fn send(&self, m: &Message) -> Result<Option<String>, SendError> {
        tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms.load(Ordering::SeqCst))).await;
        if let Some(f) = *self.fail_with.lock().unwrap() {
            return Err(f());
        }
        self.sent
            .lock()
            .unwrap()
            .push((m.id, m.customer_id.clone(), format!("{}:{}", m.channel, m.template)));
        Ok(Some("ref".into()))
    }
    async fn deduplicates(&self, _: Uuid, _: &str) -> pyoutreach::Result<bool> {
        Ok(self.dedup.load(Ordering::SeqCst))
    }
}

#[derive(Clone)]
pub struct World {
    pub pool: PgPool,
    pub clock: Clock,
    pub fake: Arc<Fake>,
    pub tenant: Uuid,
}

impl World {
    /// `pool` is the one `#[sqlx::test]` gives; only its database is used.
    ///
    /// sqlx 0.8 lends every test pool connections from one pool of 20 per
    /// test binary, and gets some back only when nothing of the test is
    /// still using them. Work cut off when a test ends (an HTTP server, a
    /// worker task) can keep them, and after a few such tests the next one
    /// cannot even create its database (`PoolTimedOut` in CI). A pool of the
    /// test's own borrows nothing. It closes when the test drops its last
    /// clone, so sqlx can still drop the database.
    pub fn new(pool: PgPool) -> Self {
        let own = PgPoolOptions::new()
            .max_connections(10)
            .connect_lazy_with((*pool.connect_options()).clone());
        World {
            pool: own,
            clock: Clock::default(),
            fake: Arc::default(),
            tenant: Uuid::new_v4(),
        }
    }
    pub fn intake(&self) -> Intake {
        Intake {
            pool: self.pool.clone(),
            clock: self.clock.clone(),
            tag_salt: None,
        }
    }
    /// Talks to `meta`, or to nobody.
    pub fn whatsapp(&self, meta: Option<String>) -> WhatsApp {
        let mut provider = MetaCloudProvider::default();
        provider.api_base = Some(meta.unwrap_or_else(|| "http://127.0.0.1:9".into()));
        WhatsApp {
            intake: self.intake(),
            provider: Arc::new(provider),
            hub: None,
            assistant_url: None,
            connect: Default::default(),
        }
    }
    pub fn runner(&self) -> Runner {
        Runner {
            pool: self.pool.clone(),
            clock: self.clock.clone(),
            profiles: self.fake.clone(),
            scope: Scope::Live,
        }
    }
    pub fn outbox(&self) -> Outbox {
        Outbox {
            pool: self.pool.clone(),
            clock: self.clock.clone(),
            profiles: self.fake.clone(),
            consent: self.fake.clone(),
            sender: self.fake.clone(),
            scope: Scope::Live,
        }
    }
    pub fn journeys(&self) -> Journeys<'_> {
        Journeys {
            pool: &self.pool,
            tenant: self.tenant,
            actor: "test",
            now: self.clock.now(),
        }
    }
    pub async fn publish(&self, name: &str, graph: Value) -> Uuid {
        self.templates_for(self.tenant, &graph).await;
        let id = self.journeys().create(name, &graph).await.unwrap().id;
        self.journeys().publish(id).await.unwrap();
        id
    }
    /// A plain template for every one the graph mentions.
    pub async fn templates_for(&self, tenant: Uuid, graph: &Value) {
        let graph = Graph::parse_and_validate(graph).unwrap();
        for (key, uses) in graph.templates() {
            let t = NewTemplate {
                channel: uses[0].1,
                subject: Some("s".into()),
                body: "b".into(),
                text: None,
                link: None,
            };
            templates::save(&self.pool, tenant, key, &t, "test", self.clock.now())
                .await
                .unwrap();
        }
    }
    pub async fn event(&self, customer: &str, kind: &str, data: Value) -> Receipt {
        self.event_as(Uuid::new_v4(), customer, kind, data).await
    }
    /// An event that happened at `occurred_at`, arriving now.
    pub async fn event_at(&self, customer: &str, kind: &str, data: Value, occurred_at: DateTime<Utc>) -> Receipt {
        let e = Event {
            event_id: Uuid::new_v4(),
            event_type: kind.into(),
            customer_id: customer.into(),
            occurred_at,
            data,
            batch_id: None,
        };
        self.intake().event(self.tenant, e).await.unwrap()
    }
    pub async fn event_as(&self, id: Uuid, customer: &str, kind: &str, data: Value) -> Receipt {
        let e = Event {
            event_id: id,
            event_type: kind.into(),
            customer_id: customer.into(),
            occurred_at: self.clock.now(),
            data,
            batch_id: None,
        };
        self.intake().event(self.tenant, e).await.unwrap()
    }
    pub async fn audience(&self, customer: &str, entered: bool, at_offset: i64) -> AudienceOutcome {
        let c = AudienceChange {
            audience_id: "aud".into(),
            customer_id: customer.into(),
            entered,
            occurred_at: chrono::DateTime::UNIX_EPOCH + Duration::seconds(1_800_000_000 + at_offset),
            seed: false,
            batch_id: None,
        };
        self.intake().audience_change(self.tenant, c).await.unwrap()
    }
    /// Runs journeys and deliveries until nothing is due.
    pub async fn settle(&self) {
        // Bounded, so work that never settles fails with what is stuck
        // instead of hanging the run.
        for _ in 0..2_000 {
            let n = self.runner().run_due(50).await.unwrap() + self.outbox().deliver_due(50).await.unwrap();
            if n == 0 {
                return;
            }
        }
        let stuck: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "(SELECT 'execution', status, current_node, last_error FROM executions WHERE tenant_id=$1 AND wake_at <= $2 LIMIT 10)
             UNION ALL (SELECT 'message', status, node_id, detail::text FROM outbox_messages
                WHERE tenant_id=$1 AND status IN ('queued','sending') AND next_attempt_at <= $2 LIMIT 10)",
        )
        .bind(self.tenant)
        .bind(self.clock.now())
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        panic!("work never settled: {stuck:?}");
    }
    pub async fn later(&self, by: Duration) {
        self.clock.advance(by);
        self.settle().await;
    }
    pub async fn look(&self, id: Uuid) -> Inspection {
        inspect(&self.pool, self.tenant, id).await.unwrap()
    }
    pub fn sent(&self) -> Vec<String> {
        self.fake.sent.lock().unwrap().iter().map(|s| s.2.clone()).collect()
    }
}

pub fn entered(r: &Receipt) -> Uuid {
    match &r.entries[..] {
        [Entry::Entered { execution_id, .. }] => *execution_id,
        other => panic!("expected one entry, got {other:?}"),
    }
}

/// Steps as `node:phase`.
pub fn path(i: &Inspection) -> Vec<String> {
    i.steps
        .iter()
        .filter(|s| s.phase == "done")
        .map(|s| s.node_id.clone())
        .collect()
}

pub fn on(event: &str, entry: &str, nodes: Value) -> Value {
    json!({"trigger": {"kind": "event", "event_type": event}, "entry": entry, "nodes": nodes})
}
pub fn msg(id: &str, channel: &str, next: &str) -> Value {
    json!({"id": id, "kind": "message", "channel": channel, "template": id, "next": next})
}
pub fn end() -> Value {
    json!({"id": "end", "kind": "end"})
}

/// Sets `PYOUTREACH_SECRET_<name>` and assigns it to the tenant. The tests of
/// a file share one environment, so assignments are added, never replaced.
#[allow(dead_code)]
pub fn give_secret(tenant: uuid::Uuid, name: &str, value: &str) {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let raw = std::env::var("PYOUTREACH_TENANT_SECRETS").unwrap_or_else(|_| "{}".into());
    let mut all: std::collections::BTreeMap<String, Vec<String>> = serde_json::from_str(&raw).unwrap();
    all.entry(tenant.to_string()).or_default().push(name.into());
    std::env::set_var(format!("PYOUTREACH_SECRET_{name}"), value);
    std::env::set_var("PYOUTREACH_TENANT_SECRETS", serde_json::to_string(&all).unwrap());
}
