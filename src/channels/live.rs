//! Tells pages that show conversations about changes as they happen. Postgres
//! passes the word on, so it does not matter which server or worker made the
//! change. Only the id is told; what changed is then read as usual.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::response::sse::{Event, KeepAlive, Sse};
use futures::Stream;
use serde_json::json;
use sqlx::postgres::PgListener;
use sqlx::PgPool;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::{watch, OnceCell};
use uuid::Uuid;

use crate::Result;

const CHANNEL: &str = "pyoutreach_conversations";

/// `None`: something may have been missed.
type Word = Option<(Uuid, Uuid)>;

/// One connection to the database, shared by everyone who listens here. It is
/// opened when the first one does.
#[derive(Clone, Default)]
pub struct Live {
    words: Arc<OnceCell<broadcast::Sender<Word>>>,
    closed: Arc<watch::Sender<bool>>,
}

impl Live {
    /// Ends every stream. They have no end of their own, so the server would
    /// wait for them for ever when it is told to stop. Pages connect again.
    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    async fn listen(&self, pool: &PgPool) -> Result<broadcast::Receiver<Word>> {
        let sender = self
            .words
            .get_or_try_init(|| async {
                let mut listener = PgListener::connect_with(pool).await?;
                listener.listen(CHANNEL).await?;
                let (sender, _) = broadcast::channel(1024);
                let out = sender.clone();
                tokio::spawn(async move {
                    loop {
                        let word = match listener.try_recv().await {
                            Ok(Some(n)) => match n.payload().split_once(' ') {
                                Some((t, c)) => t.parse().ok().zip(c.parse().ok()),
                                None => None,
                            },
                            // It connects again by itself.
                            Ok(None) => None,
                            Err(sqlx::Error::PoolClosed) => return,
                            Err(e) => {
                                tracing::warn!(error = %e, "live updates are interrupted");
                                tokio::time::sleep(Duration::from_secs(2)).await;
                                None
                            }
                        };
                        // Nobody listening is fine.
                        let _ = out.send(word);
                    }
                });
                Ok::<_, sqlx::Error>(sender)
            })
            .await?;
        Ok(sender.subscribe())
    }

    pub async fn stream(
        &self,
        pool: &PgPool,
        tenant: Uuid,
    ) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
        let words = self.listen(pool).await?;
        let closed = self.closed.subscribe();
        let events = futures::stream::unfold(
            (words, closed, true),
            move |(mut words, mut closed, first)| async move {
                if first {
                    // Whoever connects again looks at everything once.
                    return Some((Ok(Event::default().event("look").data("{}")), (words, closed, false)));
                }
                loop {
                    let word = tokio::select! {
                        word = words.recv() => word,
                        _ = closed.wait_for(|c| *c) => return None,
                    };
                    let event = match word {
                        Ok(Some((t, id))) if t == tenant => Event::default()
                            .event("changed")
                            .data(json!({"conversation_id": id}).to_string()),
                        Ok(Some(_)) => continue,
                        Ok(None) | Err(RecvError::Lagged(_)) => Event::default().event("look").data("{}"),
                        Err(RecvError::Closed) => return None,
                    };
                    return Some((Ok(event), (words, closed, false)));
                }
            },
        );
        Ok(Sse::new(events).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
    }
}
