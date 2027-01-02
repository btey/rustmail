//! Read receipts (RFC 8098 message disposition notifications).
//!
//! A sender can ask for one with `Disposition-Notification-To`. Rustmail never
//! answers by itself: the reader shows the request and the person chooses
//! whether to send a receipt, once per message. See
//! `db::repo::messages::receipt_offer` for when a request is offered at all.

use crate::Core;
use crate::error::{CoreError, Result};
use crate::models::{Address, MessageDetail};

/// One line of header text: control characters (which could add headers) and
/// direction overrides become spaces or vanish, and the length is bounded.
fn header_text(text: &str, max: usize) -> String {
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = crate::mime::without_bidi_controls(&text).into_owned();
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

/// The receipt for `original`, sent from `own` to `to`: a `multipart/report`
/// with a short note for people and the machine-readable disposition.
pub(crate) fn build_receipt(
    original: &MessageDetail,
    original_message_id: Option<&str>,
    own: &Address,
    to: &str,
    now: chrono::DateTime<chrono::FixedOffset>,
    message_id: &str,
) -> Vec<u8> {
    let boundary = format!(
        "=_rustmail_mdn_{}",
        message_id.trim_matches(['<', '>']).replace('@', "_")
    );
    let own_name = own
        .name
        .as_deref()
        .map(|name| header_text(name, 80))
        .filter(|name| !name.is_empty());
    let from = match own_name {
        Some(name) => format!("\"{}\" <{}>", name.replace(['"', '\\'], ""), own.email),
        None => own.email.clone(),
    };
    let subject = header_text(&original.subject, 120);
    let original_id = original_message_id
        .map(|id| header_text(id, 200))
        .filter(|id| !id.is_empty());
    let mut out = String::new();
    out.push_str(&format!("From: {from}\r\n"));
    out.push_str(&format!("To: {to}\r\n"));
    out.push_str(&format!("Subject: Read: {subject}\r\n"));
    out.push_str(&format!("Date: {}\r\n", now.to_rfc2822()));
    out.push_str(&format!("Message-ID: {message_id}\r\n"));
    if let Some(id) = &original_id {
        out.push_str(&format!("In-Reply-To: {id}\r\nReferences: {id}\r\n"));
    }
    out.push_str("Auto-Submitted: auto-replied\r\n");
    out.push_str("MIME-Version: 1.0\r\n");
    out.push_str(&format!(
        "Content-Type: multipart/report; report-type=disposition-notification;\r\n boundary=\"{boundary}\"\r\n\r\n"
    ));
    out.push_str(&format!("--{boundary}\r\n"));
    out.push_str("Content-Type: text/plain; charset=utf-8\r\n\r\n");
    out.push_str(&format!(
        "The message you sent to {} with the subject \"{}\" was displayed on {}.\r\n\r\nThis is no guarantee that the contents were read or understood.\r\n\r\n",
        own.email,
        subject,
        now.to_rfc2822()
    ));
    out.push_str(&format!("--{boundary}\r\n"));
    out.push_str("Content-Type: message/disposition-notification\r\n\r\n");
    out.push_str("Reporting-UA: rustmail; Rustmail\r\n");
    out.push_str(&format!("Final-Recipient: rfc822; {}\r\n", own.email));
    if let Some(id) = &original_id {
        out.push_str(&format!("Original-Message-ID: {id}\r\n"));
    }
    out.push_str("Disposition: manual-action/MDN-sent-manually; displayed\r\n\r\n");
    out.push_str(&format!("--{boundary}--\r\n"));
    out.into_bytes()
}

impl Core {
    /// The person chose not to answer the request: it is not offered again,
    /// and nothing is sent.
    pub async fn ignore_read_receipt(&self, message_id: i64) -> Result<()> {
        self.db
            .write(move |conn| {
                conn.execute(
                    "UPDATE messages SET receipt_state = 2 WHERE id = ?1 AND receipt_state = 0",
                    [message_id],
                )?;
                Ok(())
            })
            .await
    }

    /// Send the read receipt the sender asked for, if this message may be
    /// answered with one, and remember that it was. Sent directly (the person
    /// asked for it just now and expects a definite answer), never queued.
    pub async fn send_read_receipt(&self, message_id: i64) -> Result<()> {
        let (detail, stored_id) = self
            .db
            .read(move |conn| {
                let detail = crate::db::repo::messages::detail(conn, message_id)?;
                let stored: Option<String> = conn.query_row(
                    "SELECT message_id FROM messages WHERE id = ?1",
                    [message_id],
                    |row| row.get(0),
                )?;
                Ok((detail, stored))
            })
            .await?;
        let Some(to) = detail.receipt_to.clone() else {
            return Err(CoreError::Other(
                "no read receipt can be sent for this message".into(),
            ));
        };
        let cfg = self
            .db
            .read({
                let account_id = detail.account_id;
                move |conn| crate::db::repo::accounts::get_config(conn, account_id)
            })
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        // Answer from the address the message was sent to: a verified alias
        // must not give away the account's main address.
        let (to_list, cc_list, account_id) =
            (detail.to.clone(), detail.cc.clone(), detail.account_id);
        let addressed = self
            .db
            .read(move |conn| {
                crate::db::repo::messages::own_recipients(conn, account_id, &to_list, &cc_list)
            })
            .await?;
        let own = Address {
            name: cfg.display_name.clone(),
            email: addressed
                .first()
                .cloned()
                .unwrap_or_else(|| cfg.email.clone()),
        };
        let domain = cfg
            .email
            .split('@')
            .nth(1)
            .unwrap_or("localhost")
            .to_owned();
        let now = chrono::Local::now().fixed_offset();
        let receipt_id = {
            use rand::Rng;
            format!("<{:032x}@{}>", rand::rng().random::<u128>(), domain)
        };
        let raw = build_receipt(&detail, stored_id.as_deref(), &own, &to, now, &receipt_id);
        self.send_raw_for(&cfg, std::slice::from_ref(&to), &raw)
            .await?;
        self.db
            .write(move |conn| crate::db::repo::messages::mark_receipt_sent(conn, message_id))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn original() -> MessageDetail {
        MessageDetail {
            id: 1,
            thread_id: 1,
            account_id: 1,
            from: Address {
                name: None,
                email: "boss@example.org".into(),
            },
            to: vec![],
            cc: vec![],
            bcc: vec![],
            subject: "Quarterly report\r\nBcc: spy@example.net \u{202e}".into(),
            date: 0,
            is_read: true,
            is_starred: false,
            is_draft: false,
            is_outgoing: false,
            snippet: String::new(),
            body_state: "cached".into(),
            text_body: None,
            html_body: None,
            automation_note: None,
            attachments: vec![],
            list_unsubscribe: None,
            list_unsubscribe_post: None,
            via: None,
            sender_verification: Default::default(),
            importance: 0,
            receipt_to: Some("boss@example.org".into()),
            returned_receipts: Vec::new(),
            send_state: None,
            send_error: None,
            server_missing: false,
        }
    }

    #[test]
    fn a_receipt_we_build_is_recognised_when_it_comes_back() {
        let own = Address {
            name: None,
            email: "bob@example.org".into(),
        };
        let now = chrono::DateTime::parse_from_rfc2822("Mon, 7 Dec 2026 10:00:00 +0000").unwrap();
        let raw = build_receipt(
            &original(),
            Some("<sent-1@example.org>"),
            &own,
            "boss@example.org",
            now,
            "<r1@example.org>",
        );
        let parsed = crate::mime::parse_message(&raw).unwrap();
        let receipt = parsed.headers.returned_receipt.expect("a receipt");
        assert_eq!(receipt.original_message_id, "sent-1@example.org");
        assert_eq!(receipt.recipient, "bob@example.org");
        assert_eq!(receipt.disposition, "displayed");
        // A receipt written by another program, with other casing and extras.
        let other = b"From: carol@example.org\r\nTo: me@example.org\r\nSubject: Read\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/report; report-type=disposition-notification; boundary=\"b\"\r\n\r\n\
--b\r\nContent-Type: text/plain\r\n\r\nRead.\r\n--b\r\n\
Content-Type: message/disposition-notification\r\n\r\n\
Reporting-UA: Other Mail\r\nOriginal-Recipient: rfc822;carol@example.org\r\nFinal-Recipient: RFC822; Carol@Example.org\r\n\
ORIGINAL-MESSAGE-ID: <sent-2@example.org>\r\nDisposition: manual-action/MDN-sent-manually; Deleted/unknown\r\n--b--\r\n";
        let parsed = crate::mime::parse_message(other).unwrap();
        let receipt = parsed.headers.returned_receipt.expect("a receipt");
        assert_eq!(receipt.recipient, "carol@example.org");
        assert_eq!(receipt.disposition, "deleted");
        // Ordinary mail and a refused receipt are not receipts.
        assert!(
            crate::mime::parse_message(b"From: a@example.org\r\n\r\nhi\r\n")
                .unwrap()
                .headers
                .returned_receipt
                .is_none()
        );
        let denied = String::from_utf8_lossy(other).replace("Deleted/unknown", "denied");
        assert!(
            crate::mime::parse_message(denied.as_bytes())
                .unwrap()
                .headers
                .returned_receipt
                .is_none()
        );
    }

    #[test]
    fn a_receipt_answers_the_message_and_cannot_be_given_extra_headers() {
        let own = Address {
            name: Some("Me \"quoted\"\r\nBcc: x@example.net".into()),
            email: "me@test.dev".into(),
        };
        let now = chrono::DateTime::parse_from_rfc2822("Mon, 7 Dec 2026 10:00:00 +0000").unwrap();
        let raw = build_receipt(
            &original(),
            Some("<orig@example.org>"),
            &own,
            "boss@example.org",
            now,
            "<r1@test.dev>",
        );
        let text = String::from_utf8(raw).unwrap();
        let (head, _) = text.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("To: boss@example.org"));
        assert!(head.contains("In-Reply-To: <orig@example.org>"));
        assert!(head.contains("Auto-Submitted: auto-replied"));
        assert!(head.contains("report-type=disposition-notification"));
        // The subject and name were one line each, so nothing was injected.
        assert!(!text.lines().any(|line| line.starts_with("Bcc:")), "{text}");
        assert!(!text.contains('\u{202e}'));
        assert!(text.contains("Disposition: manual-action/MDN-sent-manually; displayed"));
        assert!(text.contains("Original-Message-ID: <orig@example.org>"));
        assert!(text.contains("Final-Recipient: rfc822; me@test.dev"));
        assert!(text.trim_end().ends_with("--"), "{text}");
    }
}
