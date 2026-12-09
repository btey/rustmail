//! A message made from what `Sync` says about it, for servers that cannot
//! hand out the original MIME (`Body` of type 4). The result is an ordinary
//! message (headers, text and/or HTML, attachments), but not the server's
//! original: its `Received` chain, its own `Message-ID` and unusual headers
//! are not there. The `Message-ID` is made from the account and the item, so
//! it stays the same every time the message is read.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// One attachment to put into the message.
#[derive(Debug, Clone)]
pub struct Part {
    pub name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub content_id: Option<String>,
    pub inline: bool,
}

/// What the rebuilt message says.
#[derive(Debug, Clone, Default)]
pub struct Fields<'a> {
    pub message_id: &'a str,
    pub from: &'a str,
    pub to: &'a str,
    pub cc: &'a str,
    pub reply_to: &'a str,
    pub subject: &'a str,
    pub importance: crate::mime::MailImportance,
    pub date_ms: Option<i64>,
    pub text: Option<&'a str>,
    pub html: Option<&'a str>,
    pub parts: &'a [Part],
}

fn clean(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn encode_word(text: &str) -> String {
    let text = clean(text);
    if text.is_ascii() {
        return text;
    }
    format!("=?UTF-8?B?{}?=", STANDARD.encode(text.as_bytes()))
}

/// Split an address list at commas that are not inside quotes or `<>`.
fn split_addresses(list: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let (mut quoted, mut angle) = (false, false);
    for ch in list.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                current.push(ch);
            }
            '<' if !quoted => {
                angle = true;
                current.push(ch);
            }
            '>' if !quoted => {
                angle = false;
                current.push(ch);
            }
            ',' | ';' if !quoted && !angle => {
                if !current.trim().is_empty() {
                    out.push(current.trim().to_owned());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_owned());
    }
    out
}

/// An address list as a header value: display names that are not plain ASCII
/// become encoded words, the addresses themselves are left alone.
pub fn address_header(list: &str) -> String {
    split_addresses(&clean(list))
        .into_iter()
        .map(|entry| match entry.rsplit_once('<') {
            Some((name, address)) if !name.trim().is_empty() => {
                let name = name.trim().trim_matches('"').trim();
                let shown = if name.is_ascii() {
                    format!("\"{}\"", name.replace(['\\', '"'], ""))
                } else {
                    encode_word(name)
                };
                format!("{shown} <{address}")
            }
            _ => entry,
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The address of the first entry of a list (`Name <a@b>` or `a@b`).
pub fn first_address(list: &str) -> Option<String> {
    let entry = split_addresses(list).into_iter().next()?;
    let address = match entry.rsplit_once('<') {
        Some((_, rest)) => rest.trim_end_matches('>').trim().to_owned(),
        None => entry.trim().to_owned(),
    };
    address.contains('@').then_some(address)
}

fn wrapped_base64(bytes: &[u8]) -> String {
    let encoded = STANDARD.encode(bytes);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 76 * 2 + 2);
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or(""));
        out.push_str("\r\n");
    }
    out
}

fn text_part(content_type: &str, text: &str) -> String {
    format!(
        "Content-Type: {content_type}; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
        wrapped_base64(text.as_bytes())
    )
}

/// Make the message.
pub fn build(fields: &Fields<'_>) -> Vec<u8> {
    let mut out = String::new();
    let when = fields
        .date_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .unwrap_or_else(chrono::Utc::now);
    out.push_str(&format!("Date: {}\r\n", when.to_rfc2822()));
    out.push_str(&format!("Message-ID: <{}>\r\n", clean(fields.message_id)));
    if !fields.from.trim().is_empty() {
        out.push_str(&format!("From: {}\r\n", address_header(fields.from)));
    }
    if !fields.to.trim().is_empty() {
        out.push_str(&format!("To: {}\r\n", address_header(fields.to)));
    }
    if !fields.cc.trim().is_empty() {
        out.push_str(&format!("Cc: {}\r\n", address_header(fields.cc)));
    }
    if !fields.reply_to.trim().is_empty() {
        out.push_str(&format!(
            "Reply-To: {}\r\n",
            address_header(fields.reply_to)
        ));
    }
    out.push_str(&format!("Subject: {}\r\n", encode_word(fields.subject)));
    for (name, value) in fields.importance.headers() {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("MIME-Version: 1.0\r\n");

    let body = match (fields.text, fields.html) {
        (Some(text), Some(html)) => {
            let boundary = "=_alt_rustmail_eas";
            format!(
                "Content-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n\
                 --{boundary}\r\n{}--{boundary}\r\n{}--{boundary}--\r\n",
                text_part("text/plain", text),
                text_part("text/html", html)
            )
        }
        (None, Some(html)) => text_part("text/html", html),
        (Some(text), None) => text_part("text/plain", text),
        (None, None) => text_part("text/plain", ""),
    };
    if fields.parts.is_empty() {
        out.push_str(&body);
        return out.into_bytes();
    }
    let boundary = "=_mixed_rustmail_eas";
    out.push_str(&format!(
        "Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\n{body}"
    ));
    for part in fields.parts {
        let name = clean(&part.name).replace('"', "'");
        let encoded_name = encode_word(&name);
        let disposition = if part.inline { "inline" } else { "attachment" };
        out.push_str(&format!(
            "--{boundary}\r\nContent-Type: {}; name=\"{encoded_name}\"\r\n\
             Content-Transfer-Encoding: base64\r\n\
             Content-Disposition: {disposition}; filename=\"{encoded_name}\"\r\n",
            if part.mime_type.contains('/') && part.mime_type.is_ascii() {
                clean(&part.mime_type)
            } else {
                "application/octet-stream".to_owned()
            },
        ));
        if let Some(id) = part.content_id.as_deref().filter(|id| !id.is_empty()) {
            out.push_str(&format!(
                "Content-ID: <{}>\r\n",
                clean(id).trim_matches(['<', '>'])
            ));
        }
        out.push_str("\r\n");
        out.push_str(&wrapped_base64(&part.bytes));
    }
    out.push_str(&format!("--{boundary}--\r\n"));
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_lists_keep_their_addresses_and_encode_only_names() {
        let header =
            address_header("\"Zoë, A.\" <zoe@example.org>, bob@example.org, Ann <ann@x.org>");
        assert!(header.contains("<zoe@example.org>"), "{header}");
        assert!(header.contains("=?UTF-8?B?"), "{header}");
        assert!(header.contains("bob@example.org"), "{header}");
        assert!(header.contains("\"Ann\" <ann@x.org>"), "{header}");
        assert_eq!(
            first_address("Ann <ann@x.org>, b@c.d").as_deref(),
            Some("ann@x.org")
        );
        assert_eq!(first_address("nobody"), None);
    }

    #[test]
    fn a_rebuilt_message_keeps_the_importance_the_server_gave() {
        let high = build(&Fields {
            message_id: "eas.1.5-3@activesync.invalid",
            subject: "Urgent",
            importance: crate::mime::MailImportance::High,
            text: Some("now"),
            ..Fields::default()
        });
        assert_eq!(
            crate::mime::parse_message(&high)
                .unwrap()
                .headers
                .importance,
            1
        );
        let plain = build(&Fields {
            message_id: "eas.1.5-4@activesync.invalid",
            subject: "Fine",
            text: Some("later"),
            ..Fields::default()
        });
        assert_eq!(
            crate::mime::parse_message(&plain)
                .unwrap()
                .headers
                .importance,
            0
        );
    }

    #[test]
    fn a_rebuilt_message_parses_back_with_its_text_and_attachment() {
        let parts = [Part {
            name: "r\u{e9}sum\u{e9}.txt".into(),
            mime_type: "text/plain".into(),
            bytes: b"hello attachment".to_vec(),
            content_id: None,
            inline: false,
        }];
        let raw = build(&Fields {
            message_id: "eas.1.5-2@activesync.invalid",
            from: "Ann <ann@example.org>",
            to: "bob@example.org",
            subject: "Gr\u{fc}\u{df}e",
            date_ms: Some(1_700_000_000_000),
            text: Some("plain body"),
            html: Some("<p>html body</p>"),
            parts: &parts,
            ..Fields::default()
        });
        let parsed = crate::mime::parse_message(&raw).unwrap();
        assert_eq!(parsed.headers.subject, "Gr\u{fc}\u{df}e");
        assert_eq!(
            parsed.headers.message_id.as_deref(),
            Some("eas.1.5-2@activesync.invalid")
        );
        assert!(parsed.text.as_deref().unwrap().contains("plain body"));
        assert!(parsed.html.as_deref().unwrap().contains("html body"));
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(
            parsed.attachments[0].filename.as_deref(),
            Some("r\u{e9}sum\u{e9}.txt")
        );
    }
}
