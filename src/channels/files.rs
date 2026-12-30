//! Keeps the files people send, for tenants that ask for it. Meta deletes its
//! copies after a while. They go with the message they belong to.

use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use super::{accounts, conversations, Media, WhatsApp};
use crate::Result;

/// Larger ones stay at Meta only.
const MAX_BYTES: usize = 16 << 20;
const TRIES: i32 = 6;

impl WhatsApp {
    /// Notes that a message has a file to fetch.
    pub(super) async fn want_file(&self, message: Uuid, now: DateTime<Utc>) -> Result<()> {
        sqlx::query("INSERT INTO conversation_files (message_id, next_try_at) VALUES ($1,$2) ON CONFLICT DO NOTHING")
            .bind(message)
            .bind(now)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    pub(super) async fn kept(&self, message: Uuid) -> Result<Option<Media>> {
        let found: Option<(String, Vec<u8>)> =
            sqlx::query_as("SELECT mime, bytes FROM conversation_files WHERE message_id=$1 AND bytes IS NOT NULL")
                .bind(message)
                .fetch_optional(self.pool())
                .await?;
        Ok(found.map(|(mime, bytes)| Media {
            bytes: bytes.into(),
            mime,
        }))
    }

    pub async fn keep_files(&self, limit: i64) -> Result<usize> {
        let (pool, now) = (self.pool(), self.now());
        let due: Vec<(Uuid, i32)> = sqlx::query_as(
            "UPDATE conversation_files SET next_try_at=$2, tries=tries+1 WHERE message_id IN (SELECT message_id FROM conversation_files
                WHERE next_try_at <= $1 ORDER BY next_try_at LIMIT $3 FOR UPDATE SKIP LOCKED) RETURNING message_id, tries",
        )
        .bind(now)
        .bind(now + Duration::minutes(5))
        .bind(limit)
        .fetch_all(pool)
        .await?;
        let n = due.len();
        for (message, tries) in due {
            let about: Option<(Uuid, Uuid)> = sqlx::query_as(
                "SELECT tenant_id, conversation_id FROM conversation_messages WHERE id=$1 AND deleted_at IS NULL",
            )
            .bind(message)
            .fetch_optional(pool)
            .await?;
            let Some((tenant, conversation)) = about else {
                self.no_file(message, None).await?;
                continue;
            };
            let c = conversations::get(pool, tenant, conversation).await?;
            // The setting may have changed since.
            let wanted = accounts::at(pool, tenant, Some(&c.phone_number_id))
                .await?
                .is_some_and(|a| a.config.keep_files);
            if !wanted {
                self.no_file(message, None).await?;
                continue;
            }
            match self.file(tenant, conversation, message).await {
                Ok((m, _)) if m.bytes.len() <= MAX_BYTES => {
                    sqlx::query(
                        "UPDATE conversation_files SET mime=$2, bytes=$3, next_try_at=NULL WHERE message_id=$1",
                    )
                    .bind(message)
                    .bind(&m.mime)
                    .bind(&m.bytes[..])
                    .execute(pool)
                    .await?;
                }
                Ok(_) => self.no_file(message, None).await?,
                Err(e) => {
                    tracing::warn!(%message, error = %e, "a file could not be kept");
                    let wait = Duration::minutes(5 << tries.min(8));
                    self.no_file(message, (tries < TRIES).then(|| now + wait)).await?;
                }
            }
        }
        Ok(n)
    }

    async fn no_file(&self, message: Uuid, again: Option<DateTime<Utc>>) -> Result<()> {
        sqlx::query("UPDATE conversation_files SET next_try_at=$2 WHERE message_id=$1")
            .bind(message)
            .bind(again)
            .execute(self.pool())
            .await?;
        Ok(())
    }
}
