//! Cancelling one of your own newsgroup articles: a `cancel` control message
//! (RFC 5537 section 5.3) posted to the same groups, then the local copy goes.
//! A news server accepts a cancel only from the article's own poster, so
//! nothing is sent for an article that does not carry this account's address.

use crate::error::{CoreError, Result};
use crate::models::MailProtocol;
use crate::{Core, db::repo, mime};

/// The control message cancelling `target_id` posted by `from` to `groups`.
pub(crate) fn cancel_article(from: &str, groups: &str, target_id: &str, domain: &str) -> Vec<u8> {
    let token = mime::rand_token();
    format!(
        "From: {from}\r\nNewsgroups: {groups}\r\nSubject: cmsg cancel {target_id}\r\n\
         Control: cancel {target_id}\r\nMessage-ID: <cancel-{token}@{domain}>\r\n\
         Date: {}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n\
         This article was cancelled by its author.\r\n",
        chrono::Utc::now().to_rfc2822()
    )
    .into_bytes()
}

impl Core {
    /// Cancel one of your own articles on the news server and remove the
    /// local copy. Fails, sending nothing, when the message is not an article
    /// of a news account or was not posted from the account's address.
    pub async fn cancel_news_article(&self, message_id: i64) -> Result<()> {
        let raw = self.original_message(message_id).await?;
        let (account_id, thread_id) = self
            .db
            .read(move |conn| {
                let row = repo::messages::get_row(conn, message_id)?
                    .ok_or_else(|| CoreError::NotFound("message".into()))?;
                Ok((row.account_id, row.thread_id))
            })
            .await?;
        let config = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        if config.mail_protocol != MailProtocol::News {
            return Err(CoreError::Other(
                "only newsgroup articles can be cancelled".into(),
            ));
        }
        let parsed = mail_parser::MessageParser::default()
            .parse(&raw)
            .ok_or_else(|| CoreError::Mime("unreadable article".into()))?;
        let header = |name: &str| -> String {
            parsed
                .header_raw(name)
                .map(|value| value.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_default()
        };
        let from = header("From");
        let mine = mime::first_email(&from)
            .is_some_and(|email| email.eq_ignore_ascii_case(config.email.trim()));
        if !mine {
            return Err(CoreError::Other(
                "only the poster of an article can cancel it; this one was posted from another address".into(),
            ));
        }
        let target = header("Message-ID");
        let groups = header("Newsgroups");
        if target.is_empty() || groups.is_empty() || target.contains(['\r', '\n', ' ']) {
            return Err(CoreError::Other(
                "this article has no Message-ID or newsgroups".into(),
            ));
        }
        let domain = config
            .email
            .rsplit_once('@')
            .map_or("localhost", |(_, domain)| domain)
            .to_owned();
        let group_list: Vec<String> = groups.split(',').map(|g| g.trim().to_owned()).collect();
        crate::nntp::post_article(
            &self.sync_ctx(),
            &config,
            &group_list,
            cancel_article(&from, &groups, &target, &domain),
        )
        .await?;
        // Every local copy of the article goes: the Sent copy and the one read
        // back from the group.
        // Stored with or without the angle brackets, depending on where it came from.
        let target_id = target.clone();
        let bare_id = target.trim_matches(['<', '>']).to_owned();
        let gone = self
            .db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let rows: Vec<(i64, Option<i64>)> = {
                    let mut stmt = tx.prepare(
                        "SELECT id, thread_id FROM messages WHERE account_id = ?1 AND message_id IN (?2, ?3)",
                    )?;
                    stmt.query_map(rusqlite::params![account_id, target_id, bare_id], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?
                    .collect::<rusqlite::Result<_>>()?
                };
                let mut threads = std::collections::HashSet::new();
                for (id, thread) in rows {
                    repo::messages::delete(&tx, id)?;
                    threads.extend(thread);
                }
                for thread in &threads {
                    repo::threads::recompute(&tx, *thread)?;
                }
                tx.commit()?;
                Ok(threads.into_iter().collect::<Vec<_>>())
            })
            .await?;
        let _ = thread_id;
        if !gone.is_empty() {
            self.bus
                .emit(crate::events::CoreEvent::MailUpdated { thread_ids: gone });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_names_its_target_and_the_groups_of_the_article() {
        let raw = String::from_utf8(cancel_article(
            "Me <me@example.org>",
            "a.one,a.two",
            "<x1@example.org>",
            "example.org",
        ))
        .unwrap();
        assert!(
            raw.starts_with("From: Me <me@example.org>\r\nNewsgroups: a.one,a.two\r\n"),
            "{raw}"
        );
        assert!(
            raw.contains("\r\nControl: cancel <x1@example.org>\r\n"),
            "{raw}"
        );
        assert!(
            raw.contains("\r\nSubject: cmsg cancel <x1@example.org>\r\n"),
            "{raw}"
        );
        assert!(raw.contains("Message-ID: <cancel-"), "{raw}");
    }
}
