//! What a desktop notification for new mail says: who wrote and about what.

use crate::Core;
use crate::error::Result;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

/// The newest unread incoming message of a conversation that just got mail.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NewMailNotice {
    pub thread_id: i64,
    pub account_id: i64,
    /// The sender's name, or their address when there is no name.
    pub sender: String,
    pub subject: String,
}

/// At most this many conversations are looked up for one batch of new mail.
pub const MAX_NOTICES: usize = 50;

impl Core {
    /// One notice per conversation in `thread_ids` that still has an unread
    /// incoming message. With `people_only`, bulk and automated mail (lists,
    /// receipts, notifications) is left out unless its sender marked it high
    /// importance.
    pub async fn new_mail_notices(
        &self,
        thread_ids: Vec<i64>,
        people_only: bool,
    ) -> Result<Vec<NewMailNotice>> {
        self.db
            .read(move |conn| {
                let mut notices = Vec::new();
                for thread_id in thread_ids.into_iter().take(MAX_NOTICES) {
                    let ignored: Option<bool> = conn
                        .query_row(
                            "SELECT ignored_upto IS NOT NULL FROM threads WHERE id = ?1",
                            params![thread_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if ignored == Some(true) {
                        continue;
                    }
                    let row = conn
                        .query_row(
                            "SELECT account_id, from_name, from_addr, subject,
                                    is_automated, importance
                             FROM messages
                             WHERE thread_id = ?1 AND is_draft = 0 AND is_outgoing = 0
                               AND is_read = 0
                             ORDER BY date DESC, id DESC LIMIT 1",
                            params![thread_id],
                            |row| {
                                Ok((
                                    row.get::<_, i64>(0)?,
                                    row.get::<_, Option<String>>(1)?,
                                    row.get::<_, Option<String>>(2)?,
                                    row.get::<_, Option<String>>(3)?,
                                    row.get::<_, bool>(4)?,
                                    row.get::<_, i64>(5)?,
                                ))
                            },
                        )
                        .optional()?;
                    let Some((account_id, name, address, subject, automated, importance)) = row
                    else {
                        continue;
                    };
                    if people_only && automated && importance != 1 {
                        continue;
                    }
                    let sender = name
                        .filter(|name| !name.trim().is_empty())
                        .or(address)
                        .unwrap_or_default();
                    notices.push(NewMailNotice {
                        thread_id,
                        account_id,
                        sender: one_line(&sender, 80),
                        subject: one_line(&subject.unwrap_or_default(), 160),
                    });
                }
                Ok(notices)
            })
            .await
    }
}

/// Text for a notification: one line, control characters removed, cut to
/// `max` characters.
fn one_line(text: &str, max: usize) -> String {
    // Direction overrides and zero-width characters could reorder or hide
    // what a notification says, so they are dropped.
    let cleaned: String = text
        .chars()
        .filter(|ch| {
            !matches!(
                ch,
                '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
            )
        })
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    cleaned.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::one_line;

    #[test]
    fn notification_text_is_one_short_line() {
        assert_eq!(
            one_line("  Re:\n\tHello \u{202e}world ", 160),
            "Re: Hello world"
        );
        assert_eq!(one_line(&"x".repeat(300), 80).chars().count(), 80);
    }
}
