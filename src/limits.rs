//! How often something may happen: a token bucket per key in Postgres, so
//! the limit holds across every server.

use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;

use crate::Result;

/// Longest anyone is asked to wait before trying again.
const LONGEST_WAIT_SECONDS: i64 = 3600;

/// Takes one of `per_minute`. `None` means go ahead; otherwise how long to
/// wait. Those turned away are told to come back one after another rather
/// than all at once.
pub async fn take(pool: &PgPool, key: &str, per_minute: i32, now: DateTime<Utc>) -> Result<Option<Duration>> {
    let (allowed, waiting): (bool, f64) = sqlx::query_as(
        "INSERT INTO rate_limits AS r (key, tokens, at) VALUES ($1, $2::float8 - 1, $3)
         ON CONFLICT (key) DO UPDATE SET (tokens, waiting, allowed, at) = (
            SELECT CASE WHEN n.tokens >= 1 THEN n.tokens - 1 ELSE n.tokens END,
                CASE WHEN n.tokens >= 1 THEN n.waiting ELSE n.waiting + 1 END,
                n.tokens >= 1, GREATEST(r.at, $3)
            FROM (SELECT LEAST($2::float8, r.tokens + p.passed) AS tokens, GREATEST(r.waiting - p.passed, 0) AS waiting
                FROM (SELECT GREATEST(extract(epoch FROM $3 - r.at)::float8, 0) * $2::float8 / 60 AS passed) p) n)
         RETURNING allowed, waiting",
    )
    .bind(key)
    .bind(per_minute)
    .bind(now)
    .fetch_one(pool)
    .await?;
    Ok((!allowed).then(|| {
        let seconds = (waiting * 60.0 / per_minute as f64).ceil() as i64;
        Duration::seconds(seconds.clamp(1, LONGEST_WAIT_SECONDS))
    }))
}

/// Buckets nobody used for a day are full again anyway.
pub async fn purge(pool: &PgPool, now: DateTime<Utc>) -> Result<u64> {
    Ok(sqlx::query("DELETE FROM rate_limits WHERE at < $1")
        .bind(now - Duration::days(1))
        .execute(pool)
        .await?
        .rows_affected())
}
