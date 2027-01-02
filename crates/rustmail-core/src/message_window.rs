//! What a message window shows (E1): one message's header lines and its text,
//! as plain text, so that a message can be read in a window of its own beside
//! the main one.

use crate::Core;
use crate::error::Result;
use crate::models::{Address, MessageDetail};

/// The text of one message, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageText {
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    /// Milliseconds since 1970.
    pub date_ms: i64,
    pub body: String,
    /// File names, one per line.
    pub attachments: Vec<String>,
    /// Id and name of every attached file, for saving them.
    pub files: Vec<(i64, Option<String>)>,
}

/// `Name <address>` or the bare address.
fn show_address(address: &Address) -> String {
    match address
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        Some(name) => format!("{name} <{}>", address.email),
        None => address.email.clone(),
    }
}

fn show_list(addresses: &[Address]) -> String {
    addresses
        .iter()
        .map(show_address)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Most characters of the body shown in a window (a longer text is cut and
/// says so).
const MAX_BODY_CHARS: usize = 2_000_000;

/// Most of an original message shown as it is.
const MAX_ORIGINAL_BYTES: usize = 1_000_000;

/// A message exactly as received, headers included, as text that is safe to
/// show: long ones are cut and say so.
pub fn original_text(raw: &[u8]) -> String {
    let cut = &raw[..raw.len().min(MAX_ORIGINAL_BYTES)];
    let mut text: String = crate::mime::without_bidi_controls(&String::from_utf8_lossy(cut))
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    if raw.len() > MAX_ORIGINAL_BYTES {
        text.push_str("\n…");
    }
    text
}

/// The address a mailing list takes posts at, from the `List-Post` header of
/// a raw message (RFC 2369). `None` without one, or when posting is closed.
pub fn list_post_address(raw: &[u8]) -> Option<String> {
    let parsed = mail_parser::MessageParser::default().parse_headers(raw)?;
    let value = parsed.header_raw("List-Post")?;
    // `<mailto:list@example.org?subject=x> (comment)`, possibly several URIs.
    let address = value
        .split('<')
        .skip(1)
        .filter_map(|part| part.split_once('>'))
        .find_map(|(uri, _)| {
            let uri = uri.trim();
            let (scheme, rest) = uri.split_once(':')?;
            scheme
                .eq_ignore_ascii_case("mailto")
                .then(|| rest.split('?').next().unwrap_or(rest).trim())
        })?;
    // One plain address, nothing that could name more recipients.
    let (local, host) = address.split_once('@')?;
    let plain = !local.is_empty()
        && host.contains('.')
        && !host.contains('@')
        && address.len() <= 254
        && !address
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || ",;<>()\"%".contains(c));
    plain.then(|| address.to_owned())
}

/// The text a window shows for `detail`: its plain-text part, or the HTML part
/// turned into text. Control characters other than line breaks and tabs, and
/// bidirectional controls, are removed.
pub fn text_of(detail: &MessageDetail) -> MessageText {
    let raw = match (&detail.text_body, &detail.html_body) {
        (Some(text), _) if !text.trim().is_empty() => text.clone(),
        (_, Some(html)) => mail_parser::decoders::html::html_to_text(html),
        _ => detail.snippet.clone(),
    };
    let mut body: String = crate::mime::without_bidi_controls(&raw)
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    if body.chars().count() > MAX_BODY_CHARS {
        body = body.chars().take(MAX_BODY_CHARS).collect();
        body.push_str("\n…");
    }
    MessageText {
        subject: crate::mime::without_bidi_controls(&detail.subject)
            .chars()
            .filter(|c| !c.is_control())
            .collect(),
        from: show_address(&detail.from),
        to: show_list(&detail.to),
        cc: show_list(&detail.cc),
        date_ms: detail.date,
        body,
        attachments: detail
            .attachments
            .iter()
            .filter(|a| !a.is_inline)
            .filter_map(|a| a.filename.clone())
            .collect(),
        files: detail
            .attachments
            .iter()
            .filter(|a| !a.is_inline)
            .map(|a| (a.id, a.filename.clone()))
            .collect(),
    }
}

impl Core {
    /// The message as text for a window of its own (the body is loaded from
    /// the server first when it is not stored).
    pub async fn message_text(&self, message_id: i64) -> Result<MessageText> {
        let detail = self.get_body(message_id).await?;
        Ok(text_of(&detail))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_post_header_gives_one_plain_address() {
        let find = |header: &str| {
            list_post_address(format!("From: a@x.org\r\n{header}\r\n\r\nbody").as_bytes())
        };
        assert_eq!(
            find("List-Post: <mailto:team@lists.example.org?subject=hi> (moderated)"),
            Some("team@lists.example.org".into())
        );
        assert_eq!(
            find("List-Post: <https://x.org/post>, <MAILTO:t@l.org>"),
            Some("t@l.org".into())
        );
        for header in [
            "List-Post: NO (posting not allowed)",
            "List-Post: <mailto:a@x.org,b@y.org>",
            "List-Post: <mailto:a%40x@y.org>",
            "Subject: none",
        ] {
            assert_eq!(find(header), None, "{header}");
        }
        assert_eq!(original_text(b"A: 1\r\n\r\n\x1b[31mred"), "A: 1\n\n[31mred");
    }

    fn detail(text: Option<&str>, html: Option<&str>) -> MessageDetail {
        MessageDetail {
            id: 1,
            thread_id: 1,
            account_id: 1,
            from: Address {
                name: Some("Ann".into()),
                email: "ann@example.org".into(),
            },
            to: vec![Address {
                name: None,
                email: "bob@example.org".into(),
            }],
            cc: vec![],
            bcc: vec![],
            subject: "Hi".into(),
            date: 0,
            is_read: true,
            is_starred: false,
            is_draft: false,
            is_outgoing: false,
            snippet: "a snippet".into(),
            body_state: "full".into(),
            text_body: text.map(str::to_owned),
            html_body: html.map(str::to_owned),
            automation_note: None,
            attachments: vec![],
            list_unsubscribe: None,
            list_unsubscribe_post: None,
            via: None,
            sender_verification: crate::models::SenderVerification::None,
            importance: 0,
            receipt_to: None,
            returned_receipts: vec![],
            send_state: None,
            send_error: None,
            server_missing: false,
        }
    }

    #[test]
    fn the_text_part_is_used_and_html_becomes_text_without_odd_characters() {
        let plain = text_of(&detail(
            Some("Hello\u{202e}\u{7}\nworld\tnow"),
            Some("<p>ignored</p>"),
        ));
        assert_eq!(plain.body, "Hello\nworld\tnow");
        let from_html = text_of(&detail(None, Some("<p>One</p><p>Two <b>bold</b></p>")));
        assert!(
            from_html.body.contains("One") && from_html.body.contains("Two bold"),
            "{}",
            from_html.body
        );
        assert!(!from_html.body.contains('<'));
        let snippet_only = text_of(&detail(Some("  \n"), None));
        assert_eq!(snippet_only.body, "a snippet");
        assert_eq!(snippet_only.from, "Ann <ann@example.org>");
        assert_eq!(snippet_only.to, "bob@example.org");
    }

    #[test]
    fn a_huge_body_is_cut_and_says_so() {
        let big = "x".repeat(MAX_BODY_CHARS + 50);
        let shown = text_of(&detail(Some(&big), None));
        assert!(shown.body.ends_with("\n…") && shown.body.chars().count() <= MAX_BODY_CHARS + 2);
    }
}
