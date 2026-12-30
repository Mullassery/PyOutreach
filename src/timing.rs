//! When a step may go on: after an interval, at a local time or weekday
//! where the customer is, or relative to a date in their data.

use chrono::{DateTime, Datelike, Days, Duration, Months, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    #[default]
    Minutes,
    Hours,
    Days,
    Weeks,
    Months,
}

impl Unit {
    /// `amount` of these after `t`. Months keep the day of the month where
    /// they can, and otherwise end on the month's last day.
    pub fn add(self, t: DateTime<Utc>, amount: i64) -> Option<DateTime<Utc>> {
        let fixed = |seconds: i64| {
            amount
                .checked_mul(seconds)
                .and_then(Duration::try_seconds)
                .and_then(|d| t.checked_add_signed(d))
        };
        match self {
            Unit::Minutes => fixed(60),
            Unit::Hours => fixed(3600),
            Unit::Days => fixed(86_400),
            Unit::Weeks => fixed(7 * 86_400),
            Unit::Months => {
                let n = Months::new(u32::try_from(amount.unsigned_abs()).ok()?);
                if amount >= 0 {
                    t.checked_add_months(n)
                } else {
                    t.checked_sub_months(n)
                }
            }
        }
    }
}

/// How long a step waits. Give `amount` and `unit` (or `seconds`), or
/// `until` a date in the data; then optionally `at` a local time and only
/// on some `weekdays`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Wait {
    #[serde(skip_serializing_if = "is_zero")]
    pub seconds: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub amount: i64,
    pub unit: Unit,
    /// A date or time in the data, such as `event.appointment_at` or
    /// `customer.renewal_date`, instead of an interval from now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// Before (negative) or after `until`, in `unit`s: -3 with days is three
    /// days before.
    #[serde(skip_serializing_if = "is_zero")]
    pub offset: i64,
    /// Then the next time it is this o'clock where the customer is: `09:00`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// And only on these days: `mon` to `sun`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub weekdays: Vec<String>,
    /// For customers whose own time zone (`customer.timezone`) is not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Then move to the hour this customer usually reads, within a while.
    /// See `sendtime`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_time: Option<crate::sendtime::BestTime>,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

pub const MAX_WAIT_DAYS: i64 = 400;

/// When it ends, or why it does not wait at all.
#[derive(Debug, Clone, PartialEq)]
pub enum Ends {
    At(DateTime<Utc>),
    /// No usable date at `until`: the step goes on at once.
    NoDate(String),
}

fn day(s: &str) -> Option<Weekday> {
    Some(match s.trim().to_ascii_lowercase().get(..3)? {
        "mon" => Weekday::Mon,
        "tue" => Weekday::Tue,
        "wed" => Weekday::Wed,
        "thu" => Weekday::Thu,
        "fri" => Weekday::Fri,
        "sat" => Weekday::Sat,
        "sun" => Weekday::Sun,
        _ => return None,
    })
}

fn clock(s: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(s.trim(), "%H:%M").ok()
}

/// `customer.renewal_date` in `{"customer": .., "event": .., "vars": ..}`.
pub fn lookup<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(root, |v, k| match v {
        Value::Array(a) => a.get(k.parse::<usize>().ok()?),
        _ => v.get(k),
    })
}

/// A time as systems send them: RFC 3339, `2027-03-01 10:00:00`, a date
/// (midnight where the customer is), or seconds since 1970.
pub fn parse_time(v: &Value, zone: Tz) -> Option<DateTime<Utc>> {
    if let Some(n) = v.as_i64() {
        // Milliseconds, if it would otherwise be far in the future.
        let s = if n > 100_000_000_000 { n / 1000 } else { n };
        return DateTime::from_timestamp(s, 0);
    }
    let s = v.as_str()?.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    let local = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M"))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .ok()
                .map(|d| d.and_time(NaiveTime::MIN))
        })?;
    earliest(zone, local)
}

/// When the clocks go forward that time may not exist: an hour later does.
fn earliest(zone: Tz, local: NaiveDateTime) -> Option<DateTime<Utc>> {
    zone.from_local_datetime(&local)
        .earliest()
        .or_else(|| zone.from_local_datetime(&(local + Duration::hours(1))).earliest())
        .map(|t| t.with_timezone(&Utc))
}

impl Wait {
    pub fn is_empty(&self) -> bool {
        self.seconds == 0
            && self.amount == 0
            && self.until.is_none()
            && self.at.is_none()
            && self.weekdays.is_empty()
            && self.best_time.is_none()
    }

    /// Whether it reads anything from the customer's profile.
    pub fn needs_profile(&self) -> bool {
        self.at.is_some()
            || self.best_time.is_some()
            || !self.weekdays.is_empty()
            || self.until.as_deref().is_some_and(|u| u.starts_with("customer."))
    }

    pub fn problems(&self) -> Vec<String> {
        let mut out = vec![];
        if let Some(b) = &self.best_time {
            out.extend(b.problems());
            if self.at.is_some() {
                out.push("best_time picks the hour itself: give at or best_time, not both".into());
            }
        }
        if self.seconds < 0 || self.amount < 0 {
            out.push("a wait cannot be negative; to wait until before a date, use until with a negative offset".into());
        }
        if self.until.is_some() && (self.seconds != 0 || self.amount != 0) {
            out.push("wait either an interval or until a date, not both".into());
        }
        if self.until.is_none() && self.offset != 0 {
            out.push("an offset is only for waiting until a date".into());
        }
        if let Some(u) = &self.until {
            let root = u.split('.').next().unwrap_or_default();
            if !["customer", "event", "vars"].contains(&root) || u.split('.').count() < 2 {
                out.push(format!(
                    "'{u}' should name a field such as event.appointment_at or customer.renewal_date"
                ));
            }
        }
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let long = Duration::days(MAX_WAIT_DAYS);
        let interval = Duration::seconds(self.seconds.clamp(0, i64::MAX / 1000))
            + (self.unit.add(now, self.amount.max(0)).map_or(long + long, |t| t - now));
        if interval > long {
            out.push(format!("a wait may be at most {MAX_WAIT_DAYS} days"));
        }
        if let Some(a) = &self.at {
            if clock(a).is_none() {
                out.push(format!("'{a}' is not a time such as 09:00"));
            }
        }
        for d in &self.weekdays {
            if day(d).is_none() {
                out.push(format!("'{d}' is not a day: use mon, tue, wed, thu, fri, sat or sun"));
            }
        }
        if let Some(z) = &self.timezone {
            if z.parse::<Tz>().is_err() {
                out.push(format!("'{z}' is not a time zone such as Europe/Berlin"));
            }
        }
        out
    }

    /// The customer's zone, then the step's, then UTC.
    pub fn zone(&self, root: &Value) -> Tz {
        lookup(root, "customer.timezone")
            .and_then(Value::as_str)
            .and_then(|s| s.trim().parse().ok())
            .or_else(|| self.timezone.as_deref().and_then(|z| z.parse().ok()))
            .unwrap_or(Tz::UTC)
    }

    /// When the wait that starts `now` ends, for the data in `root`.
    pub fn ends(&self, root: &Value, now: DateTime<Utc>) -> Ends {
        let zone = self.zone(root);
        let start = match &self.until {
            Some(path) => {
                let Some(found) = lookup(root, path).filter(|v| !v.is_null()) else {
                    return Ends::NoDate(format!("{path} is empty"));
                };
                let Some(t) = parse_time(found, zone) else {
                    return Ends::NoDate(format!("{path} is not a date or time"));
                };
                match self.unit.add(t, self.offset) {
                    Some(t) => t,
                    None => return Ends::NoDate(format!("{path} is out of range")),
                }
            }
            None => {
                let after = now + Duration::seconds(self.seconds.clamp(0, MAX_WAIT_DAYS * 86_400));
                self.unit
                    .add(after, self.amount.clamp(0, MAX_WAIT_DAYS * 1440))
                    .unwrap_or(after)
            }
        };
        Ends::At(self.align(start, zone).unwrap_or(start))
    }

    /// Like `ends`, then moved to the customer's best hour if the wait asks
    /// for it, with why. `possible` rules out times for reasons of the message's.
    pub fn ends_best(
        &self,
        root: &Value,
        now: DateTime<Utc>,
        hours: &crate::sendtime::Hours,
        possible: impl Fn(DateTime<Utc>) -> bool,
    ) -> (Ends, Value) {
        let planned = self.ends(root, now);
        match (&self.best_time, &planned) {
            (Some(best), Ends::At(t)) => {
                let days: Vec<Weekday> = self.weekdays.iter().filter_map(|d| day(d)).collect();
                let (t, why) = crate::sendtime::pick(best, hours, (*t).max(now), self.zone(root), |l| {
                    (days.is_empty() || days.contains(&l.weekday())) && possible(l.with_timezone(&Utc))
                });
                (Ends::At(t), why)
            }
            _ => (planned, Value::Null),
        }
    }

    /// The first moment from `start` at `at` o'clock on an allowed weekday.
    fn align(&self, start: DateTime<Utc>, zone: Tz) -> Option<DateTime<Utc>> {
        let at = self.at.as_deref().and_then(clock);
        let days: Vec<Weekday> = self.weekdays.iter().filter_map(|d| day(d)).collect();
        if at.is_none() && days.is_empty() {
            return Some(start);
        }
        let local = start.with_timezone(&zone).naive_local();
        for i in 0..15 {
            let date = local.date().checked_add_days(Days::new(i))?;
            if !days.is_empty() && !days.contains(&date.weekday()) {
                continue;
            }
            // Without `at`, an allowed day at the same time of day.
            let time = at.unwrap_or(local.time());
            let t = earliest(zone, date.and_time(time))?;
            if t >= start {
                return Some(t);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }
    fn wait(v: Value) -> Wait {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn intervals_and_local_times() {
        // Friday 2027-03-05 15:30 UTC.
        let now = at("2027-03-05T15:30:00Z");
        let none = json!({});
        assert_eq!(
            wait(json!({"amount": 2, "unit": "hours"})).ends(&none, now),
            Ends::At(at("2027-03-05T17:30:00Z"))
        );
        assert_eq!(
            wait(json!({"amount": 1, "unit": "months"})).ends(&none, at("2027-01-31T08:00:00Z")),
            Ends::At(at("2027-02-28T08:00:00Z"))
        );
        // Next 09:00 in Berlin, which is 08:00 UTC in March.
        let berlin = json!({"customer": {"timezone": "Europe/Berlin"}});
        assert_eq!(
            wait(json!({"at": "09:00"})).ends(&berlin, now),
            Ends::At(at("2027-03-06T08:00:00Z"))
        );
        // A day later, but only on weekdays: Monday.
        let w =
            wait(json!({"amount": 1, "unit": "days", "at": "09:00", "weekdays": ["mon", "tue", "wed", "thu", "fri"]}));
        assert_eq!(w.ends(&berlin, now), Ends::At(at("2027-03-08T08:00:00Z")));
        // Without their zone, the step's.
        let w = wait(json!({"at": "09:00", "timezone": "Asia/Kolkata"}));
        assert_eq!(w.ends(&none, now), Ends::At(at("2027-03-06T03:30:00Z")));
        // Clocks go forward in Berlin at 02:00 on 2027-03-28: 02:30 does not exist.
        let w = wait(json!({"at": "02:30"}));
        assert_eq!(
            w.ends(&berlin, at("2027-03-27T12:00:00Z")),
            Ends::At(at("2027-03-28T01:30:00Z"))
        );
    }

    #[test]
    fn relative_to_a_date_in_the_data() {
        let now = at("2027-03-01T10:00:00Z");
        let root = json!({"event": {"appointment_at": "2027-03-10T14:00:00+01:00", "bad": "soon"},
            "customer": {"renewal_date": "2027-04-01", "timezone": "America/New_York"}});
        let w = wait(json!({"until": "event.appointment_at", "offset": -1, "unit": "days"}));
        assert_eq!(w.ends(&root, now), Ends::At(at("2027-03-09T13:00:00Z")));
        // Seven days before renewal, at 10:00 where they are.
        let w = wait(json!({"until": "customer.renewal_date", "offset": -7, "unit": "days", "at": "10:00"}));
        assert_eq!(w.ends(&root, now), Ends::At(at("2027-03-25T14:00:00Z")));
        assert!(matches!(
            wait(json!({"until": "event.missing"})).ends(&root, now),
            Ends::NoDate(_)
        ));
        assert!(matches!(
            wait(json!({"until": "event.bad"})).ends(&root, now),
            Ends::NoDate(_)
        ));
        assert_eq!(
            parse_time(&json!(1_800_000_000_000i64), Tz::UTC),
            DateTime::from_timestamp(1_800_000_000, 0)
        );
    }

    #[test]
    fn mistakes_are_named() {
        assert!(wait(json!({"amount": 2, "unit": "days"})).problems().is_empty());
        assert!(!wait(json!({"amount": -1})).problems().is_empty());
        assert!(!wait(json!({"amount": 500, "unit": "days"})).problems().is_empty());
        assert!(!wait(json!({"at": "9am"})).problems().is_empty());
        assert!(!wait(json!({"weekdays": ["someday"]})).problems().is_empty());
        assert!(!wait(json!({"until": "appointment"})).problems().is_empty());
        assert!(!wait(json!({"until": "event.x", "amount": 1})).problems().is_empty());
        assert!(serde_json::from_value::<Wait>(json!({"amout": 1})).is_err());
    }
}
