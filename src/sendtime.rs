//! Intelligent delivery timing: send when this customer usually reads.
//!
//! A wait with `best_time` first works out its planned time as usual, then
//! moves it to the hour, within `within_hours` after that, at which the
//! customer has opened and clicked our messages most. Few customers have
//! enough history of their own, so their hours are blended with everyone's:
//! each of their own engagements counts as one, and everyone's pattern as
//! `PRIOR` engagements spread over the day. With no history at all, the
//! planned time stays.
//!
//! Opens and clicks within two minutes of sending are left out: mail
//! scanners open and click everything as it arrives, which would only teach
//! us when we send. A customer who restricted analytics or profiling is not
//! in the `analytics` view, so gets everyone's pattern.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration as Elapsed, Instant};

use chrono::{DateTime, Duration, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::Result;

/// How much everyone's pattern weighs, in engagements.
pub const PRIOR: f64 = 8.0;
/// History considered.
pub const LOOKBACK_DAYS: i64 = 180;
/// Engagements this soon after sending are machines, not people.
pub const SCANNER_SECONDS: i64 = 120;
/// Everyone's pattern is worked out at most this often per time zone.
const EVERYONE_TTL: Elapsed = Elapsed::from_secs(3600);

/// `"best_time": {"within_hours": 24}` on a wait.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BestTime {
    /// How far past the planned time it may move: 1 to 168 hours.
    #[serde(default = "day")]
    pub within_hours: u32,
    /// Hours it never picks, where the customer is: `[22, 23, 0, 1, 2, 3, 4, 5, 6]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub avoid_hours: Vec<u32>,
}
fn day() -> u32 {
    24
}

impl BestTime {
    pub fn problems(&self) -> Vec<String> {
        let mut out = vec![];
        if !(1..=168).contains(&self.within_hours) {
            out.push("best_time.within_hours must be 1 to 168".into());
        }
        if self.avoid_hours.iter().any(|h| *h > 23) {
            out.push("best_time.avoid_hours are hours of the day, 0 to 23".into());
        }
        if self.avoid_hours.len() >= 24 {
            out.push("best_time.avoid_hours leaves no hour to send".into());
        }
        out
    }
}

/// Engagements by local hour of the day: the customer's own, and everyone's.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Hours {
    pub own: Vec<f64>,
    pub everyone: Vec<f64>,
}

impl Hours {
    pub fn new(own: [f64; 24], everyone: [f64; 24]) -> Self {
        Hours {
            own: own.to_vec(),
            everyone: everyone.to_vec(),
        }
    }
    fn own_n(&self) -> f64 {
        self.own.iter().sum()
    }
    fn everyone_n(&self) -> f64 {
        self.everyone.iter().sum()
    }
    /// The estimated share of this customer's engagement in each hour.
    pub fn shares(&self) -> Vec<f64> {
        let (own, all) = (self.own_n(), self.everyone_n());
        if own + all == 0.0 {
            return vec![1.0 / 24.0; 24];
        }
        // Everyone's pattern, itself smoothed so an hour nobody used yet is
        // not ruled out.
        let prior: Vec<f64> = self.everyone.iter().map(|n| (n + 0.5) / (all + 12.0)).collect();
        (0..24)
            .map(|h| (self.own.get(h).copied().unwrap_or(0.0) + PRIOR * prior[h]) / (own + PRIOR))
            .collect()
    }
    /// Where the pattern comes from, for the step's history.
    pub fn basis(&self) -> &'static str {
        match (self.own_n() > 0.0, self.everyone_n() > 0.0) {
            (true, _) => "own",
            (false, true) => "everyone",
            (false, false) => "none",
        }
    }
}

/// The best time from `planned` to `planned + within_hours`, on the hour
/// where the customer is, and why. `allowed` says which days may be used.
pub fn pick(
    best: &BestTime,
    hours: &Hours,
    planned: DateTime<Utc>,
    zone: Tz,
    allowed: impl Fn(DateTime<Tz>) -> bool,
) -> (DateTime<Utc>, Value) {
    let basis = hours.basis();
    let why = |chosen: DateTime<Utc>, share: Option<f64>| {
        json!({"best_time": {
            "planned": planned, "chosen": chosen, "zone": zone.name(), "basis": basis,
            "own_engagements": hours.own_n(), "everyone_engagements": hours.everyone_n(),
            "share_of_engagement": share,
        }})
    };
    if basis == "none" {
        return (planned, why(planned, None));
    }
    let shares = hours.shares();
    let end = planned + Duration::hours(best.within_hours as i64);
    // The planned time itself, then each whole hour after it.
    let local = planned.with_timezone(&zone);
    let first_hour = local
        .with_minute(0)
        .and_then(|t| t.with_second(0))
        .and_then(|t| t.with_nanosecond(0))
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or(planned);
    let mut candidates = vec![planned];
    let mut t = first_hour + Duration::hours(1);
    while t <= end {
        candidates.push(t);
        t += Duration::hours(1);
    }
    let mut chosen: Option<(DateTime<Utc>, f64)> = None;
    for c in candidates {
        let l = c.with_timezone(&zone);
        if best.avoid_hours.contains(&l.hour()) || !allowed(l) {
            continue;
        }
        let s = shares[l.hour() as usize];
        // Earliest wins a tie, so nobody waits for nothing.
        if chosen.is_none_or(|(_, best)| s > best + 1e-12) {
            chosen = Some((c, s));
        }
    }
    match chosen {
        Some((t, s)) => (t, why(t, Some(s))),
        None => (planned, why(planned, None)),
    }
}

type Key = (Uuid, String);
/// Everyone's hours per tenant and zone, and when they were worked out.
type Patterns = HashMap<Key, (Instant, [f64; 24])>;
static EVERYONE: Mutex<Option<Patterns>> = Mutex::new(None);

fn add(rows: Vec<(f64, f64)>) -> [f64; 24] {
    let mut out = [0.0; 24];
    for (h, n) in rows {
        if (0.0..24.0).contains(&h) {
            out[h as usize] += n;
        }
    }
    out
}

/// One customer's engagement by local hour, with everyone's.
pub async fn hours(pool: &PgPool, tenant: Uuid, customer: &str, zone: Tz, now: DateTime<Utc>) -> Result<Hours> {
    let since = now - Duration::days(LOOKBACK_DAYS);
    let own = add(sqlx::query_as(QUERY_ONE)
        .bind(tenant)
        .bind(customer)
        .bind(zone.name())
        .bind(since)
        .bind(SCANNER_SECONDS as f64)
        .fetch_all(pool)
        .await?);
    let key = (tenant, zone.name().to_string());
    let cached = {
        let g = EVERYONE.lock().expect("not poisoned");
        g.as_ref()
            .and_then(|m| m.get(&key))
            .filter(|(at, _)| at.elapsed() < EVERYONE_TTL)
            .map(|(_, h)| *h)
    };
    let everyone = match cached {
        Some(h) => h,
        None => {
            let h = add(sqlx::query_as(QUERY_ALL)
                .bind(tenant)
                .bind(zone.name())
                .bind(since)
                .bind(SCANNER_SECONDS as f64)
                .fetch_all(pool)
                .await?);
            EVERYONE
                .lock()
                .expect("not poisoned")
                .get_or_insert_with(HashMap::new)
                .insert(key, (Instant::now(), h));
            h
        }
    };
    Ok(Hours::new(own, everyone))
}

/// Opens count once, clicks twice: a click is surer.
const QUERY_ONE: &str = "SELECT extract(hour FROM e.occurred_at AT TIME ZONE $3)::float8,
        sum(CASE WHEN e.event_name='message.clicked' THEN 2 ELSE 1 END)::float8
    FROM analytics e
    WHERE e.tenant_id=$1 AND e.customer_id=$2 AND e.origin='pyoutreach' AND e.occurred_at >= $4
      AND e.event_name IN ('message.opened','message.clicked')
      AND NOT EXISTS (SELECT 1 FROM analytics s WHERE s.tenant_id=e.tenant_id AND s.person=e.person
          AND s.event_name='message.sent' AND s.message_id=e.message_id
          AND extract(epoch FROM e.occurred_at - s.occurred_at) < $5)
    GROUP BY 1";

const QUERY_ALL: &str = "SELECT extract(hour FROM e.occurred_at AT TIME ZONE $2)::float8,
        sum(CASE WHEN e.event_name='message.clicked' THEN 2 ELSE 1 END)::float8
    FROM analytics e
    WHERE e.tenant_id=$1 AND e.origin='pyoutreach' AND e.occurred_at >= $3
      AND e.event_name IN ('message.opened','message.clicked')
      AND NOT EXISTS (SELECT 1 FROM analytics s WHERE s.tenant_id=e.tenant_id AND s.person=e.person
          AND s.event_name='message.sent' AND s.message_id=e.message_id
          AND extract(epoch FROM e.occurred_at - s.occurred_at) < $4)
    GROUP BY 1";

/// Forgets everyone's patterns, for tests that change history.
pub fn forget() {
    *EVERYONE.lock().expect("not poisoned") = None;
}
