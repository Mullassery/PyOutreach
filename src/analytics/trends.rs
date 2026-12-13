//! Day by day, with days that stand out marked.

use std::collections::BTreeMap;

use chrono::{Duration, NaiveDate};
use serde_json::{json, Value};

use super::stats::median;
use super::{push_conversions, Money, Query, Report};
use crate::Result;

const BASELINE_DAYS: usize = 28;
const MIN_BASELINE_DAYS: usize = 14;

const COUNTED: [(&str, &str); 6] = [
    ("journey.entered", "entries"),
    ("journey.completed", "completed"),
    ("journey.failed", "failed_runs"),
    ("message.sent", "messages_sent"),
    ("message.failed", "messages_failed"),
    ("message.unsubscribed", "unsubscribed"),
];

impl Report<'_> {
    pub async fn overview(&mut self) -> Result<Value> {
        let goal = match self.p.goal {
            Some(_) => Some(self.goal().await?),
            None => None,
        };
        let mut days: BTreeMap<NaiveDate, (BTreeMap<&str, i64>, Money)> = BTreeMap::new();
        // Earlier days only serve as the baseline.
        let since = self.from - Duration::days(BASELINE_DAYS as i64);
        let mut day = since.date_naive();
        while day <= (self.to - Duration::milliseconds(1)).date_naive() {
            days.insert(day, Default::default());
            day = day.succ_opt().expect("within three years of now");
        }
        let names: Vec<&str> = COUNTED.iter().map(|c| c.0).collect();
        let rows: Vec<(NaiveDate, String, i64)> = sqlx::query_as(
            "SELECT (occurred_at AT TIME ZONE 'UTC')::date, event_name, count(*) FROM analytics WHERE tenant_id=$1
             AND origin='pyoutreach' AND event_name=ANY($2) AND occurred_at >= $3 AND occurred_at < $4 GROUP BY 1,2",
        )
        .bind(self.tenant)
        .bind(&names)
        .bind(since)
        .bind(self.to)
        .fetch_all(&mut *self.tx)
        .await?;
        for (day, name, n) in rows {
            let key = COUNTED.iter().find(|c| c.0 == name).map_or("", |c| c.1);
            days.entry(day).or_default().0.insert(key, n);
        }
        let mut metrics: Vec<&str> = COUNTED.iter().map(|c| c.1).collect();
        if let Some(goal) = &goal {
            metrics.push("conversions");
            let mut q = Query::new("WITH ");
            push_conversions(&mut q, self.tenant, goal);
            q.push(" SELECT (at AT TIME ZONE 'UTC')::date, currency, count(*), sum(revenue)::float8 FROM conv WHERE at >= ")
                .push_bind(since)
                .push(" AND at < ")
                .push_bind(self.to)
                .push(" GROUP BY 1,2");
            let rows: Vec<(NaiveDate, String, i64, Option<f64>)> = q.build_query_as().fetch_all(&mut *self.tx).await?;
            for (day, currency, n, revenue) in rows {
                let d = days.entry(day).or_default();
                *d.0.entry("conversions").or_default() += n;
                if let Some(r) = revenue {
                    *d.1.entry(currency).or_default() += r;
                }
            }
        }

        // Nothing recorded yet is not a baseline of zero.
        let began: Option<NaiveDate> = days
            .iter()
            .find(|(_, d)| d.0.values().any(|n| *n > 0))
            .map(|(day, _)| *day);
        // Days still filling in with late data are not judged unusual.
        let (late, provisional_since) = self.provisional().await?;
        let settled = |day: &NaiveDate| provisional_since.is_none_or(|p| *day < p.date_naive());
        let mut unusual = vec![];
        for metric in &metrics {
            let series: Vec<(NaiveDate, f64)> = days
                .iter()
                .filter(|(day, _)| began.is_some_and(|b| **day >= b))
                // Today is not over, so it always looks low.
                .filter(|(day, _)| **day < self.now.date_naive())
                .map(|(day, d)| (*day, d.0.get(metric).copied().unwrap_or(0) as f64))
                .collect();
            for i in MIN_BASELINE_DAYS..series.len() {
                let (day, n) = series[i];
                if day < self.from.date_naive() || !settled(&day) {
                    continue;
                }
                let before: Vec<f64> = series[i.saturating_sub(BASELINE_DAYS)..i].iter().map(|s| s.1).collect();
                if let Some(expected) = unusual_against(&before, n) {
                    unusual.push(json!({"day": day, "metric": metric, "value": n, "expected": expected}));
                }
            }
        }
        unusual.sort_by_key(|u| u["day"].to_string());
        let shown: Vec<Value> = days
            .iter()
            .filter(|(day, _)| **day >= self.from.date_naive())
            .map(|(day, (n, revenue))| {
                let mut v = json!({"day": day});
                metrics
                    .iter()
                    .for_each(|m| v[*m] = json!(n.get(m).copied().unwrap_or(0)));
                if goal.is_some() {
                    v["revenue"] = json!(revenue);
                }
                v
            })
            .collect();
        Ok(json!({
            "from": self.from, "to": self.to, "days": shown, "unusual": unusual,
            "provisional_since": provisional_since, "p95_late_seconds": late.map(f64::round),
        }))
    }
}

/// What was expected, when `n` is far outside the days before. Uses the
/// median, so one earlier spike does not hide the next, and never less spread
/// than plain counting noise has.
fn unusual_against(before: &[f64], n: f64) -> Option<f64> {
    let middle = median(before);
    let off: Vec<f64> = before.iter().map(|x| (x - middle).abs()).collect();
    let spread = (1.4826 * median(&off)).max(middle.max(1.0).sqrt());
    ((n - middle).abs() > 4.0 * spread).then_some(middle)
}

#[cfg(test)]
mod tests {
    use super::unusual_against;

    #[test]
    fn only_real_jumps_stand_out() {
        let usual: Vec<f64> = (0..28).map(|i| 100.0 + (i % 7) as f64 * 3.0).collect();
        assert_eq!(unusual_against(&usual, 115.0), None);
        assert_eq!(unusual_against(&usual, 0.0), Some(109.0));
        assert_eq!(unusual_against(&usual, 400.0), Some(109.0));
        // Small counts are noisy, so a 3 after zeros is nothing.
        assert_eq!(unusual_against(&[0.0; 20], 3.0), None);
        assert_eq!(unusual_against(&[0.0; 20], 50.0), Some(0.0));
    }
}
