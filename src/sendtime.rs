//! Intelligent delivery timing: send when this customer usually reads.
//!
//! A wait with `best_time` first works out its planned time as usual, then
//! moves it to the hour, within `within_hours` after that, at which the
//! customer has opened, clicked and answered our messages most. Few customers have
//! enough history of their own, so their hours are blended with everyone's:
//! each of their own engagements counts as one, and everyone's pattern as
//! `PRIOR` engagements spread over the day. With no history at all, the
//! planned time stays.
//!
//! Weekdays and weekends are learned apart: someone who reads at 8 on
//! weekdays may read at 11 on Sundays. A kind of day with little data leans
//! on the every-day pattern. `days` limits the pick to weekdays or weekends.
//!
//! `goal` says what the message is for: with `reply`, the hours somebody
//! answers at count four times what those they only read at do. What happened
//! on another channel than the message's counts half.
//!
//! Opens and clicks of email within two minutes of sending, or marked by the
//! provider as machine opens (`machine_open`, `is_machine_open`), are left
//! out: mail scanners open and click everything as it arrives, which would
//! only teach us when we send. A chat is often read within a minute by a
//! person, so there that counts. A customer who restricted analytics or profiling is not
//! in the `analytics` view, so gets everyone's pattern.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration as Elapsed, Instant};

use chrono::{DateTime, Datelike, Duration, Timelike, Utc, Weekday};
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
    /// Which days it may pick: any, only weekdays (Monday to Friday) or only
    /// the weekend, where the customer is.
    #[serde(default, skip_serializing_if = "Days::is_any")]
    pub days: Days,
    /// What the message is for.
    #[serde(default, skip_serializing_if = "Goal::is_any")]
    pub goal: Goal,
}
fn day() -> u32 {
    24
}

impl Default for BestTime {
    fn default() -> Self {
        BestTime {
            within_hours: day(),
            avoid_hours: vec![],
            days: Days::Any,
            goal: Goal::Any,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Goal {
    #[default]
    Any,
    Read,
    Click,
    Reply,
}
impl Goal {
    fn is_any(&self) -> bool {
        *self == Goal::Any
    }
    /// What an open, a click and a reply count.
    fn weights(self) -> [f64; 3] {
        match self {
            // The surer a sign of a person, the more.
            Goal::Any => [1.0, 2.0, 2.0],
            Goal::Read => [4.0, 1.0, 1.0],
            Goal::Click => [1.0, 4.0, 1.0],
            Goal::Reply => [1.0, 1.0, 4.0],
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Days {
    #[default]
    Any,
    Weekdays,
    Weekends,
}
impl Days {
    fn is_any(&self) -> bool {
        *self == Days::Any
    }
    /// Whether this local day may be picked.
    pub fn allows(&self, day: Weekday) -> bool {
        match self {
            Days::Any => true,
            Days::Weekdays => !is_weekend(day),
            Days::Weekends => is_weekend(day),
        }
    }
}

/// Saturday and Sunday.
pub fn is_weekend(day: Weekday) -> bool {
    matches!(day, Weekday::Sat | Weekday::Sun)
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

/// Weekday is 0, weekend 1.
pub const KINDS: [&str; 2] = ["weekday", "weekend"];

/// Engagements by kind of day and local hour: the customer's own, and
/// everyone's. `own` and `everyone` are both kinds added up.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Hours {
    pub own: Vec<f64>,
    pub everyone: Vec<f64>,
    /// `[weekday, weekend]`, 24 hours each.
    pub own_by_day: [Vec<f64>; 2],
    pub everyone_by_day: [Vec<f64>; 2],
}

fn total(v: &[f64]) -> f64 {
    v.iter().sum()
}
fn at(v: &[f64], h: usize) -> f64 {
    v.get(h).copied().unwrap_or(0.0)
}

/// How much everyone's every-day pattern weighs against everyone's pattern
/// for one kind of day, in engagements: a kind of day with little data
/// looks like every day.
const DAY_PRIOR: f64 = 24.0;
/// What one of the customer's engagements on the other kind of day counts
/// for: their habits carry over, but less.
const OTHER_DAY: f64 = 0.5;

impl Hours {
    /// The same hours on every kind of day.
    pub fn new(own: [f64; 24], everyone: [f64; 24]) -> Self {
        let half = |v: [f64; 24]| v.map(|n| n / 2.0);
        Hours::by_day([half(own), half(own)], [half(everyone), half(everyone)])
    }
    pub fn by_day(own: [[f64; 24]; 2], everyone: [[f64; 24]; 2]) -> Self {
        let sum = |v: [[f64; 24]; 2]| (0..24).map(|h| v[0][h] + v[1][h]).collect::<Vec<_>>();
        Hours {
            own: sum(own),
            everyone: sum(everyone),
            own_by_day: [own[0].to_vec(), own[1].to_vec()],
            everyone_by_day: [everyone[0].to_vec(), everyone[1].to_vec()],
        }
    }
    fn own_n(&self) -> f64 {
        total(&self.own)
    }
    fn everyone_n(&self) -> f64 {
        total(&self.everyone)
    }
    /// Everyone's pattern, smoothed so an hour nobody used yet is not ruled out.
    fn everyone_prior(&self) -> Vec<f64> {
        let all = self.everyone_n();
        self.everyone.iter().map(|n| (n + 0.5) / (all + 12.0)).collect()
    }
    /// The estimated share of this customer's engagement in each hour, any day.
    pub fn shares(&self) -> Vec<f64> {
        let (own, all) = (self.own_n(), self.everyone_n());
        if own + all == 0.0 {
            return vec![1.0 / 24.0; 24];
        }
        let prior = self.everyone_prior();
        (0..24)
            .map(|h| (at(&self.own, h) + PRIOR * prior[h]) / (own + PRIOR))
            .collect()
    }
    /// The same for one kind of day (0 weekday, 1 weekend). A kind of day
    /// with little of the customer's own data leans first on their own
    /// every-day habits, then on everyone's pattern for that kind, which in
    /// turn leans on everyone's every-day pattern. Their engagements on the
    /// other kind of day also count half directly. So a customer's own hour
    /// is never outweighed by an hour borrowed from other people's habits
    /// just because it falls on a kind of day they have less data for.
    pub fn shares_on(&self, kind: usize) -> Vec<f64> {
        if self.own_n() + self.everyone_n() == 0.0 {
            return vec![1.0 / 24.0; 24];
        }
        let every_day = self.everyone_prior();
        let theirs = &self.everyone_by_day[kind];
        let n = total(theirs);
        // Smoothed like the every-day pattern, so data from one kind of day
        // alone gives the same answer as every day.
        let prior: Vec<f64> = (0..24)
            .map(|h| (at(theirs, h) + 0.5 + DAY_PRIOR * every_day[h]) / (n + 12.0 + DAY_PRIOR))
            .collect();
        // The customer's every-day habits, filled in from everyone's pattern
        // for this kind of day.
        let own_n = self.own_n();
        let habits: Vec<f64> = (0..24)
            .map(|h| (at(&self.own, h) + PRIOR * prior[h]) / (own_n + PRIOR))
            .collect();
        let (mine, other) = (&self.own_by_day[kind], &self.own_by_day[1 - kind]);
        let weight = total(mine) + OTHER_DAY * total(other) + PRIOR;
        (0..24)
            .map(|h| (at(mine, h) + OTHER_DAY * at(other, h) + PRIOR * habits[h]) / weight)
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
/// where the customer is, and why. Weekdays and weekends are judged by their
/// own patterns. `allowed` says which days the wait itself allows.
pub fn pick(
    best: &BestTime,
    hours: &Hours,
    planned: DateTime<Utc>,
    zone: Tz,
    allowed: impl Fn(DateTime<Tz>) -> bool,
) -> (DateTime<Utc>, Value) {
    let basis = hours.basis();
    let why = |chosen: DateTime<Utc>, share: Option<f64>| {
        let day = chosen.with_timezone(&zone).weekday();
        json!({"best_time": {
            "planned": planned, "chosen": chosen, "zone": zone.name(), "basis": basis,
            "day": KINDS[is_weekend(day) as usize], "days": best.days, "goal": best.goal,
            "own_engagements": hours.own_n(), "everyone_engagements": hours.everyone_n(),
            "share_of_engagement": share,
        }})
    };
    let usable = |l: DateTime<Tz>| !best.avoid_hours.contains(&l.hour()) && best.days.allows(l.weekday()) && allowed(l);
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
    // `days` wins over the window: with no allowed hour in it, look at the
    // day from the first allowed hour after it, within a week.
    if !candidates.iter().any(|c| usable(c.with_timezone(&zone))) {
        let mut t = end;
        let limit = planned + Duration::days(8);
        while t <= limit && !usable(t.with_timezone(&zone)) {
            t += Duration::hours(1);
        }
        candidates = (0..24)
            .map(|h| t + Duration::hours(h))
            .filter(|c| *c <= limit)
            .collect();
    }
    if basis == "none" {
        // Nothing learned: the plan stays, unless the days rule it out.
        let t = candidates
            .into_iter()
            .find(|c| usable(c.with_timezone(&zone)))
            .unwrap_or(planned);
        return (t, why(t, None));
    }
    let shares = [hours.shares_on(0), hours.shares_on(1)];
    let mut chosen: Option<(DateTime<Utc>, f64)> = None;
    for c in candidates {
        let l = c.with_timezone(&zone);
        if !usable(l) {
            continue;
        }
        let s = shares[is_weekend(l.weekday()) as usize][l.hour() as usize];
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

type Key = (Uuid, String, Option<String>, Goal);
type ByDay = [[f64; 24]; 2];
/// Everyone's hours per tenant and zone, and when they were worked out.
type Patterns = HashMap<Key, (Instant, ByDay)>;
static EVERYONE: Mutex<Option<Patterns>> = Mutex::new(None);

/// Rows of (weekend 0 or 1, hour, engagements).
fn add(rows: Vec<(f64, f64, f64)>) -> ByDay {
    let mut out = [[0.0; 24]; 2];
    for (weekend, h, n) in rows {
        if (0.0..24.0).contains(&h) {
            out[(weekend >= 0.5) as usize][h as usize] += n;
        }
    }
    out
}

/// One customer's engagement by kind of day and local hour, with everyone's.
///
/// `channel` is the one the message goes by, if that is known.
pub async fn hours(
    pool: &PgPool,
    tenant: Uuid,
    customer: &str,
    zone: Tz,
    channel: Option<&str>,
    goal: Goal,
    now: DateTime<Utc>,
) -> Result<Hours> {
    let since = now - Duration::days(LOOKBACK_DAYS);
    let count = |whose: Option<String>| async move {
        let [opened, clicked, replied] = goal.weights();
        let rows = sqlx::query_as(QUERY)
            .bind(tenant)
            .bind(whose)
            .bind(zone.name())
            .bind(since)
            .bind(SCANNER_SECONDS as f64)
            .bind(channel)
            .bind(opened)
            .bind(clicked)
            .bind(replied)
            .fetch_all(pool)
            .await?;
        Ok::<_, crate::Error>(add(rows))
    };
    let own = count(Some(customer.to_string())).await?;
    let key = (tenant, zone.name().to_string(), channel.map(String::from), goal);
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
            let h = count(None).await?;
            EVERYONE
                .lock()
                .expect("not poisoned")
                .get_or_insert_with(HashMap::new)
                .insert(key, (Instant::now(), h));
            h
        }
    };
    Ok(Hours::by_day(own, everyone))
}

/// Of one customer, or of everyone. Weekend is Saturday and Sunday where the
/// customer is.
const QUERY: &str = "SELECT (extract(isodow FROM e.occurred_at AT TIME ZONE $3) >= 6)::int::float8,
        extract(hour FROM e.occurred_at AT TIME ZONE $3)::float8,
        sum(CASE e.event_name WHEN 'message.opened' THEN $7 WHEN 'message.clicked' THEN $8 ELSE $9 END
            * CASE WHEN $6::text IS NULL OR COALESCE(e.channel, $6) = $6 THEN 1 ELSE 0.5 END)::float8
    FROM analytics e
    WHERE e.tenant_id=$1 AND ($2::text IS NULL OR e.customer_id=$2) AND e.origin='pyoutreach' AND e.occurred_at >= $4
      AND e.event_name IN ('message.opened','message.clicked','message.replied')
      AND COALESCE(e.properties->>'machine_open', e.properties->>'is_machine_open', 'false') <> 'true'
      AND NOT (COALESCE(e.channel, 'email')='email' AND e.event_name <> 'message.replied'
        AND EXISTS (SELECT 1 FROM analytics s WHERE s.tenant_id=e.tenant_id AND s.person=e.person
          AND s.event_name='message.sent' AND s.message_id=e.message_id
          AND extract(epoch FROM e.occurred_at - s.occurred_at) < $5))
    GROUP BY 1, 2";

/// Forgets everyone's patterns, for tests that change history.
pub fn forget() {
    *EVERYONE.lock().expect("not poisoned") = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }
    /// Reads at 8 on weekdays and 11 at the weekend.
    fn dee() -> Hours {
        let mut own = [[0.0; 24]; 2];
        own[0][8] = 20.0;
        own[1][11] = 20.0;
        Hours::by_day(own, own)
    }

    #[test]
    fn each_kind_of_day_has_its_own_best_hour() {
        let h = dee();
        let weekday = h.shares_on(0);
        let weekend = h.shares_on(1);
        assert!(weekday[8] > weekday[11] && weekend[11] > weekend[8]);
        // The every-day pattern has both.
        let all = h.shares();
        assert!((all[8] - all[11]).abs() < 1e-9);
    }

    #[test]
    fn little_data_on_a_kind_of_day_leans_on_every_day() {
        let mut own = [[0.0; 24]; 2];
        own[0][9] = 12.0;
        let h = Hours::by_day(own, own);
        // Nothing at weekends yet: weekday habits carry over.
        let weekend = h.shares_on(1);
        let top = (0..24).max_by(|a, b| weekend[*a].total_cmp(&weekend[*b])).unwrap();
        assert_eq!(top, 9);
    }

    #[test]
    fn a_customers_own_hour_beats_one_borrowed_across_the_week() {
        // Bob reads at 17 on Sundays. Everyone else's engagement is Ann's,
        // at midnight on weekdays.
        let mut own = [[0.0; 24]; 2];
        own[1][17] = 2.0;
        let mut everyone = [[0.0; 24]; 2];
        everyone[0][0] = 7.0;
        everyone[1][17] = 2.0;
        let h = Hours::by_day(own, everyone);
        let (weekday, weekend) = (h.shares_on(0), h.shares_on(1));
        assert!(weekend[17] > weekday[0], "{} vs {}", weekend[17], weekday[0]);
        // His weekdays lean on his own habit too.
        assert!(weekday[17] > weekday[0]);
        // Sunday 14:30, with a day to move: Sunday 17:00, not Monday 00:00.
        let best = BestTime {
            within_hours: 24,
            ..Default::default()
        };
        let sunday = utc("2030-01-06T14:30:00Z");
        let (t, _) = pick(&best, &h, sunday, chrono_tz::UTC, |_| true);
        assert_eq!(t, utc("2030-01-06T17:00:00Z"));
        // Someone with no history of their own still gets everyone's.
        let cara = Hours::by_day([[0.0; 24]; 2], everyone);
        let (t, _) = pick(&best, &cara, sunday, chrono_tz::UTC, |_| true);
        assert_eq!(t, utc("2030-01-07T00:00:00Z"));
    }

    #[test]
    fn days_choose_weekdays_or_weekends_even_past_the_window() {
        let h = dee();
        let zone = chrono_tz::UTC;
        // Friday 2030-01-04, 20:00.
        let friday = utc("2030-01-04T20:00:00Z");
        let pick_with = |days: Days, within: u32, planned: DateTime<Utc>| {
            let best = BestTime {
                within_hours: within,
                days,
                ..Default::default()
            };
            pick(&best, &h, planned, zone, |_| true).0
        };
        assert_eq!(pick_with(Days::Any, 72, friday), utc("2030-01-05T11:00:00Z"));
        assert_eq!(pick_with(Days::Weekdays, 72, friday), utc("2030-01-07T08:00:00Z"));
        // A Monday plan with only 24 hours to move, weekends only: the
        // following Saturday, at its best hour.
        let monday = utc("2030-01-07T07:00:00Z");
        assert_eq!(pick_with(Days::Weekends, 24, monday), utc("2030-01-12T11:00:00Z"));
        // Nothing learned: the first allowed hour.
        let none = Hours::default();
        let best = BestTime {
            days: Days::Weekends,
            ..Default::default()
        };
        let (t, _) = pick(&best, &none, monday, zone, |_| true);
        assert_eq!(
            t,
            zone.with_ymd_and_hms(2030, 1, 12, 0, 0, 0).unwrap().with_timezone(&Utc)
        );
    }
}
