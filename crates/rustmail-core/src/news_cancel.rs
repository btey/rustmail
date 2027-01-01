//! Cancelling one of your own newsgroup articles: a `cancel` control message
//! (RFC 5537 section 5.3) posted to the same groups, then the local copy goes.
//! A news server accepts a cancel only from the article's own poster, so
//! nothing is sent for an article that does not carry this account's address.

use crate::db::{Db, repo};
use crate::error::{CoreError, Result};
use crate::models::{AccountConfig, MailProtocol};
use crate::{Core, mime};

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

/// One of the account's own articles, checked as such.
pub(crate) struct OwnArticle {
    pub config: AccountConfig,
    pub from: String,
    /// Its Message-ID, as written in the article.
    pub target: String,
    pub groups: String,
    pub subject: String,
    pub body: String,
}

/// What the composer starts from when an article is superseded.
#[derive(Debug)]
pub struct SupersedeSource {
    pub account_id: i64,
    pub sender_email: String,
    pub groups: Vec<String>,
    pub subject: String,
    pub body: String,
}

/// Reads `raw` as an article of `config`. Fails when the account is not a news
/// account or the article was not posted from its address.
pub(crate) fn own_article(config: AccountConfig, raw: &[u8]) -> Result<OwnArticle> {
    if config.mail_protocol != MailProtocol::News {
        return Err(CoreError::Other(
            "only newsgroup articles can be cancelled or superseded".into(),
        ));
    }
    let parsed = mail_parser::MessageParser::default()
        .parse(raw)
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
            "only the poster of an article can cancel or supersede it; this one was posted from another address".into(),
        ));
    }
    let target = header("Message-ID");
    let groups = header("Newsgroups");
    if target.is_empty() || groups.is_empty() || target.contains(['\r', '\n', ' ']) {
        return Err(CoreError::Other(
            "this article has no Message-ID or newsgroups".into(),
        ));
    }
    let subject = parsed.subject().unwrap_or_default().to_owned();
    let body = parsed
        .body_text(0)
        .map(|text| text.into_owned())
        .unwrap_or_default();
    Ok(OwnArticle {
        config,
        from,
        target,
        groups,
        subject,
        body,
    })
}

impl Core {
    async fn own_news_article(&self, message_id: i64) -> Result<(i64, OwnArticle)> {
        let raw = self.original_message(message_id).await?;
        let account_id = self
            .db
            .read(move |conn| {
                Ok(repo::messages::get_row(conn, message_id)?
                    .ok_or_else(|| CoreError::NotFound("message".into()))?
                    .account_id)
            })
            .await?;
        let config = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        Ok((account_id, own_article(config, &raw)?))
    }

    /// The groups, subject and text of one of your own articles, to write the
    /// article that replaces it. Nothing is sent.
    pub async fn news_supersede_source(&self, message_id: i64) -> Result<SupersedeSource> {
        let (account_id, article) = self.own_news_article(message_id).await?;
        Ok(SupersedeSource {
            account_id,
            sender_email: mime::first_email(&article.from).unwrap_or_default(),
            groups: article
                .groups
                .split(',')
                .map(|g| g.trim().to_owned())
                .filter(|g| !g.is_empty())
                .collect(),
            subject: article.subject,
            body: article.body,
        })
    }

    /// Cancel one of your own articles on the news server and remove the
    /// local copy. Fails, sending nothing, when the message is not an article
    /// of a news account or was not posted from the account's address.
    pub async fn cancel_news_article(&self, message_id: i64) -> Result<()> {
        let (account_id, article) = self.own_news_article(message_id).await?;
        let domain = article
            .config
            .email
            .rsplit_once('@')
            .map_or("localhost", |(_, domain)| domain)
            .to_owned();
        let group_list: Vec<String> = article
            .groups
            .split(',')
            .map(|g| g.trim().to_owned())
            .collect();
        crate::nntp::post_article(
            &self.sync_ctx(),
            &article.config,
            &group_list,
            cancel_article(&article.from, &article.groups, &article.target, &domain),
        )
        .await?;
        let gone = delete_local_copies(&self.db, account_id, &article.target).await?;
        if !gone.is_empty() {
            self.bus
                .emit(crate::events::CoreEvent::MailUpdated { thread_ids: gone });
        }
        Ok(())
    }
}

/// The Message-ID of the stored article `message_id`, once it is known to be
/// one of `config`'s own.
pub(crate) async fn superseded_target(
    db: &Db,
    config: &AccountConfig,
    message_id: Option<i64>,
) -> Result<String> {
    let account_id = config.id;
    let raw_path = db
        .read(move |conn| {
            Ok(match message_id {
                Some(id) => repo::messages::get_row(conn, id)?
                    .filter(|row| row.account_id == account_id)
                    .and_then(|row| row.raw_path),
                None => None,
            })
        })
        .await?
        .ok_or_else(|| {
            crate::nntp::permanent(
                "the article being replaced is not stored for this account; send from the account that posted it",
            )
        })?;
    let raw = crate::vault::read_async(&raw_path)
        .await
        .map_err(|error| CoreError::Other(format!("the article being replaced: {error}")))?;
    own_article(config.clone(), &raw)
        .map(|article| article.target)
        .map_err(crate::nntp::permanent)
}

/// Removes every local copy of an article (the Sent copy and the one read back
/// from the group) and returns the threads that changed.
pub(crate) async fn delete_local_copies(
    db: &Db,
    account_id: i64,
    target: &str,
) -> Result<Vec<i64>> {
    // Stored with or without the angle brackets, depending on where it came from.
    let target_id = target.to_owned();
    let bare_id = target.trim_matches(['<', '>']).to_owned();
    db.write(move |conn| {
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
    .await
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
