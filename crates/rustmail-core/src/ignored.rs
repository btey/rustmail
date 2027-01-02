//! Ignored conversations: what arrives in one later is marked read and is not
//! announced. Only mail that is new is marked, so a message the person marks
//! unread again stays unread until something else arrives.

use rusqlite::{OptionalExtension, params};

use crate::events::CoreEvent;
use crate::models::{ActionKind, PerformActionArgs};
use crate::{Core, Result};

impl Core {
    /// Whether the conversation of `message_id` is ignored.
    pub async fn conversation_ignored(&self, message_id: i64) -> Result<bool> {
        self.db
            .read(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT t.ignored_upto IS NOT NULL FROM threads t
                         JOIN messages m ON m.thread_id = t.id WHERE m.id = ?1",
                        params![message_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(false))
            })
            .await
    }

    /// Start or stop ignoring the conversation of `message_id`. Starting marks
    /// what is unread in it as read.
    pub async fn set_conversation_ignored(&self, message_id: i64, ignored: bool) -> Result<()> {
        let unread = self
            .db
            .write(move |conn| {
                let thread: Option<i64> = conn
                    .query_row(
                        "SELECT thread_id FROM messages WHERE id = ?1",
                        params![message_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
                let Some(thread) = thread else {
                    return Err(crate::CoreError::Other(
                        "the message is not in a conversation".into(),
                    ));
                };
                conn.execute(
                    "UPDATE threads SET ignored_upto = CASE WHEN ?2 THEN
                        (SELECT MAX(id) FROM messages WHERE thread_id = ?1) END
                     WHERE id = ?1",
                    params![thread, ignored],
                )?;
                let unread: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages
                     WHERE thread_id = ?1 AND is_read = 0 AND is_draft = 0)",
                    params![thread],
                    |row| row.get(0),
                )?;
                Ok((ignored && unread).then_some(thread))
            })
            .await?;
        if let Some(thread) = unread {
            self.mark_read(vec![thread]).await?;
        }
        Ok(())
    }

    /// Mark read what has newly arrived in the ignored ones of `thread_ids`.
    pub async fn read_ignored_arrivals(&self, thread_ids: Vec<i64>) -> Result<usize> {
        let arrived = self
            .db
            .write(move |conn| {
                let mut arrived = Vec::new();
                for thread in thread_ids {
                    let newest: Option<i64> = conn
                        .query_row(
                            "SELECT MAX(m.id) FROM threads t
                             JOIN messages m ON m.thread_id = t.id AND m.id > t.ignored_upto
                             WHERE t.id = ?1 AND m.is_read = 0 AND m.is_draft = 0
                               AND m.is_outgoing = 0",
                            params![thread],
                            |row| row.get(0),
                        )
                        .optional()?
                        .flatten();
                    if let Some(newest) = newest {
                        conn.execute(
                            "UPDATE threads SET ignored_upto = ?2 WHERE id = ?1",
                            params![thread, newest],
                        )?;
                        arrived.push(thread);
                    }
                }
                Ok(arrived)
            })
            .await?;
        let count = arrived.len();
        if count > 0 {
            self.mark_read(arrived).await?;
        }
        Ok(count)
    }

    async fn mark_read(&self, thread_ids: Vec<i64>) -> Result<()> {
        self.perform_action(PerformActionArgs {
            kind: ActionKind::MarkRead,
            thread_ids,
            params: None,
        })
        .await?;
        Ok(())
    }

    /// Long-lived loop: deal with arrivals in ignored conversations, including
    /// those of the catch-up after a start, which announces no new mail.
    pub(crate) async fn ignored_loop(&self) {
        use tokio::sync::broadcast::error::RecvError;
        let mut rx = self.bus.subscribe();
        loop {
            match rx.recv().await {
                Ok(
                    CoreEvent::MailUpdated { thread_ids } | CoreEvent::MailNew { thread_ids, .. },
                ) => {
                    if let Err(error) = self.read_ignored_arrivals(thread_ids).await {
                        tracing::warn!(%error, "could not mark an ignored conversation read");
                    }
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    }
}
