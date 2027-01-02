//! Redirect, as in Claws Mail: a received message goes on to someone else
//! unchanged, with `Resent-` headers (RFC 5322 3.6.6) saying who sent it on.
//! It leaves through the account's SMTP server only.

use crate::{
    Core,
    error::{CoreError, Result},
    models::{MailProtocol, Provider},
};

/// Most addresses one redirect goes to.
const MAX_RECIPIENTS: usize = 50;

/// `raw` with `Resent-` headers in front, CRLF line ends, and without the
/// `Return-Path` of the delivery it had. `Bcc` is removed when it is sent.
fn resent(raw: &[u8], from: &str, to: &[String], date: &str, message_id: &str) -> Vec<u8> {
    let mut out = format!(
        "Resent-From: {from}\r\nResent-To: {}\r\nResent-Date: {date}\r\nResent-Message-ID: <{message_id}>\r\n",
        to.join(",\r\n ")
    )
    .into_bytes();
    let (mut in_headers, mut dropping) = (true, false);
    for line in raw.split_inclusive(|byte| *byte == b'\n') {
        let text = line.strip_suffix(b"\n").unwrap_or(line);
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        if in_headers {
            if text.is_empty() {
                (in_headers, dropping) = (false, false);
            } else if !matches!(text.first(), Some(b' ' | b'\t')) {
                dropping = text.len() >= 12 && text[..12].eq_ignore_ascii_case(b"return-path:");
            }
        }
        if !dropping {
            out.extend_from_slice(text);
            if line.ends_with(b"\n") {
                out.extend_from_slice(b"\r\n");
            }
        }
    }
    out
}

impl Core {
    /// What the send guard would ask before this message goes to `to`.
    pub async fn redirect_warnings(
        &self,
        message_id: i64,
        to: Vec<String>,
    ) -> Result<Vec<crate::send_guard::GuardWarning>> {
        use crate::send_guard::GuardWarning;
        let account_id = self
            .db
            .read(move |conn| crate::db::repo::messages::detail(conn, message_id))
            .await?
            .account_id;
        let mut warnings = self
            .send_warnings(account_id, to, Vec::new(), None, None)
            .await?;
        // The others speak of replying and of encrypting, which this is not.
        warnings.retain(|warning| {
            matches!(
                warning,
                GuardWarning::Lookalike { .. } | GuardWarning::OtherAddress { .. }
            )
        });
        Ok(warnings)
    }

    /// Send the message on to `to`. Returns once the server has taken it.
    pub async fn redirect_message(&self, message_id: i64, to: Vec<String>) -> Result<()> {
        if to.is_empty() || to.len() > MAX_RECIPIENTS {
            return Err(CoreError::Smtp(format!(
                "give between 1 and {MAX_RECIPIENTS} addresses"
            )));
        }
        // These go into headers: nothing that is not plainly an address.
        if let Some(bad) = to
            .iter()
            .find(|address| address.parse::<lettre::Address>().is_err())
        {
            return Err(CoreError::Smtp(format!("bad recipient {bad:?}")));
        }
        let account_id = self
            .db
            .read(move |conn| crate::db::repo::messages::detail(conn, message_id))
            .await?
            .account_id;
        let cfg = self
            .db
            .read(move |conn| crate::db::repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound(format!("account {account_id}")))?;
        let smtp = cfg.provider != Provider::Gmail
            && matches!(
                cfg.mail_protocol,
                MailProtocol::Imap | MailProtocol::Local | MailProtocol::Pop3
            )
            && !cfg.smtp_host.trim().is_empty();
        if !smtp {
            return Err(CoreError::Smtp(
                "redirect needs an account that sends through an SMTP server".into(),
            ));
        }
        if cfg.settings.security.require_encryption {
            return Err(CoreError::Smtp(
                "this account sends only encrypted mail, and a redirected message is sent as it is"
                    .into(),
            ));
        }
        let raw = self.forwardable_original(message_id).await?;
        let domain = cfg.email.rsplit('@').next().unwrap_or("localhost");
        let raw = resent(
            &raw,
            &cfg.email,
            &to,
            &chrono::Utc::now().to_rfc2822(),
            &format!("{:032x}@{domain}", rand::random::<u128>()),
        );
        if cfg.settings.connection.pop3_before_smtp {
            crate::pop3::authorize_smtp(&self.sync_ctx(), &cfg).await?;
        }
        self.send_raw_for(&cfg, &to, &raw).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redirect_keeps_the_message_and_says_who_sent_it_on() {
        let raw = b"Return-Path: <a@example.org>\n\tfolded\nFrom: Ann <a@example.org>\nSubject: Hi\n\nReturn-Path: in the text\nBye\n";
        let sent = resent(
            raw,
            "me@example.org",
            &["x@example.org".into(), "y@example.org".into()],
            "date",
            "id@example.org",
        );
        assert_eq!(
            String::from_utf8(sent).unwrap(),
            "Resent-From: me@example.org\r\nResent-To: x@example.org,\r\n y@example.org\r\n\
             Resent-Date: date\r\nResent-Message-ID: <id@example.org>\r\n\
             From: Ann <a@example.org>\r\nSubject: Hi\r\n\r\nReturn-Path: in the text\r\nBye\r\n"
        );
    }
}
