//! What an operator watches, in Prometheus' text format at `/metrics`:
//! whether work is late, whether messages fail, and whether the workers live.
//! Totals over all tenants, so it says nothing about who or whose.

use std::fmt::Write;

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::Result;

/// Notes that a worker's round went well, or why it did not.
pub async fn beat(pool: &PgPool, worker: &str, error: Option<&str>, now: DateTime<Utc>) -> Result<()> {
    let sql = match error {
        None => {
            "INSERT INTO worker_heartbeats (worker, ok_at, last_error) VALUES ($1,$2,$3)
                 ON CONFLICT (worker) DO UPDATE SET ok_at=$2"
        }
        Some(_) => {
            "INSERT INTO worker_heartbeats (worker, failed_at, last_error) VALUES ($1,$2,$3)
                 ON CONFLICT (worker) DO UPDATE SET failed_at=$2, last_error=$3"
        }
    };
    sqlx::query(sql)
        .bind(worker)
        .bind(now)
        .bind(error)
        .execute(pool)
        .await?;
    Ok(())
}

struct Page(String);

impl Page {
    fn about(&mut self, name: &str, help: &str) {
        writeln!(
            self.0,
            "# HELP pyoutreach_{name} {help}\n# TYPE pyoutreach_{name} gauge"
        )
        .expect("a String");
    }
    fn value(&mut self, name: &str, labels: &[(&str, &str)], value: f64) {
        // Label values are all our own words, never a customer's.
        let labels: Vec<String> = labels.iter().map(|(k, v)| format!("{k}=\"{v}\"")).collect();
        let labels = match labels.is_empty() {
            true => String::new(),
            false => format!("{{{}}}", labels.join(",")),
        };
        writeln!(self.0, "pyoutreach_{name}{labels} {value}").expect("a String");
    }
}

pub async fn render(pool: &PgPool, now: DateTime<Utc>) -> Result<String> {
    let mut p = Page(String::new());
    let age = |t: DateTime<Utc>| (now - t).num_milliseconds().max(0) as f64 / 1000.0;

    p.about(
        "queued_messages",
        "Messages waiting to be sent, by channel. Quiet hours count too.",
    );
    let queued: Vec<(String, i64)> = sqlx::query_as(
        "SELECT channel, count(*) FROM outbox_messages WHERE status='queued' AND NOT sandbox GROUP BY 1 ORDER BY 1",
    )
    .fetch_all(pool)
    .await?;
    for (channel, n) in &queued {
        p.value("queued_messages", &[("channel", channel)], *n as f64);
    }

    let (message, execution): (Option<DateTime<Utc>>, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT (SELECT min(next_attempt_at) FROM outbox_messages WHERE status='queued' AND NOT sandbox AND next_attempt_at <= $1),
                (SELECT min(wake_at) FROM executions WHERE status IN ('pending','running','waiting') AND NOT sandbox AND wake_at <= $1)",
    )
    .bind(now)
    .fetch_one(pool)
    .await?;
    p.about(
        "late_seconds",
        "How long the oldest due work has been waiting. 0 when nothing is due.",
    );
    p.value("late_seconds", &[("work", "messages")], message.map_or(0.0, age));
    p.value("late_seconds", &[("work", "journeys")], execution.map_or(0.0, age));

    p.about(
        "retrying_messages",
        "Queued messages that failed at least once, such as while a provider is down.",
    );
    let retrying: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox_messages WHERE status='queued' AND NOT sandbox AND attempts > 0",
    )
    .fetch_one(pool)
    .await?;
    p.value("retrying_messages", &[], retrying as f64);

    p.about(
        "messages_last_hour",
        "Messages that ended in the last hour, by channel and outcome.",
    );
    let ended: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT channel, status, count(*) FROM outbox_messages
         WHERE finished_at > $1 - interval '1 hour' AND NOT sandbox GROUP BY 1, 2 ORDER BY 1, 2",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    for (channel, status, n) in &ended {
        p.value(
            "messages_last_hour",
            &[("channel", channel), ("status", status)],
            *n as f64,
        );
    }

    p.about(
        "failed_journeys_last_hour",
        "Journey runs that failed in the last hour.",
    );
    let failed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM executions WHERE status='failed' AND NOT sandbox AND finished_at > $1 - interval '1 hour'",
    )
    .bind(now)
    .fetch_one(pool)
    .await?;
    p.value("failed_journeys_last_hour", &[], failed as f64);

    p.about(
        "email_reports_last_hour",
        "What email providers reported in the last hour.",
    );
    let reports: Vec<(String, i64)> = sqlx::query_as(
        "SELECT event_type, count(*) FROM event_inbox WHERE received_at > $1 - interval '1 hour'
           AND event_type IN ('email.delivered','email.bounced','email.complained') GROUP BY 1 ORDER BY 1",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    for (event, n) in &reports {
        let what = event.trim_start_matches("email.");
        p.value("email_reports_last_hour", &[("report", what)], *n as f64);
    }

    p.about(
        "channel_events",
        "WhatsApp webhook items waiting to be processed, and those that never could be.",
    );
    let items: Vec<(String, i64)> = sqlx::query_as(
        "SELECT status, count(*) FROM channel_events WHERE status IN ('queued','dead') GROUP BY 1 ORDER BY 1",
    )
    .fetch_all(pool)
    .await?;
    for (status, n) in &items {
        p.value("channel_events", &[("status", status)], *n as f64);
    }

    p.about(
        "whatsapp_accounts_in_error",
        "WhatsApp numbers that cannot send until somebody puts something right.",
    );
    let broken: i64 = sqlx::query_scalar("SELECT count(*) FROM whatsapp_accounts WHERE status='error'")
        .fetch_one(pool)
        .await?;
    p.value("whatsapp_accounts_in_error", &[], broken as f64);

    p.about(
        "worker_ok_seconds_ago",
        "Since each kind of background work last succeeded, on any server.",
    );
    let workers: Vec<(String, Option<DateTime<Utc>>)> =
        sqlx::query_as("SELECT worker, ok_at FROM worker_heartbeats ORDER BY worker")
            .fetch_all(pool)
            .await?;
    for (worker, ok) in &workers {
        p.value(
            "worker_ok_seconds_ago",
            &[("worker", worker)],
            ok.map_or(f64::INFINITY, age),
        );
    }
    Ok(p.0.replace(" inf\n", " +Inf\n"))
}
