//! Quiet hours: marketing waits until morning where the customer is.

use chrono::{DateTime, Days, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuietHours {
    /// `21:00`. May be later than `end`, meaning overnight.
    pub start: String,
    pub end: String,
    /// For customers whose own time zone is not known, such as `Europe/Berlin`.
    #[serde(default = "utc")]
    pub timezone: String,
    /// Where the customer's time zone is in their profile.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timezone_path: Vec<String>,
}

fn utc() -> String {
    "UTC".into()
}

fn time(s: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(s, "%H:%M").ok()
}

impl QuietHours {
    pub fn check(&self) -> Result<(), String> {
        match (time(&self.start), time(&self.end)) {
            (Some(a), Some(b)) if a != b => {}
            _ => return Err("quiet_hours needs two different times, such as 21:00 and 08:00".into()),
        }
        self.timezone
            .parse::<Tz>()
            .map(|_| ())
            .map_err(|_| format!("'{}' is not a time zone such as Europe/Berlin", self.timezone))
    }

    /// The end of the quiet period that `now` is in, if it is in one.
    pub fn until(&self, profile: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let own = self.timezone_path.iter().try_fold(profile, |v, k| v.get(k));
        let zone: Tz = own
            .filter(|_| !self.timezone_path.is_empty())
            .and_then(Value::as_str)
            .and_then(|s| s.trim().parse().ok())
            .or_else(|| self.timezone.parse().ok())?;
        let (start, end) = (time(&self.start)?, time(&self.end)?);
        let local = now.with_timezone(&zone).naive_local();
        let t = local.time();
        let (quiet, next_day) = if start < end {
            (t >= start && t < end, false)
        } else {
            (t >= start || t < end, t >= start)
        };
        if !quiet {
            return None;
        }
        let day = if next_day {
            local.date().checked_add_days(Days::new(1))?
        } else {
            local.date()
        };
        // When the clocks go forward, that time may not exist: an hour later does.
        let ends = day.and_time(end);
        let later = ends + chrono::Duration::hours(1);
        let at = zone
            .from_local_datetime(&ends)
            .earliest()
            .or_else(|| zone.from_local_datetime(&later).earliest())?;
        Some(at.with_timezone(&Utc)).filter(|at| *at > now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn waits_until_morning_where_the_customer_is() {
        let q = QuietHours {
            start: "21:00".into(),
            end: "08:00".into(),
            timezone: "Europe/Berlin".into(),
            timezone_path: vec!["tz".into()],
        };
        assert!(q.check().is_ok());
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let until = |p: Value, s: &str| q.until(&p, at(s)).map(|t| t.to_rfc3339());
        let nobody = || json!(null);
        // Berlin is UTC+1 in winter.
        assert_eq!(until(nobody(), "2026-01-10T19:59:00Z"), None);
        assert_eq!(
            until(nobody(), "2026-01-10T20:00:00Z").unwrap(),
            "2026-01-11T07:00:00+00:00"
        );
        assert_eq!(
            until(nobody(), "2026-01-11T06:59:00Z").unwrap(),
            "2026-01-11T07:00:00+00:00"
        );
        assert_eq!(until(nobody(), "2026-01-11T07:00:00Z"), None);
        // The customer's own zone wins, and nonsense falls back.
        assert_eq!(
            until(json!({"tz": "Asia/Tokyo"}), "2026-01-10T20:00:00Z").unwrap(),
            "2026-01-10T23:00:00+00:00"
        );
        assert!(until(json!({"tz": "Mars"}), "2026-01-10T20:00:00Z").is_some());
        // 02:30 does not exist in Berlin on 29 March 2026.
        let odd = QuietHours {
            start: "01:00".into(),
            end: "02:30".into(),
            ..q.clone()
        };
        assert_eq!(
            odd.until(&nobody(), at("2026-03-29T00:30:00Z")).unwrap(),
            at("2026-03-29T01:30:00Z")
        );
        for (a, b, z) in [
            ("21:00", "21:00", "UTC"),
            ("25:00", "08:00", "UTC"),
            ("21:00", "08:00", "Berlin"),
        ] {
            let bad = QuietHours {
                start: a.into(),
                end: b.into(),
                timezone: z.into(),
                timezone_path: vec![],
            };
            assert!(bad.check().is_err());
        }
    }
}
