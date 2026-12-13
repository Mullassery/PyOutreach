//! How late data arrives, so recent numbers are read as still filling in.
//!
//! Every event carries when it happened and when it reached us. Reports
//! count by when it happened, so an event that comes in late changes the
//! past: yesterday's opens grow for days after. This measures, per event
//! name, how far behind events arrive, and from when the numbers are
//! provisional: the 95th percentile of lateness back from now.
//!
//! Events more than 30 days late are history being loaded, not lateness,
//! and are counted apart. The engine's own records (journeys, sends) are
//! never late and are left out; engagement with messages is kept.

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use super::Report;
use crate::Result;

/// Arrivals considered.
pub const WINDOW_DAYS: i64 = 30;

/// Rows that measure lateness: arrived in the window, from outside the
/// engine, at most `WINDOW_DAYS` late.
const MEASURED: &str = "tenant_id=$1 AND received_at >= $2 AND received_at <= $3
    AND (origin <> 'pyoutreach' OR event_name IN ('message.delivered','message.displayed','message.opened',
        'message.clicked','message.replied','message.bounced','message.complained','message.unsubscribed'))";

impl Report<'_> {
    /// Lateness for everything, as seconds at the 95th percentile, and the
    /// time from which reports are provisional. `None` with no data.
    pub(crate) async fn provisional(&mut self) -> Result<(Option<f64>, Option<DateTime<Utc>>)> {
        let since = self.now - Duration::days(WINDOW_DAYS);
        let p95: Option<f64> = sqlx::query_scalar(&format!(
            "SELECT percentile_cont(0.95) WITHIN GROUP (ORDER BY extract(epoch FROM received_at - occurred_at))::float8
             FROM analytics WHERE {MEASURED} AND received_at - occurred_at <= make_interval(days => $4)"
        ))
        .bind(self.tenant)
        .bind(since)
        .bind(self.now)
        .bind(WINDOW_DAYS as i32)
        .fetch_one(&mut *self.tx)
        .await?;
        let p95 = p95.map(|s| s.max(0.0));
        Ok((p95, p95.map(|s| self.now - Duration::seconds(s.ceil() as i64))))
    }

    pub async fn freshness(&mut self) -> Result<Value> {
        let since = self.now - Duration::days(WINDOW_DAYS);
        type Row = (String, i64, Option<f64>, Option<f64>, Option<f64>, i64, i64);
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "WITH m AS (SELECT event_name, extract(epoch FROM received_at - occurred_at)::float8 AS late
                FROM analytics WHERE {MEASURED})
             SELECT event_name,
                count(*) FILTER (WHERE late <= $4 * 86400),
                percentile_cont(0.5) WITHIN GROUP (ORDER BY late) FILTER (WHERE late <= $4 * 86400),
                percentile_cont(0.95) WITHIN GROUP (ORDER BY late) FILTER (WHERE late <= $4 * 86400),
                max(late) FILTER (WHERE late <= $4 * 86400),
                count(*) FILTER (WHERE late > 3600 AND late <= $4 * 86400),
                count(*) FILTER (WHERE late > $4 * 86400)
             FROM m GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 200"
        ))
        .bind(self.tenant)
        .bind(since)
        .bind(self.now)
        .bind(WINDOW_DAYS as f64)
        .fetch_all(&mut *self.tx)
        .await?;
        let seconds = |s: Option<f64>| s.map(|s| s.max(0.0).round());
        let events: Vec<Value> = rows
            .into_iter()
            .map(|(name, n, p50, p95, max, over_hour, history)| {
                json!({
                    "event_name": name, "count": n,
                    "p50_late_seconds": seconds(p50), "p95_late_seconds": seconds(p95), "max_late_seconds": seconds(max),
                    "late_over_1h_share": if n > 0 { over_hour as f64 / n as f64 } else { 0.0 },
                    "history_loaded": history,
                })
            })
            .collect();
        let (p95, provisional_since) = self.provisional().await?;
        Ok(json!({
            "window_days": WINDOW_DAYS, "p95_late_seconds": seconds(p95),
            "provisional_since": provisional_since, "events": events,
        }))
    }
}
