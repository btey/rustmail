//! MIME parsing (mail-parser), HTML sanitization (ammonia), and outgoing
//! message construction (mail-builder).

use crate::error::{CoreError, Result};
use crate::models::{Address, SenderVerification};
use mail_parser::MimeHeaders;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};

pub mod flowed;
mod quote_style;

/// Retains our submission identity when a provider replaces Message-ID.
pub const SUBMISSION_ID_HEADER: &str = "X-Rustmail-Submission-ID";

#[derive(Debug, Clone, Default)]
pub struct ParsedHeaders {
    pub message_id: Option<String>,
    pub submission_id: Option<String>,
    pub subject: String,
    pub from: Option<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    /// Where the sender wants answers, when not `from`.
    pub reply_to: Vec<Address>,
    pub date_ms: Option<i64>,
    pub references: Vec<String>,
    pub is_automated: bool,
    /// What the sender marked: 0 normal, 1 high, 2 low (see `MailImportance`).
    pub importance: i64,
    /// Address a read receipt was asked for (Disposition-Notification-To).
    pub receipt_to: Option<String>,
    /// Raw List-Unsubscribe header value, e.g. "<https://…>, <mailto:…>".
    pub list_unsubscribe: Option<String>,
    /// Raw List-Unsubscribe-Post header value; "List-Unsubscribe=One-Click"
    /// marks the HTTPS URI above as an RFC 8058 one-click endpoint.
    pub list_unsubscribe_post: Option<String>,
    /// The party that actually transmitted the message, when its domain does
    /// NOT align with From: (mailing lists, ESPs, send-on-behalf - and mail
    /// whose From: is spoofed). First misaligned identity out of the RFC 5322
    /// Sender:, the receiver-stamped Return-Path, and the DKIM d= domain;
    /// None when everything aligns with From:.
    pub via: Option<String>,
    /// Strongest authentication result reported by the receiving MTA.
    pub sender_verification: SenderVerification,
    /// The `authserv-id` that first field names (the host that did the
    /// checking), lower case; `None` when the field has none (some providers
    /// leave it out) or there is no field.
    pub authserv_id: Option<String>,
    /// Set when this message is a read receipt (RFC 8098) for mail sent
    /// earlier: which message, for whom, and what happened to it.
    pub returned_receipt: Option<ReturnedReceipt>,
}

/// What a read receipt that came back says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturnedReceipt {
    /// The Message-ID of the message it reports on, without angle brackets.
    pub original_message_id: String,
    /// The address it reports for.
    pub recipient: String,
    /// `displayed`, `deleted`, `dispatched` or `processed`.
    pub disposition: &'static str,
}

/// The read receipt a message is, if it is one: the
/// `message/disposition-notification` part names the message, the recipient
/// and the disposition. Receipts that say "denied" or "failed" are not kept.
fn returned_receipt(msg: &mail_parser::Message) -> Option<ReturnedReceipt> {
    for part in msg.parts.iter() {
        let Some(content_type) = part.content_type() else {
            continue;
        };
        if !content_type.ctype().eq_ignore_ascii_case("message")
            || !content_type
                .subtype()
                .is_some_and(|s| s.eq_ignore_ascii_case("disposition-notification"))
        {
            continue;
        }
        let body = String::from_utf8_lossy(part.contents());
        let (mut original, mut recipient, mut disposition) = (None, None, None);
        for line in body.lines().take(64) {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "original-message-id" => {
                    original = Some(value.trim_matches(|c| c == '<' || c == '>').to_owned());
                }
                "final-recipient" | "original-recipient" if recipient.is_none() => {
                    recipient = value
                        .split_once(';')
                        .map(|(_, address)| address.trim().to_owned())
                        .filter(|address| address.contains('@'));
                }
                "disposition" => {
                    let action = value.rsplit_once(';').map_or(value, |(_, rest)| rest);
                    let action = action
                        .split([',', '/'])
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase();
                    disposition = ["displayed", "deleted", "dispatched", "processed"]
                        .into_iter()
                        .find(|known| *known == action);
                }
                _ => {}
            }
        }
        let original = original.filter(|id| !id.is_empty() && id.len() <= 998)?;
        return Some(ReturnedReceipt {
            original_message_id: original,
            recipient: recipient.filter(|r| r.len() <= 320)?,
            disposition: disposition?,
        });
    }
    None
}

#[derive(Debug, Clone)]
pub struct ParsedAttachment {
    pub part_id: String,
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub size: i64,
    pub content_id: Option<String>,
    pub is_inline: bool,
}

/// Schema version written into `messages.mime_plan_json`.
/// Bumped to 3 when `is_inline` stopped treating a bare Content-ID as proof of
/// an embedded part: plans stored under the old rule are rebuilt on demand.
pub const MIME_PLAN_VERSION: u8 = 3;

/// A compact, serializable description of the IMAP sections needed to make a
/// message readable without downloading unrelated attachment bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MimePlan {
    pub version: u8,
    #[serde(default)]
    pub text_sections: Vec<PlannedTextSection>,
    #[serde(default)]
    pub attachments: Vec<PlannedAttachment>,
}

impl Default for MimePlan {
    fn default() -> Self {
        Self {
            version: MIME_PLAN_VERSION,
            text_sections: Vec::new(),
            attachments: Vec::new(),
        }
    }
}

impl MimePlan {
    /// IMAP section identifiers safe to pass to [`crate::imap::fetch_content_sections`].
    pub fn text_section_ids(&self) -> Vec<String> {
        self.text_sections
            .iter()
            .map(|part| part.section.clone())
            .collect()
    }

    /// The paperclip signal deliberately excludes embedded CID images.
    pub fn has_file_attachments(&self) -> bool {
        self.attachments.iter().any(|part| !part.is_inline)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextSectionKind {
    Plain,
    Html,
    Calendar,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedTextSection {
    /// Numeric IMAP BODY section, for example `1` or `2.1`.
    pub section: String,
    pub kind: TextSectionKind,
    pub mime_type: String,
    pub charset: Option<String>,
    pub transfer_encoding: String,
    /// Encoded octet count reported by BODYSTRUCTURE.
    pub size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedAttachment {
    /// Numeric IMAP BODY section, for example `2` or `3.1`.
    pub section: String,
    pub filename: Option<String>,
    pub mime_type: String,
    pub size: u32,
    pub content_id: Option<String>,
    pub is_inline: bool,
    pub transfer_encoding: String,
}

/// `text` without Unicode's bidirectional controls (its `Bidi_Control`
/// characters). They make a name read as something else, with a
/// right-to-left override `invoice_\u{202E}fdp.exe` shows as
/// `invoice_exe.pdf`. Right-to-left names read the same without them, since
/// the bidirectional algorithm orders their letters by itself. Joiners stay,
/// as Persian text and emoji need them.
pub fn without_bidi_controls(text: &str) -> std::borrow::Cow<'_, str> {
    fn is_bidi_control(c: char) -> bool {
        matches!(
            c,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
    }
    if text.contains(is_bidi_control) {
        text.chars()
            .filter(|&c| !is_bidi_control(c))
            .collect::<String>()
            .into()
    } else {
        text.into()
    }
}

/// A sender's or recipient's display name the way it is stored: without
/// bidirectional controls, which could make a name read as another, and with
/// the spaces around it trimmed. `None` when nothing is left.
pub(crate) fn display_name(name: &str) -> Option<String> {
    Some(without_bidi_controls(name).trim().to_owned()).filter(|name| !name.is_empty())
}

/// Decode RFC 2047 encoded-words (`=?charset?enc?text?=`) embedded in a header
/// parameter value. IMAP BODYSTRUCTURE hands back `name`/`filename` parameters
/// verbatim, and many mailers place encoded-words there (even though RFC 2231
/// is the standard mechanism for non-ASCII parameters), so an attachment can
/// arrive named `=?utf-8?B?R2nhuqNp...?=`. Full-message parsing goes through
/// mail-parser, which already decodes these; this covers the BODYSTRUCTURE-only
/// path. Plain text and unrecognized tokens pass through unchanged, so this is
/// idempotent and safe to also apply when reading rows synced before the fix.
pub(crate) fn decode_encoded_words(value: &str) -> String {
    use mail_parser::parsers::MessageStream;

    // Cheap reject: no encoded-word can exist without this marker.
    if !value.contains("=?") {
        return value.to_string();
    }

    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut cursor = 0; // start of the plain-text run not yet copied to `out`
    let mut i = 0;
    // End index of the previously decoded encoded-word; RFC 2047 §6.2 says the
    // linear whitespace separating two adjacent encoded-words is not part of
    // the decoded text and must be dropped.
    let mut prev_word_end: Option<usize> = None;

    while i + 1 < bytes.len() {
        if bytes[i] == b'='
            && bytes[i + 1] == b'?'
            && let Some(end) = encoded_word_end(bytes, i)
        {
            // The decoder expects the stream positioned just past the
            // leading `=`, i.e. `?charset?enc?text?=`.
            if let Some(decoded) = MessageStream::new(&bytes[i + 1..end]).decode_rfc2047() {
                let gap = &value[cursor..i];
                if !(prev_word_end == Some(cursor) && gap.trim().is_empty()) {
                    out.push_str(gap);
                }
                out.push_str(&decoded);
                cursor = end;
                prev_word_end = Some(end);
                i = end;
                continue;
            }
        }
        i += 1;
    }

    out.push_str(&value[cursor..]);
    out
}

/// Byte index just past the closing `?=` of the encoded-word starting at
/// `start` (where `bytes[start..]` begins with `=?`), or None if malformed.
fn encoded_word_end(bytes: &[u8], start: usize) -> Option<usize> {
    let charset_end = find_byte(bytes, start + 2, b'?')?; // charset ... `?`
    let encoding_end = find_byte(bytes, charset_end + 1, b'?')?; // encoding ... `?`
    // Encoded-text never contains a literal `?` (Q-encoding escapes it as `=3F`,
    // the Base64 alphabet excludes it), so the next `?` is the terminator.
    let terminator = find_byte(bytes, encoding_end + 1, b'?')?;
    (bytes.get(terminator + 1) == Some(&b'=')).then_some(terminator + 2)
}

fn find_byte(bytes: &[u8], from: usize, target: u8) -> Option<usize> {
    bytes
        .get(from..)?
        .iter()
        .position(|&b| b == target)
        .map(|offset| from + offset)
}

/// Build the selective-fetch plan directly from an IMAP BODYSTRUCTURE tree.
/// Only readable body parts (plain text, HTML, and calendars) enter
/// `text_sections`; PDFs, images, and other files are descriptors only.
pub fn plan_bodystructure(bs: &async_imap::imap_proto::BodyStructure<'_>) -> MimePlan {
    use async_imap::imap_proto::{BodyContentCommon, BodyContentSinglePart, BodyStructure};

    fn param<'a>(params: &'a async_imap::imap_proto::BodyParams<'_>, key: &str) -> Option<&'a str> {
        params.as_ref().and_then(|items| {
            items
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .map(|(_, value)| value.as_ref())
        })
    }

    fn encoding(value: &async_imap::imap_proto::ContentEncoding<'_>) -> String {
        use async_imap::imap_proto::ContentEncoding;
        match value {
            ContentEncoding::SevenBit => "7bit".into(),
            ContentEncoding::EightBit => "8bit".into(),
            ContentEncoding::Binary => "binary".into(),
            ContentEncoding::Base64 => "base64".into(),
            ContentEncoding::QuotedPrintable => "quoted-printable".into(),
            ContentEncoding::Other(value) => value.to_ascii_lowercase(),
        }
    }

    fn section(path: &[u32]) -> String {
        if path.is_empty() {
            "1".into()
        } else {
            use std::fmt::Write;
            let mut section = String::new();
            for (index, number) in path.iter().enumerate() {
                if index > 0 {
                    section.push('.');
                }
                write!(&mut section, "{number}").expect("writing to a String cannot fail");
            }
            section
        }
    }

    fn add_single(
        common: &BodyContentCommon<'_>,
        other: &BodyContentSinglePart<'_>,
        path: &[u32],
        plan: &mut MimePlan,
    ) {
        let section = section(path);
        let mut mime_type = format!("{}/{}", common.ty.ty, common.ty.subtype);
        mime_type.make_ascii_lowercase();
        let filename = common
            .disposition
            .as_ref()
            .and_then(|value| param(&value.params, "filename"))
            .or_else(|| param(&common.ty.params, "name"))
            .map(decode_encoded_words);
        let disposition = common.disposition.as_ref().map(|value| value.ty.as_ref());
        let explicit_attachment = disposition
            .is_some_and(|value| value.eq_ignore_ascii_case("attachment"))
            || filename.is_some();
        let content_id = other.id.as_ref().map(|value| normalize_cid(value));
        // A Content-ID alone does not make a part inline: Gmail and Exchange
        // stamp one on every part, including ordinary file attachments, so
        // trusting it hid real attachments (no paperclip, no footer chip).
        // An explicit disposition is authoritative; the Content-ID is only a
        // fallback for parts that declare no disposition at all.
        let is_inline = match disposition {
            Some(value) if value.eq_ignore_ascii_case("attachment") => false,
            Some(value) if value.eq_ignore_ascii_case("inline") => true,
            _ => content_id.is_some(),
        };

        let kind = if mime_type == "text/plain" {
            Some(TextSectionKind::Plain)
        } else if mime_type == "text/html" {
            Some(TextSectionKind::Html)
        } else if mime_type == "text/calendar" {
            Some(TextSectionKind::Calendar)
        } else {
            None
        };

        // A named text file is an attachment, not the message body. Calendar
        // files are the exception: they are fetched for event extraction and
        // also remain visible as an attachment.
        if let Some(kind) =
            kind.filter(|kind| !explicit_attachment || matches!(kind, TextSectionKind::Calendar))
        {
            plan.text_sections.push(PlannedTextSection {
                section: section.clone(),
                kind,
                mime_type: mime_type.clone(),
                charset: param(&common.ty.params, "charset").map(str::to_owned),
                transfer_encoding: encoding(&other.transfer_encoding),
                size: other.octets,
            });
        }

        let is_non_body_part = !mime_type.starts_with("text/") || explicit_attachment;
        if is_non_body_part || (mime_type == "text/calendar" && explicit_attachment) {
            plan.attachments.push(PlannedAttachment {
                section,
                filename,
                mime_type,
                size: other.octets,
                content_id,
                is_inline,
                transfer_encoding: encoding(&other.transfer_encoding),
            });
        }
    }

    fn walk(bs: &BodyStructure<'_>, path: &mut Vec<u32>, plan: &mut MimePlan) {
        match bs {
            BodyStructure::Multipart { bodies, .. } => {
                for (index, body) in bodies.iter().enumerate() {
                    path.push((index + 1) as u32);
                    walk(body, path, plan);
                    path.pop();
                }
            }
            BodyStructure::Basic { common, other, .. }
            | BodyStructure::Text { common, other, .. } => {
                add_single(common, other, path, plan);
            }
            BodyStructure::Message { common, other, .. } => {
                // message/rfc822 is normally a forwarded-message attachment.
                // Treat it atomically; recursing would require the special
                // RFC 3501 MESSAGE section-numbering rules and would bulk-fetch
                // content the user did not ask to open.
                add_single(common, other, path, plan);
            }
        }
    }

    let mut plan = MimePlan::default();
    walk(bs, &mut Vec::new(), &mut plan);
    plan
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedTextSection {
    pub kind: TextSectionKind,
    /// Plain/calendar text, or sanitized HTML for `Html`.
    pub content: String,
}

fn section_entity(mime_header: &[u8], encoded_body: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(mime_header.len() + encoded_body.len() + 4);
    raw.extend_from_slice(mime_header);
    if !(mime_header.ends_with(b"\r\n\r\n") || mime_header.ends_with(b"\n\n")) {
        if mime_header.ends_with(b"\r\n") {
            raw.extend_from_slice(b"\r\n");
        } else if mime_header.ends_with(b"\n") {
            raw.extend_from_slice(b"\n");
        } else {
            raw.extend_from_slice(b"\r\n\r\n");
        }
    }
    raw.extend_from_slice(encoded_body);
    raw
}

/// Does the decoded output still read as raw quoted-printable? Counts
/// `=XX` escapes (uppercase hex, as QP mandates); legitimate prose rarely
/// has more than a couple.
fn qp_artifact_count(content: &str) -> usize {
    let bytes = content.as_bytes();
    let mut count = 0;
    let mut i = 0;
    while i + 2 < bytes.len() {
        let is_hex = |b: u8| b.is_ascii_digit() || (b'A'..=b'F').contains(&b);
        if bytes[i] == b'=' && is_hex(bytes[i + 1]) && is_hex(bytes[i + 2]) {
            count += 1;
            i += 3;
        } else {
            i += 1;
        }
    }
    count
}

/// Conservatively identify cached text that still contains a transfer-encoded
/// quoted-printable body. The threshold intentionally matches selective
/// decoding's repair gate: isolated `=XX` strings are common in legitimate
/// prose, while eight escapes strongly indicate an undecoded MIME part.
pub fn looks_like_undecoded_quoted_printable(content: &str) -> bool {
    qp_artifact_count(content) >= 8
}

/// Quoted-printable decoding that never fails: valid `=XX` escapes decode,
/// soft line breaks (`=` + optional transport padding + line end) vanish,
/// and anything malformed passes through literally. Mail gateways that
/// splice disclaimers into bodies (Exchange transport rules) routinely
/// produce QP that strict decoders refuse.
fn lenient_qp_decode(input: &[u8]) -> Vec<u8> {
    let hex = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'A'..=b'F' => Some(b - b'A' + 10),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] != b'=' {
            out.push(input[i]);
            i += 1;
            continue;
        }
        // Soft break: '=' then optional spaces/tabs, then CRLF or LF.
        let mut j = i + 1;
        while j < input.len() && (input[j] == b' ' || input[j] == b'\t') {
            j += 1;
        }
        if input.get(j) == Some(&b'\r') && input.get(j + 1) == Some(&b'\n') {
            i = j + 2;
            continue;
        }
        if input.get(j) == Some(&b'\n') {
            i = j + 1;
            continue;
        }
        if let (Some(high), Some(low)) = (
            input.get(i + 1).copied().and_then(hex),
            input.get(i + 2).copied().and_then(hex),
        ) {
            out.push(high * 16 + low);
            i += 3;
            continue;
        }
        out.push(b'=');
        i += 1;
    }
    out
}

/// The fetched header block with any Content-Transfer-Encoding lines (and
/// their folded continuations) replaced by `8bit` - for re-parsing a body
/// whose transfer encoding we have already undone by hand.
fn header_with_8bit_cte(
    mime_header: &[u8],
    kind: TextSectionKind,
    declared_mime_type: Option<&str>,
    declared_charset: Option<&str>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(mime_header.len() + 40);
    let mut dropping = false;
    for line in mime_header.split_inclusive(|&b| b == b'\n') {
        let is_continuation = line.first().is_some_and(|&b| b == b' ' || b == b'\t');
        if dropping && is_continuation {
            continue;
        }
        dropping = line
            .len()
            .checked_sub(26)
            .is_some_and(|_| line[..26].eq_ignore_ascii_case(b"content-transfer-encoding:"));
        if !dropping {
            out.extend_from_slice(line);
        }
    }
    while out.ends_with(b"\r\n") || out.ends_with(b"\n") {
        let cut = if out.ends_with(b"\r\n") { 2 } else { 1 };
        out.truncate(out.len() - cut);
    }
    if !out.is_empty() {
        out.extend_from_slice(b"\r\n");
    }
    let has_content_type = out
        .windows(b"content-type:".len())
        .any(|window| window.eq_ignore_ascii_case(b"content-type:"));
    if !has_content_type {
        let default_mime = match kind {
            TextSectionKind::Plain => "text/plain",
            TextSectionKind::Html => "text/html",
            TextSectionKind::Calendar => "text/calendar",
        };
        let mime_type = declared_mime_type.unwrap_or(default_mime);
        let charset = declared_charset.unwrap_or("utf-8");
        out.extend_from_slice(
            format!("Content-Type: {mime_type}; charset=\"{charset}\"\r\n").as_bytes(),
        );
    }
    out.extend_from_slice(b"Content-Transfer-Encoding: 8bit\r\n\r\n");
    out
}

fn header_declares_qp(mime_header: &[u8]) -> bool {
    mime_header
        .windows(b"quoted-printable".len())
        .any(|window| window.eq_ignore_ascii_case(b"quoted-printable"))
}

fn header_declares_base64(mime_header: &[u8]) -> bool {
    String::from_utf8_lossy(mime_header).lines().any(|line| {
        const PREFIX: &str = "content-transfer-encoding:";
        line.get(..PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
            && line
                .get(PREFIX.len()..)
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("base64"))
    })
}

fn decode_base64_transfer(input: &[u8]) -> Option<Vec<u8>> {
    use base64::Engine;

    let compact = if input.iter().any(u8::is_ascii_whitespace) {
        std::borrow::Cow::Owned(
            input
                .iter()
                .copied()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect::<Vec<_>>(),
        )
    } else {
        std::borrow::Cow::Borrowed(input)
    };
    if compact.is_empty() {
        return Some(Vec::new());
    }
    base64::engine::general_purpose::STANDARD
        .decode(&compact)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&compact))
        .ok()
}

fn decoded_looks_like_html(decoded: &[u8]) -> bool {
    let decoded = decoded.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(decoded);
    let start = decoded
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(decoded.len());
    let probe = &decoded[start..decoded.len().min(start.saturating_add(1024))];
    let starts_with = |prefix: &[u8]| {
        probe
            .get(..prefix.len())
            .is_some_and(|value| value.eq_ignore_ascii_case(prefix))
    };
    [
        b"<!doctype html".as_slice(),
        b"<html",
        b"<head",
        b"<body",
        b"<meta",
        b"<style",
    ]
    .into_iter()
    .any(starts_with)
        || (starts_with(b"<?xml")
            && probe
                .windows(b"<html".len())
                .any(|value| value.eq_ignore_ascii_case(b"<html")))
}

fn decoded_looks_like_calendar(decoded: &[u8]) -> bool {
    let decoded = decoded.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(decoded);
    let start = decoded
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(decoded.len());
    decoded[start..]
        .get(..15)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"BEGIN:VCALENDAR"))
}

fn decoded_matches_kind(kind: TextSectionKind, decoded: &[u8]) -> bool {
    match kind {
        TextSectionKind::Html => decoded_looks_like_html(decoded),
        TextSectionKind::Calendar => decoded_looks_like_calendar(decoded),
        // Plain text can legitimately be a Base64 token, so never infer its
        // transfer encoding without BODYSTRUCTURE or a MIME header.
        TextSectionKind::Plain => false,
    }
}

/// Conservatively identify the bad-cache signature produced when a Base64
/// HTML part was stored literally. Intended for a one-shot recovery scan that
/// resets matching cached rows to `body_state = 'none'` for selective refetch.
pub fn looks_like_base64_encoded_html(content: &str) -> bool {
    if content.len() < 32 || content.as_bytes().contains(&b'<') {
        return false;
    }
    decode_base64_transfer(content.as_bytes())
        .is_some_and(|decoded| decoded_looks_like_html(&decoded))
}

/// Decode transfer encoding and charset for one fetched text MIME entity.
/// HTML is sanitized through the same allow-list as full-message parsing.
///
/// `declared_encoding` is the BODYSTRUCTURE's transfer encoding for the part.
/// It backstops gateway-mangled mail (Exchange disclaimer banners and the
/// like), where the part's own header and body drift out of sync: if the part
/// is quoted-printable by either account and the parsed output still reads as
/// raw QP, the body is decoded leniently by hand and re-parsed for charset.
pub fn decode_text_section(
    kind: TextSectionKind,
    declared_encoding: Option<&str>,
    mime_header: &[u8],
    encoded_body: &[u8],
) -> Result<DecodedTextSection> {
    decode_text_section_inner(
        kind,
        declared_encoding,
        None,
        None,
        mime_header,
        encoded_body,
    )
}

/// Decode a fetched text part using the complete BODYSTRUCTURE plan as the
/// authoritative fallback when Outlook omits `BODY[section.MIME]` or returns
/// it without Content-Transfer-Encoding.
pub fn decode_planned_text_section(
    planned: &PlannedTextSection,
    mime_header: &[u8],
    encoded_body: &[u8],
) -> Result<DecodedTextSection> {
    decode_text_section_inner(
        planned.kind,
        Some(&planned.transfer_encoding),
        Some(&planned.mime_type),
        planned.charset.as_deref(),
        mime_header,
        encoded_body,
    )
}

fn parse_text_entity(mime_header: &[u8], body: &[u8]) -> Result<String> {
    let raw = section_entity(mime_header, body);
    let msg = mail_parser::MessageParser::default()
        .parse(&raw)
        .ok_or_else(|| CoreError::Mime("unparseable MIME section".into()))?;
    let root = msg.root_part();
    let text = root
        .text_contents()
        .map(std::borrow::Cow::Borrowed)
        .unwrap_or_else(|| String::from_utf8_lossy(root.contents()));
    // A format=flowed part (RFC 3676) has each paragraph back on one line.
    Ok(flowed::Format::of(root.content_type())
        .read(&text)
        .into_owned())
}

/// The text of `message`'s first text body, as `body_text(0)` gives it, with
/// a format=flowed part's paragraphs each back on one line (RFC 3676).
pub(crate) fn first_body_text(message: &mail_parser::Message<'_>) -> Option<String> {
    let text = message.body_text(0)?;
    let format = message.text_part(0).map_or(flowed::Format::Fixed, |part| {
        flowed::Format::of(part.content_type())
    });
    Some(format.read(&text).into_owned())
}

fn decode_text_section_inner(
    kind: TextSectionKind,
    declared_encoding: Option<&str>,
    declared_mime_type: Option<&str>,
    declared_charset: Option<&str>,
    mime_header: &[u8],
    encoded_body: &[u8],
) -> Result<DecodedTextSection> {
    let base64_declared = header_declares_base64(mime_header)
        || declared_encoding.is_some_and(|value| value.eq_ignore_ascii_case("base64"));
    let decoded_base64 = if base64_declared {
        Some(
            decode_base64_transfer(encoded_body)
                .ok_or_else(|| CoreError::Mime("invalid Base64 selective MIME section".into()))?,
        )
    } else {
        // Legacy callers may not yet pass BODYSTRUCTURE metadata. Infer only
        // strong structured signatures; never guess for arbitrary plain text.
        decode_base64_transfer(encoded_body).filter(|decoded| decoded_matches_kind(kind, decoded))
    };

    let mut content = if let Some(decoded) = decoded_base64.as_deref() {
        let fixed_header =
            header_with_8bit_cte(mime_header, kind, declared_mime_type, declared_charset);
        parse_text_entity(&fixed_header, decoded)?
    } else {
        parse_text_entity(mime_header, encoded_body)?
    };

    let qp_declared = header_declares_qp(mime_header)
        || declared_encoding.is_some_and(|value| value.eq_ignore_ascii_case("quoted-printable"));
    if decoded_base64.is_none() && qp_declared && looks_like_undecoded_quoted_printable(&content) {
        let decoded = lenient_qp_decode(encoded_body);
        let fixed_header =
            header_with_8bit_cte(mime_header, kind, declared_mime_type, declared_charset);
        if let Ok(reparsed) = parse_text_entity(&fixed_header, &decoded) {
            content = reparsed;
        }
    }

    Ok(DecodedTextSection {
        kind,
        content: if kind == TextSectionKind::Html {
            sanitize_html(&content)
        } else {
            content
        },
    })
}

/// Decode one on-demand attachment MIME entity without parsing or retaining a
/// complete RFC 5322 message.
pub fn decode_attachment_section(mime_header: &[u8], encoded_body: &[u8]) -> Result<Vec<u8>> {
    let raw = section_entity(mime_header, encoded_body);
    let msg = parse_mail(&raw)
        .ok_or_else(|| CoreError::Mime("unparseable attachment MIME section".into()))?;
    Ok(msg.root_part().contents().to_vec())
}

#[cfg(test)]
mod selective_section_tests {
    use super::*;
    use async_imap::imap_proto::{
        BodyContentCommon, BodyContentSinglePart, BodyStructure, ContentDisposition,
        ContentEncoding, ContentType,
    };
    use std::borrow::Cow;

    fn common(
        ty: &'static str,
        subtype: &'static str,
        params: &[(&'static str, &'static str)],
        disposition: Option<(&'static str, &'static str)>,
    ) -> BodyContentCommon<'static> {
        BodyContentCommon {
            ty: ContentType {
                ty: Cow::Borrowed(ty),
                subtype: Cow::Borrowed(subtype),
                params: (!params.is_empty()).then(|| {
                    params
                        .iter()
                        .map(|(key, value)| (Cow::Borrowed(*key), Cow::Borrowed(*value)))
                        .collect()
                }),
            },
            disposition: disposition.map(|(ty, filename)| ContentDisposition {
                ty: Cow::Borrowed(ty),
                params: Some(vec![(Cow::Borrowed("filename"), Cow::Borrowed(filename))]),
            }),
            language: None,
            location: None,
        }
    }

    fn other(
        id: Option<&'static str>,
        transfer_encoding: ContentEncoding<'static>,
        octets: u32,
    ) -> BodyContentSinglePart<'static> {
        BodyContentSinglePart {
            id: id.map(Cow::Borrowed),
            md5: None,
            description: None,
            transfer_encoding,
            octets,
        }
    }

    fn text(
        subtype: &'static str,
        params: &[(&'static str, &'static str)],
        disposition: Option<(&'static str, &'static str)>,
        encoding: ContentEncoding<'static>,
        octets: u32,
    ) -> BodyStructure<'static> {
        BodyStructure::Text {
            common: common("text", subtype, params, disposition),
            other: other(None, encoding, octets),
            lines: 1,
            extension: None,
        }
    }

    fn basic(
        ty: &'static str,
        subtype: &'static str,
        disposition: Option<(&'static str, &'static str)>,
        id: Option<&'static str>,
        octets: u32,
    ) -> BodyStructure<'static> {
        BodyStructure::Basic {
            common: common(ty, subtype, &[], disposition),
            other: other(id, ContentEncoding::Base64, octets),
            extension: None,
        }
    }

    #[test]
    fn bodystructure_plan_fetches_only_readable_sections() {
        let structure = BodyStructure::Multipart {
            common: common("multipart", "mixed", &[], None),
            bodies: vec![
                BodyStructure::Multipart {
                    common: common("multipart", "alternative", &[], None),
                    bodies: vec![
                        text(
                            "plain",
                            &[("charset", "iso-8859-1")],
                            None,
                            ContentEncoding::QuotedPrintable,
                            20,
                        ),
                        text("html", &[], None, ContentEncoding::Base64, 40),
                    ],
                    extension: None,
                },
                text(
                    "calendar",
                    &[("charset", "utf-8")],
                    Some(("attachment", "invite.ics")),
                    ContentEncoding::EightBit,
                    80,
                ),
                basic(
                    "image",
                    "png",
                    Some(("inline", "logo.png")),
                    Some("<logo@cid>"),
                    100,
                ),
                basic(
                    "application",
                    "pdf",
                    Some(("attachment", "report.pdf")),
                    None,
                    5_000,
                ),
            ],
            extension: None,
        };

        let plan = plan_bodystructure(&structure);
        assert_eq!(plan.version, MIME_PLAN_VERSION);
        assert_eq!(plan.text_section_ids(), vec!["1.1", "1.2", "2"]);
        assert_eq!(
            plan.text_sections
                .iter()
                .map(|part| part.kind)
                .collect::<Vec<_>>(),
            vec![
                TextSectionKind::Plain,
                TextSectionKind::Html,
                TextSectionKind::Calendar
            ]
        );
        assert_eq!(
            plan.attachments
                .iter()
                .map(|part| (part.section.as_str(), part.is_inline))
                .collect::<Vec<_>>(),
            vec![("2", false), ("3", true), ("4", false)]
        );
        assert_eq!(plan.attachments[1].content_id.as_deref(), Some("logo@cid"));
        assert!(plan.has_file_attachments());

        let json = serde_json::to_string(&plan).unwrap();
        assert_eq!(serde_json::from_str::<MimePlan>(&json).unwrap(), plan);
    }

    #[test]
    fn content_id_does_not_make_a_disposed_attachment_inline() {
        // Gmail and Exchange stamp a Content-ID on ordinary attachments; the
        // explicit disposition decides, so the paperclip still shows.
        let structure = BodyStructure::Multipart {
            common: common("multipart", "mixed", &[], None),
            bodies: vec![
                text("plain", &[], None, ContentEncoding::SevenBit, 20),
                basic(
                    "application",
                    "vnd.openxmlformats-officedocument.wordprocessingml.document",
                    Some(("attachment", "raport.docx")),
                    Some("<f_mqkxxopb0>"),
                    1_700_000,
                ),
            ],
            extension: None,
        };

        let plan = plan_bodystructure(&structure);
        assert_eq!(plan.attachments.len(), 1);
        assert!(!plan.attachments[0].is_inline);
        assert_eq!(
            plan.attachments[0].content_id.as_deref(),
            Some("f_mqkxxopb0")
        );
        assert!(plan.has_file_attachments());
    }

    #[test]
    fn content_id_without_a_disposition_still_reads_as_inline() {
        let structure = basic("image", "png", None, Some("<logo@cid>"), 100);
        let plan = plan_bodystructure(&structure);
        assert!(plan.attachments[0].is_inline);
        assert!(!plan.has_file_attachments());
    }

    #[test]
    fn decodes_rfc2047_attachment_filename() {
        // `w6nDqQ==` is the Base64 of the UTF-8 bytes for "éé".
        let structure = basic(
            "application",
            "pdf",
            Some(("attachment", "=?utf-8?B?w6nDqQ==?=")),
            None,
            5_000,
        );
        let plan = plan_bodystructure(&structure);
        assert_eq!(plan.attachments.len(), 1);
        assert_eq!(plan.attachments[0].filename.as_deref(), Some("éé"));
    }

    #[test]
    fn decode_encoded_words_covers_common_shapes() {
        // Plain ASCII is returned untouched (fast path).
        assert_eq!(decode_encoded_words("report.pdf"), "report.pdf");
        // Base64 UTF-8.
        assert_eq!(
            decode_encoded_words("=?utf-8?b?VGjDrXMgw61zIHbDoWzDrWQgw5pURjg=?="),
            "Thís ís válíd ÚTF8"
        );
        // Quoted-printable with a non-UTF-8 charset.
        assert_eq!(
            decode_encoded_words("=?iso-8859-1?q?Olle_J=E4rnefors?="),
            "Olle Järnefors"
        );
        // Encoded-word surrounded by literal text.
        assert_eq!(
            decode_encoded_words("report-=?UTF-8?B?w6nDqQ==?=.pdf"),
            "report-éé.pdf"
        );
        // Whitespace between two adjacent encoded-words is dropped (RFC 2047 §6.2);
        // `w6k=` is the Base64 of the UTF-8 bytes for "é".
        assert_eq!(
            decode_encoded_words("=?utf-8?B?w6k=?= =?utf-8?B?w6k=?="),
            "éé"
        );
        // A malformed token is left verbatim rather than swallowing the tail.
        assert_eq!(decode_encoded_words("=?utf-8?bogus"), "=?utf-8?bogus");
    }

    #[test]
    fn decodes_charset_and_sanitizes_html_sections() {
        let plain = decode_text_section(
            TextSectionKind::Plain,
            Some("quoted-printable"),
            b"Content-Type: text/plain; charset=iso-8859-1\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n",
            b"Ol=E1 mundo",
        )
        .unwrap();
        assert_eq!(plain.content, "Ol\u{e1} mundo");

        let html = decode_text_section(
            TextSectionKind::Html,
            Some("8bit"),
            b"Content-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n",
            b"<p onclick=\"steal()\">Hello</p><script>steal()</script>",
        )
        .unwrap();
        assert!(html.content.contains("<p>Hello</p>"));
        assert!(!html.content.contains("onclick"));
        assert!(!html.content.contains("<script"));
    }

    #[test]
    fn decodes_outlook_base64_html_when_mime_header_omits_cte() {
        use base64::Engine;

        let source = b"<html>\r\n<head><title>Outlook</title></head>\r\n<body><div>Hello from Outlook</div><script>bad()</script></body></html>";
        let encoded = base64::engine::general_purpose::STANDARD.encode(source);
        assert!(encoded.starts_with("PGh0bWw+DQo8"));
        let planned = PlannedTextSection {
            section: "1".into(),
            kind: TextSectionKind::Html,
            mime_type: "text/html".into(),
            charset: Some("utf-8".into()),
            transfer_encoding: "base64".into(),
            size: encoded.len() as u32,
        };

        // Office 365 occasionally returns no BODY[1.MIME] data even though
        // BODYSTRUCTURE correctly reports BASE64. The plan must win.
        let decoded = decode_planned_text_section(&planned, b"", encoded.as_bytes()).unwrap();
        assert!(decoded.content.contains("Hello from Outlook"));
        assert!(!decoded.content.contains("PGh0bWw"));
        assert!(!decoded.content.contains("<script"));

        // Legacy callers without plan metadata remain recoverable, but only
        // because the decoded bytes carry a strong full-HTML signature.
        let inferred =
            decode_text_section(TextSectionKind::Html, None, b"", encoded.as_bytes()).unwrap();
        assert!(inferred.content.contains("Hello from Outlook"));
    }

    #[test]
    fn cached_base64_html_detection_is_conservative() {
        use base64::Engine;

        let encoded_html = base64::engine::general_purpose::STANDARD
            .encode(b"<html><body>A cached Outlook message</body></html>");
        let encoded_plain =
            base64::engine::general_purpose::STANDARD.encode(b"ordinary plain text payload");
        let encoded_meta = base64::engine::general_purpose::STANDARD
            .encode(b"<meta charset=\"utf-8\"><div>Outlook fragment</div>");
        assert!(looks_like_base64_encoded_html(&encoded_html));
        assert!(looks_like_base64_encoded_html(&encoded_meta));
        assert!(!looks_like_base64_encoded_html(&encoded_plain));
        assert!(!looks_like_base64_encoded_html(
            "<html><body>Already decoded</body></html>"
        ));
        assert!(!looks_like_base64_encoded_html("PGh0bWw+"));
    }

    #[test]
    fn recovers_gateway_mangled_quoted_printable() {
        // An Exchange-style disclaimer rewrite: the part header lost its
        // Content-Transfer-Encoding, the body kept hundreds of QP escapes,
        // and soft breaks picked up transport padding ("= " before the line
        // end). BODYSTRUCTURE still declares quoted-printable.
        let body = b"Qu=E1=BA=A3ng c=C3=A1o =E2=80=8D=E2=80=8D=E2=80=8D=E2=80=8D= \r\n=E2=80=8D=E2=80=8D=E2=80=8D=E2=80=8Dduy=E1=BB=87t"
            .to_vec();
        assert!(looks_like_undecoded_quoted_printable(
            std::str::from_utf8(&body).unwrap()
        ));
        assert!(!looks_like_undecoded_quoted_printable(
            "A legitimate short token =3D and price =20"
        ));
        let decoded = decode_text_section(
            TextSectionKind::Plain,
            Some("quoted-printable"),
            b"Content-Type: text/plain; charset=utf-8\r\n\r\n",
            &body,
        )
        .unwrap();
        assert!(decoded.content.starts_with("Qu\u{1ea3}ng c\u{e1}o"));
        assert!(decoded.content.ends_with("duy\u{1ec7}t"));
        assert!(!decoded.content.contains("=E1"));
        assert!(!decoded.content.contains("= "));
    }

    #[test]
    fn decodes_one_attachment_entity() {
        let bytes = decode_attachment_section(
            b"Content-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n\r\n",
            b"AAEC/w==",
        )
        .unwrap();
        assert_eq!(bytes, vec![0, 1, 2, 255]);
    }
}

#[derive(Debug, Clone, Default)]
pub struct ParsedBody {
    pub headers: ParsedHeaders,
    pub text: Option<String>,
    /// Sanitized HTML, safe for the native HTML renderer.
    pub html: Option<String>,
    pub snippet: String,
    pub attachments: Vec<ParsedAttachment>,
    /// Raw text of any text/calendar parts (meeting invites).
    pub calendar_parts: Vec<String>,
}

fn addr_from(a: &mail_parser::Addr) -> Option<Address> {
    a.address().map(|e| Address {
        name: a.name().and_then(display_name),
        email: e.to_string(),
    })
}

fn collect_addrs(value: Option<&mail_parser::Address>) -> Vec<Address> {
    let mut out = Vec::new();
    if let Some(addr) = value {
        match addr {
            mail_parser::Address::List(list) => {
                out.extend(list.iter().filter_map(addr_from));
            }
            mail_parser::Address::Group(groups) => {
                for g in groups {
                    out.extend(g.addresses.iter().filter_map(addr_from));
                }
            }
        }
    }
    out
}

/// Whether `url` is a `data:` URL, read the way URL parsers read it: they
/// skip spaces and control characters before it and tabs and newlines in it.
fn is_data_url(url: &str) -> bool {
    url.chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .skip_while(|c| *c <= ' ')
        .take(5)
        .map(|c| c.to_ascii_lowercase())
        .eq("data:".chars())
}

/// Whether `url` starts like a Windows network path: two separators, at least
/// one of them a backslash. Tabs, newlines and leading spaces are skipped as
/// URL parsers skip them. Plain `//host` is a protocol-relative URL, not this.
fn is_network_path(url: &str) -> bool {
    let mut chars = url
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .skip_while(|c| *c <= ' ');
    matches!(
        (chars.next(), chars.next()),
        (Some('\\'), Some('/' | '\\')) | (Some('/'), Some('\\'))
    )
}

static SANITIZER: Lazy<ammonia::Builder<'static>> = Lazy::new(|| {
    let mut b = ammonia::Builder::default();
    b.add_generic_attributes([
        "style",
        "class",
        "id",
        "align",
        "valign",
        "width",
        "height",
        "border",
        "cellpadding",
        "cellspacing",
        "bgcolor",
        "color",
        "dir",
    ])
    .add_tags([
        "html", "head", "body", "meta", "title", "table", "thead", "tbody", "tfoot", "tr", "td",
        "th", "center", "font", "img", "style",
    ])
    // Not `http-equiv`, which can refresh or redirect the page it is in.
    .add_tag_attributes("meta", ["name", "content"])
    .add_tag_attributes("img", ["src", "alt", "width", "height"])
    .add_tag_attributes("font", ["face", "size", "color"])
    .add_tag_attributes("a", ["href", "title"])
    // `data:` is for pictures a message carries. As a link target it is a page
    // the message wrote, shown at an address that names no site, so links keep
    // their text and lose such targets. A value that starts with two path
    // separators of different kinds is a Windows network share (`\\host\share`
    // or `/\host`), which Windows would open and sign in to, so it goes too
    // from both links and pictures. Ammonia takes one attribute filter.
    .attribute_filter(|_element, attribute, value| {
        let keep = match attribute {
            "href" => !is_data_url(value) && !is_network_path(value),
            "src" => !is_network_path(value),
            _ => true,
        };
        keep.then_some(std::borrow::Cow::Borrowed(value))
    })
    .url_schemes(std::collections::HashSet::from([
        "http", "https", "mailto", "tel", "cid", "data",
    ]))
    // CSS is needed by the native Blitz renderer for email typography and
    // layout. It is still inert here because executable script content stays
    // stripped and the renderer does not execute HTML.
    .clean_content_tags(std::collections::HashSet::from(["script"]))
    .link_rel(Some("noopener noreferrer"));
    b
});

/// Deepest element nesting the sanitizer is given. html5ever scans its stack of
/// open elements for every `<div>`, so a message that opens 200 000 of them
/// took about 90 seconds; real mail nests a few hundred levels at most.
const MAX_HTML_NESTING: usize = 1000;

/// Elements that are void or whose end tag is routinely left out. They are not
/// counted as nesting, so an old page of unclosed `<p>` or `<li>` is kept whole.
const NOT_COUNTED_AS_NESTING: &[&str] = &[
    "area", "base", "br", "col", "colgroup", "dd", "dt", "embed", "hr", "img", "input", "li",
    "link", "meta", "optgroup", "option", "p", "param", "source", "tbody", "td", "tfoot", "th",
    "thead", "tr", "track", "wbr",
];

/// Cut the document where element nesting passes [`MAX_HTML_NESTING`]; what
/// follows is dropped, and the sanitizer closes what was opened.
fn limit_html_nesting(html: &str) -> &str {
    let bytes = html.as_bytes();
    let mut depth = 0usize;
    let mut cursor = 0;
    while let Some(relative) = bytes
        .get(cursor..)
        .and_then(|rest| rest.iter().position(|&b| b == b'<'))
    {
        let start = cursor + relative;
        let rest = &html[start..];
        if rest.starts_with("<!--") {
            match rest.find("-->") {
                Some(end) => cursor = start + end + 3,
                None => return html,
            }
            continue;
        }
        let closing = rest.as_bytes().get(1) == Some(&b'/');
        let name_start = start + 1 + usize::from(closing);
        let name_len = bytes.get(name_start..).map_or(0, |tail| {
            tail.iter()
                .take_while(|b| b.is_ascii_alphanumeric())
                .count()
        });
        if name_len == 0 {
            cursor = start + 1;
            continue;
        }
        let name = html[name_start..name_start + name_len].to_ascii_lowercase();
        let Some(end) = html_tag_end(html, start) else {
            return html;
        };
        cursor = end + 1;
        if NOT_COUNTED_AS_NESTING.contains(&name.as_str()) {
            continue;
        }
        if closing {
            depth = depth.saturating_sub(1);
            continue;
        }
        depth += 1;
        if depth > MAX_HTML_NESTING {
            return &html[..start];
        }
        if name == "script" || name == "style" {
            // Raw text: tags inside are not elements.
            match find_html_tag(html, &name, cursor, true) {
                Some(at) => cursor = at,
                None => return html,
            }
        }
    }
    html
}

pub fn sanitize_html(html: &str) -> String {
    let html = limit_html_nesting(html);
    let Some(body) = html_document_section(html, "body") else {
        return SANITIZER.clean(html).to_string();
    };

    // Ammonia intentionally returns an HTML fragment. Passing it a complete
    // document therefore discards html/body attributes and unwraps the head;
    // text from metadata such as <title> then becomes visible body content.
    // Sanitize the inert head and renderable body independently, then restore
    // their semantic boundary. This also keeps class/id hooks meaningful for
    // the sanitized stylesheet without special-casing email template names.
    let head = html_document_section(html, "head")
        .map(|section| SANITIZER.clean(section.content).to_string())
        .unwrap_or_default();
    let body_content = SANITIZER.clean(body.content).to_string();
    let body_attributes = sanitize_container_attributes(body.attributes);
    let html_attributes = html_document_section(html, "html")
        .map(|section| sanitize_container_attributes(section.attributes))
        .unwrap_or_default();

    let capacity = "<html><head></head><body></body></html>".len()
        + html_attributes.len()
        + head.len()
        + body_attributes.len()
        + body_content.len();
    let mut sanitized = String::with_capacity(capacity);
    for part in [
        "<html",
        &html_attributes,
        "><head>",
        &head,
        "</head><body",
        &body_attributes,
        ">",
        &body_content,
        "</body></html>",
    ] {
        sanitized.push_str(part);
    }
    sanitized
}

#[derive(Clone, Copy)]
struct HtmlDocumentSection<'a> {
    attributes: &'a str,
    content: &'a str,
}

/// Locate one top-level HTML document element without trying to sanitize with
/// string substitution. Tag ends honor quoted attribute values, and ASCII
/// case-folding preserves byte offsets into the original UTF-8 source.
fn html_document_section<'a>(html: &'a str, tag: &str) -> Option<HtmlDocumentSection<'a>> {
    let open_start = find_html_tag(html, tag, 0, false)?;
    let open_end = html_tag_end(html, open_start)?;
    let name_end = open_start + 1 + tag.len();
    let attributes = html.get(name_end..open_end)?;

    // The html element normally encloses the whole document and its explicit
    // closing tag is optional. Its content is not used by the caller, but the
    // same representation keeps attribute extraction consistent.
    let close_start = find_html_tag(html, tag, open_end + 1, true).unwrap_or(html.len());
    let content = html.get(open_end + 1..close_start)?;
    Some(HtmlDocumentSection {
        attributes,
        content,
    })
}

fn find_html_tag(html: &str, tag: &str, from: usize, closing: bool) -> Option<usize> {
    let bytes = html.as_bytes();
    let name_offset = if closing { 2 } else { 1 };
    let mut cursor = from;
    while let Some(relative) = bytes.get(cursor..)?.iter().position(|&byte| byte == b'<') {
        let start = cursor + relative;
        let name_start = start + name_offset;
        let name_end = name_start.checked_add(tag.len())?;
        let closing_matches = !closing || bytes.get(start + 1) == Some(&b'/');
        if closing_matches
            && bytes
                .get(name_start..name_end)
                .is_some_and(|name| name.eq_ignore_ascii_case(tag.as_bytes()))
            && bytes
                .get(name_end)
                .is_none_or(|byte| *byte == b'>' || *byte == b'/' || byte.is_ascii_whitespace())
        {
            return Some(start);
        }
        cursor = start + 1;
    }
    None
}

fn html_tag_end(html: &str, start: usize) -> Option<usize> {
    let mut quote = None;
    for (relative, byte) in html.as_bytes().get(start..)?.iter().copied().enumerate() {
        match (quote, byte) {
            (None, b'\'' | b'"') => quote = Some(byte),
            (Some(active), value) if active == value => quote = None,
            (None, b'>') => return Some(start + relative),
            _ => {}
        }
    }
    None
}

/// Reuse Ammonia's attribute policy by cleaning the attributes on an allowed
/// neutral element, then transplanting the serialized safe attributes onto
/// html/body. Event handlers and other unknown attributes never pass through.
fn sanitize_container_attributes(attributes: &str) -> String {
    if attributes.trim().is_empty() {
        return String::new();
    }
    let probe = format!("<div{attributes}></div>");
    let cleaned = SANITIZER.clean(&probe).to_string();
    let Some(start) = find_html_tag(&cleaned, "div", 0, false) else {
        return String::new();
    };
    let Some(end) = html_tag_end(&cleaned, start) else {
        return String::new();
    };
    cleaned[start + 4..end].to_owned()
}

pub(crate) fn collapse_whitespace(text: &str, max_chars: Option<usize>) -> String {
    let limit = max_chars.unwrap_or(usize::MAX);
    let mut output = String::with_capacity(text.len().min(limit));
    let mut written = 0_usize;
    let mut pending_space = false;
    for character in text.chars() {
        if character.is_whitespace() {
            pending_space = !output.is_empty();
            continue;
        }
        if pending_space {
            if written == limit {
                break;
            }
            output.push(' ');
            written += 1;
            pending_space = false;
        }
        if written == limit {
            break;
        }
        output.push(character);
        written += 1;
    }
    output
}

pub fn make_snippet(text: &str) -> String {
    collapse_whitespace(text, Some(140))
}

/// Convert HTML into readable preview text before applying the normal snippet
/// length and whitespace rules. `ammonia::clean_text` is an HTML *escaper*,
/// not a tag stripper, and caused previews such as `&#10;&lt;div...`.
pub fn make_html_snippet(html: &str) -> String {
    make_snippet(&mail_parser::decoders::html::html_to_text(html))
}

/// Build a preview with the same precedence everywhere. A whitespace-only
/// plain alternative carries no useful preview, so fall back to HTML.
pub fn make_body_snippet(text: Option<&str>, html: Option<&str>) -> String {
    text.filter(|value| !value.trim().is_empty())
        .map(make_snippet)
        .or_else(|| html.map(make_html_snippet))
        .unwrap_or_default()
}

/// `src="cid:<id>"` / `src='cid:<id>'` in a body (id in group 2 or 3).
static CID_SRC: Lazy<regex::Regex> =
    Lazy::new(|| regex::Regex::new(r#"(?i)src\s*=\s*(?:"cid:([^"]+)"|'cid:([^']+)')"#).unwrap());

/// Normalize a Content-ID / `cid:` reference for matching (drop `<>` + spaces).
pub fn normalize_cid(id: &str) -> String {
    id.trim().trim_matches(|c| c == '<' || c == '>').to_string()
}

/// Normalized Content-IDs that are actually referenced by image sources.
/// Callers use this before loading attachment blobs so unrelated inline parts
/// never consume I/O or memory merely because they share the message.
pub fn referenced_cids(html: &str) -> std::collections::HashSet<String> {
    CID_SRC
        .captures_iter(html)
        .filter_map(|captures| captures.get(1).or_else(|| captures.get(2)))
        .map(|value| normalize_cid(value.as_str()))
        .collect()
}

/// Rewrite inline `src="cid:<id>"` references to `data:` URIs using `map`
/// (keyed by [`normalize_cid`]). Unknown cids are left untouched - the browser
/// still can't fetch them, but nothing else is changed.
pub fn rewrite_cid_src(html: &str, map: &std::collections::HashMap<String, String>) -> String {
    let data_for = |caps: &regex::Captures| {
        let cid = caps.get(1).or_else(|| caps.get(2))?.as_str();
        map.get(cid.trim().trim_matches(|c| c == '<' || c == '>'))
    };
    let mut capacity = html.len();
    let mut found = false;
    for caps in CID_SRC.captures_iter(html) {
        let Some(data_uri) = data_for(&caps) else {
            continue;
        };
        found = true;
        capacity = capacity
            .checked_add("src=\"\"".len())
            .and_then(|size| size.checked_add(data_uri.len()))
            .and_then(|size| size.checked_sub(caps.get(0).unwrap().len()))
            .expect("rewritten CID HTML length overflow");
    }
    if !found {
        return html.to_owned();
    }
    let mut rewritten = String::with_capacity(capacity);
    let mut offset = 0;
    for caps in CID_SRC.captures_iter(html) {
        let whole = caps.get(0).unwrap();
        rewritten.push_str(&html[offset..whole.start()]);
        if let Some(data_uri) = data_for(&caps) {
            rewritten.push_str("src=\"");
            rewritten.push_str(data_uri);
            rewritten.push('"');
        } else {
            rewritten.push_str(whole.as_str());
        }
        offset = whole.end();
    }
    rewritten.push_str(&html[offset..]);
    rewritten
}

/// Write cached CID image bytes directly into the final HTML. This avoids a
/// second set of large base64 strings while the rewritten document is built.
pub fn rewrite_cid_src_with_images(
    html: &str,
    map: &std::collections::HashMap<String, (String, Vec<u8>)>,
) -> String {
    use base64::Engine;

    let image_for = |caps: &regex::Captures| {
        let cid = caps.get(1).or_else(|| caps.get(2))?.as_str();
        map.get(cid.trim().trim_matches(|c| c == '<' || c == '>'))
    };
    let mut capacity = html.len();
    let mut found = false;
    for caps in CID_SRC.captures_iter(html) {
        let Some((mime, bytes)) = image_for(&caps) else {
            continue;
        };
        found = true;
        let encoded_len = base64::encoded_len(bytes.len(), true)
            .expect("bounded inline CID image cannot overflow base64 length");
        let replacement_len = "src=\"data:;base64,\"".len() + mime.len() + encoded_len;
        capacity = capacity
            .checked_add(replacement_len)
            .and_then(|size| size.checked_sub(caps.get(0).unwrap().len()))
            .expect("rewritten CID HTML length overflow");
    }
    if !found {
        return html.to_owned();
    }
    let mut rewritten = String::with_capacity(capacity);
    let mut offset = 0;
    for caps in CID_SRC.captures_iter(html) {
        let whole = caps.get(0).unwrap();
        rewritten.push_str(&html[offset..whole.start()]);
        if let Some((mime, bytes)) = image_for(&caps) {
            rewritten.push_str("src=\"data:");
            rewritten.push_str(mime);
            rewritten.push_str(";base64,");
            base64::engine::general_purpose::STANDARD.encode_string(bytes, &mut rewritten);
            rewritten.push('"');
        } else {
            rewritten.push_str(whole.as_str());
        }
        offset = whole.end();
    }
    rewritten.push_str(&html[offset..]);
    rewritten
}

#[cfg(test)]
mod cid_tests {
    use super::{normalize_cid, referenced_cids, rewrite_cid_src, rewrite_cid_src_with_images};
    use std::collections::HashMap;

    #[test]
    fn rewrites_known_cid_and_leaves_unknown() {
        let mut map = HashMap::new();
        map.insert(
            "logo@x".to_string(),
            "data:image/png;base64,AAAA".to_string(),
        );
        let html = r#"<img src="cid:logo@x"><img src='cid:missing@y'>"#;
        let out = rewrite_cid_src(html, &map);
        assert!(out.contains(r#"src="data:image/png;base64,AAAA""#));
        assert!(
            out.contains("cid:missing@y"),
            "unknown cid untouched: {out}"
        );
    }

    #[test]
    fn byte_rewrite_matches_string_rewrite_with_repeated_and_unknown_cids() {
        use base64::Engine;

        let mut bytes = HashMap::new();
        bytes.insert(
            "logo@x".to_string(),
            ("image/png".to_string(), vec![0, 1, 2, 255]),
        );
        let uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode([0, 1, 2, 255])
        );
        let strings = HashMap::from([("logo@x".to_string(), uri)]);
        let html = "é<img src='cid:<logo@x>'><img SRC=\"cid:logo@x\"><img src='cid:unknown'>尾";
        assert_eq!(
            rewrite_cid_src_with_images(html, &bytes),
            rewrite_cid_src(html, &strings)
        );
    }

    #[test]
    fn collects_only_cids_used_by_image_sources() {
        let cids = referenced_cids(
            r#"<a href="cid:not-an-image">x</a><img src='cid:<used@host>'><img SRC="cid:two">"#,
        );
        assert_eq!(cids.len(), 2);
        assert!(cids.contains("used@host"));
        assert!(cids.contains("two"));
    }

    #[test]
    fn matches_angle_bracketed_content_id() {
        let mut map = HashMap::new();
        map.insert(
            normalize_cid("<abc@host>"),
            "data:image/gif;base64,BBBB".to_string(),
        );
        let out = rewrite_cid_src(r#"<img src="cid:abc@host">"#, &map);
        assert!(out.contains("data:image/gif;base64,BBBB"));
    }
}

/// `d=` tag of a DKIM-Signature header (the signing domain).
static DKIM_DOMAIN: Lazy<regex::Regex> =
    Lazy::new(|| regex::Regex::new(r"(?i)\bd\s*=\s*([A-Za-z0-9._-]+)").unwrap());

/// Domain part of an email, or the input itself when it's already a bare domain.
fn domain_of(addr_or_domain: &str) -> &str {
    addr_or_domain.rsplit('@').next().unwrap_or(addr_or_domain)
}

/// Relaxed alignment (as in DMARC): equal, or one is a subdomain of the other
/// (`mailer.substack.com` aligns with `substack.com`). Case-insensitive.
fn domains_aligned(a: &str, b: &str) -> bool {
    let a = a.trim().trim_end_matches('.');
    let b = b.trim().trim_end_matches('.');
    fn subdomain(candidate: &str, parent: &str) -> bool {
        candidate
            .len()
            .checked_sub(parent.len())
            .is_some_and(|offset| {
                offset > 0
                    && candidate.as_bytes()[offset - 1] == b'.'
                    && candidate.as_bytes()[offset..].eq_ignore_ascii_case(parent.as_bytes())
            })
    }
    a.eq_ignore_ascii_case(b) || subdomain(a, b) || subdomain(b, a)
}

/// The transmitting party to show as "via", when it doesn't align with From:.
/// Order: Sender: (self-declared), Return-Path (envelope sender, stamped by
/// the receiving server - a forged From: can't easily hide it), DKIM d=.
fn resolve_via(msg: &mail_parser::Message, from: Option<&Address>) -> Option<String> {
    let from_domain = from.map(|a| domain_of(&a.email));

    let sender_email = msg
        .sender()
        .and_then(|s| s.first())
        .and_then(|address| address.address());
    let return_path = match msg.return_path() {
        mail_parser::HeaderValue::Text(t) => Some(t.trim_matches(['<', '>', ' '])),
        mail_parser::HeaderValue::TextList(l) => l.last().map(|t| t.trim_matches(['<', '>', ' '])),
        _ => None,
    }
    .filter(|s| !s.is_empty());
    let dkim_domain = msg
        .header("DKIM-Signature")
        .and_then(|h| h.as_text())
        .and_then(|s| DKIM_DOMAIN.captures(s))
        .and_then(|captures| captures.get(1).map(|domain| domain.as_str()));

    [sender_email, return_path, dkim_domain]
        .into_iter()
        .flatten()
        .find(|cand| match from_domain {
            Some(fd) => !domains_aligned(domain_of(cand), fd),
            None => true,
        })
        .map(str::to_owned)
}

#[cfg(test)]
mod via_tests {
    use super::parse_message;

    fn via_of(raw: &str) -> Option<String> {
        parse_message(raw.as_bytes()).unwrap().headers.via
    }

    #[test]
    fn spoofed_from_surfaces_return_path() {
        // Claims to be next.com but was accepted from evil.example: the
        // receiver-stamped Return-Path exposes the real transmitting party.
        let raw = "Return-Path: <bounce@evil.example>\r\nFrom: Next <next@next.com>\r\nTo: a@b.com\r\nSubject: hi\r\n\r\nbody";
        assert_eq!(via_of(raw).as_deref(), Some("bounce@evil.example"));
    }

    #[test]
    fn aligned_subdomain_return_path_is_quiet() {
        let raw = "Return-Path: <bounces@mailer.next.com>\r\nFrom: next@next.com\r\nSubject: hi\r\n\r\nbody";
        assert_eq!(via_of(raw), None);
    }

    #[test]
    fn no_transmit_headers_is_quiet() {
        let raw = "From: next@next.com\r\nSubject: hi\r\n\r\nbody";
        assert_eq!(via_of(raw), None);
    }

    #[test]
    fn misaligned_dkim_domain_shows() {
        let raw = "DKIM-Signature: v=1; a=rsa-sha256; d=esp.example; s=sel; bh=xx\r\nFrom: news@next.com\r\nSubject: hi\r\n\r\nbody";
        assert_eq!(via_of(raw).as_deref(), Some("esp.example"));
    }

    #[test]
    fn sender_header_wins_over_return_path() {
        let raw = "Sender: list@groups.example\r\nReturn-Path: <b+tok@groups.example>\r\nFrom: alice@corp.com\r\nSubject: hi\r\n\r\nbody";
        assert_eq!(via_of(raw).as_deref(), Some("list@groups.example"));
    }
}

#[cfg(test)]
mod automated_tests {
    use super::{parse_message, robot_sender};

    fn automated(raw: &str) -> bool {
        parse_message(raw.as_bytes()).unwrap().headers.is_automated
    }

    #[test]
    fn robot_local_part_is_automated_without_bulk_headers() {
        assert!(automated(
            "From: noreply@binh.ong\r\nSubject: New booking\r\n\r\nbody"
        ));
        assert!(automated(
            "From: notifications@example.com\r\nSubject: You've joined the group\r\n\r\nbody"
        ));
    }

    #[test]
    fn exchange_ndr_is_automated() {
        // Exchange NDR sender local-part, no bulk headers.
        assert!(automated(
            "From: MicrosoftExchange329e71ec88ae4615bbc36ab6ce41109e@corp.com\r\nSubject: Undeliverable: hi\r\n\r\nbody"
        ));
        // DSN envelope content type.
        assert!(automated(
            "From: odd-sender@corp.com\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=b\r\nSubject: Undeliverable: hi\r\n\r\nbody"
        ));
    }

    #[test]
    fn plain_human_mail_is_not_automated() {
        assert!(!automated(
            "From: alice@example.com\r\nSubject: Lunch tomorrow?\r\n\r\nbody"
        ));
        // RFC 3834 defines the literal value "no" as explicitly not
        // automatically submitted. Some human-mail clients include it, so
        // treating mere header presence as automated would suppress a real
        // new-mail notification.
        assert!(!automated(
            "From: alice@example.com\r\nAuto-Submitted: no\r\nSubject: Still human\r\n\r\nbody"
        ));
    }

    #[test]
    fn generated_auto_submitted_mail_is_automated() {
        assert!(automated(
            "From: service@example.com\r\nAuto-Submitted: auto-generated\r\nSubject: Report\r\n\r\nbody"
        ));
    }

    #[test]
    fn robot_prefix_before_plus_only() {
        assert!(robot_sender("alerts+prod@x.com"));
        assert!(!robot_sender("alice+noreply@x.com"));
    }
}

/// Robot senders whose mail is automated even when it carries none of the
/// bulk-mail headers `is_automated` checks (cloud monitoring alarms, CI
/// notifications, and Exchange NDRs are often plain SMTP with a noreply-style
/// local-part).
pub fn robot_sender(email: &str) -> bool {
    let local = email
        .split('@')
        .next()
        .unwrap_or("")
        .split('+')
        .next()
        .unwrap_or("");
    const PREFIXES: &[&str] = &[
        "noreply",
        "no-reply",
        "no_reply",
        "donotreply",
        "do-not-reply",
        "notification",
        "notify",
        "alert",
        "alarm",
        "mailer-daemon",
        "postmaster",
        "bounce",
        "microsoftexchange",
    ];
    PREFIXES.iter().any(|prefix| {
        local
            .as_bytes()
            .get(..prefix.len())
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix.as_bytes()))
    })
}

/// Raw (unparsed) header value with folding whitespace collapsed, or None when
/// absent/empty. Needed for headers mail-parser types as something other than
/// text (List-Unsubscribe parses as an Address, so as_text() is always None).
/// The first plain address in a header value such as `Name <a@b.c>, d@e.f`.
/// Anything that is not a single clean address (spaces, control characters,
/// no or several `@`) gives nothing, so a crafted value cannot reach a
/// header of the receipt.
pub fn first_email(value: &str) -> Option<String> {
    let first = value.split(',').next()?.trim();
    let candidate = match (first.rfind('<'), first.rfind('>')) {
        (Some(open), Some(close)) if open < close => &first[open + 1..close],
        _ => first,
    }
    .trim();
    let (local, domain) = candidate.split_once('@')?;
    let clean = |part: &str| {
        !part.is_empty()
            && part.chars().all(|c| {
                c.is_ascii_graphic()
                    && !matches!(c, '<' | '>' | '@' | ',' | ';' | '"' | '(' | ')' | '\\')
            })
    };
    (candidate.len() <= 254 && clean(local) && clean(domain) && domain.contains('.'))
        .then(|| candidate.to_owned())
}

/// Some mailers cut a multi-byte character in two and put the halves in two
/// encoded words (`=?UTF-8?Q?=E2?= =?UTF-8?Q?=9C=93?=`). Each word alone is
/// not valid text, so the header reader shows replacement characters. The
/// bytes of neighbouring words with the same character set are joined before
/// they are decoded. `None` when the value has no such words or one cannot be read.
fn rejoin_split_words(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut run: Option<(String, Vec<u8>)> = None;
    let mut changed = false;
    let flush = |run: &mut Option<(String, Vec<u8>)>, out: &mut String| -> Option<()> {
        if let Some((charset, bytes)) = run.take() {
            let encoding = encoding_rs::Encoding::for_label(charset.as_bytes())?;
            let (text, _, _) = encoding.decode(&bytes);
            out.push_str(&text);
        }
        Some(())
    };
    for token in raw.split_whitespace() {
        if let Some((charset, bytes)) = encoded_word(token) {
            match &mut run {
                Some((same, joined)) if *same == charset => {
                    joined.extend(bytes);
                    changed = true;
                }
                _ => {
                    flush(&mut run, &mut out)?;
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    run = Some((charset, bytes));
                }
            }
        } else {
            flush(&mut run, &mut out)?;
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(token);
        }
    }
    flush(&mut run, &mut out)?;
    (changed && !out.contains('\u{FFFD}')).then_some(out)
}

/// The charset and bytes of one encoded word.
fn encoded_word(token: &str) -> Option<(String, Vec<u8>)> {
    use base64::Engine;
    let inner = token.strip_prefix("=?")?.strip_suffix("?=")?;
    let mut parts = inner.splitn(3, '?');
    let charset = parts.next()?.split('*').next()?.to_ascii_lowercase();
    let encoding = parts.next()?;
    let text = parts.next()?;
    let bytes = if encoding.eq_ignore_ascii_case("b") {
        base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(text.trim_end_matches('='))
            .ok()?
    } else if encoding.eq_ignore_ascii_case("q") {
        let raw = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < raw.len() {
            match raw[i] {
                b'_' => out.push(b' '),
                b'=' => {
                    let hex = std::str::from_utf8(raw.get(i + 1..i + 3)?).ok()?;
                    out.push(u8::from_str_radix(hex, 16).ok()?);
                    i += 2;
                }
                c => out.push(c),
            }
            i += 1;
        }
        out
    } else {
        return None;
    };
    Some((charset, bytes))
}

/// `raw` with neighbouring encoded words of one charset made into one word, so
/// that a character split between them is whole when the header is read again.
fn join_encoded_words(raw: &str) -> Option<String> {
    use base64::Engine;
    let mut out: Vec<String> = Vec::new();
    let mut run: Option<(String, Vec<u8>)> = None;
    let mut joined = false;
    let flush = |run: &mut Option<(String, Vec<u8>)>, out: &mut Vec<String>| {
        if let Some((charset, bytes)) = run.take() {
            let text = base64::engine::general_purpose::STANDARD.encode(bytes);
            out.push(format!("=?{charset}?B?{text}?="));
        }
    };
    for token in raw.split_whitespace() {
        match encoded_word(token) {
            Some((charset, bytes)) => match &mut run {
                Some((same, all)) if *same == charset => {
                    all.extend(bytes);
                    joined = true;
                }
                _ => {
                    flush(&mut run, &mut out);
                    run = Some((charset, bytes));
                }
            },
            None => {
                flush(&mut run, &mut out);
                out.push(token.to_owned());
            }
        }
    }
    flush(&mut run, &mut out);
    joined.then(|| out.join(" "))
}

/// The addresses of the header `name`, read again with split encoded words
/// joined when a name came out with replacement characters.
fn named_addrs(
    msg: &mail_parser::Message,
    name: &str,
    parsed: Option<&mail_parser::Address>,
) -> Vec<Address> {
    let addresses = collect_addrs(parsed);
    let broken = addresses
        .iter()
        .any(|a| a.name.as_deref().is_some_and(|n| n.contains('\u{FFFD}')));
    if !broken {
        return addresses;
    }
    msg.header_raw(name)
        .and_then(join_encoded_words)
        .and_then(|value| {
            let header = format!("To: {value}\r\n\r\n");
            let again = mail_parser::MessageParser::default().parse_headers(header.as_bytes())?;
            Some(collect_addrs(again.to()))
        })
        .unwrap_or(addresses)
}

fn raw_header(msg: &mail_parser::Message, name: &str) -> Option<String> {
    let raw = msg.header_raw(name)?;
    let unfolded = collapse_whitespace(raw, None);
    (!unfolded.is_empty()).then_some(unfolded)
}

/// The first occurrence of a repeated field in wire order. `mail-parser`'s
/// single-header accessor intentionally returns the last occurrence, which is
/// appropriate for many ordinary fields but unsafe for Authentication-Results:
/// a receiving MTA prepends its trusted result above any older field.
fn first_raw_header(msg: &mail_parser::Message, name: &str) -> Option<String> {
    let raw = msg
        .header_as(name, mail_parser::HeaderForm::Raw)
        .into_iter()
        .next()?
        .into_text()?;
    let unfolded = collapse_whitespace(&raw, None);
    (!unfolded.is_empty()).then_some(unfolded)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthenticationResult<'a> {
    method: &'a str,
    result: &'a str,
    properties: Vec<(&'a str, &'a str)>,
}

/// Remove RFC-style comments before tokenizing an Authentication-Results
/// clause. This prevents text such as `(upstream said bimi=pass)` from being
/// mistaken for a receiver-authenticated result.
fn without_comments(value: &str) -> std::borrow::Cow<'_, str> {
    if !value.contains(['(', '\\']) {
        return std::borrow::Cow::Borrowed(value);
    }
    let mut output = String::with_capacity(value.len());
    let mut depth = 0u32;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            if depth == 0 {
                output.push(ch);
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        match ch {
            '(' => depth = depth.saturating_add(1),
            ')' if depth > 0 => depth -= 1,
            _ if depth == 0 => output.push(ch),
            _ => {}
        }
    }
    std::borrow::Cow::Owned(output)
}

/// The `authserv-id` at the start of an Authentication-Results field (RFC 8601:
/// `authserv-id [ SP version ] ; method=result ...`), lower case. A field that
/// starts with a method result (`spf=pass ...`) names none.
fn authserv_id(field: &str) -> Option<String> {
    let first = field.split(';').next()?.trim();
    let id = first.split_whitespace().next()?;
    if id.contains('=') || id.len() > 253 || !id.chars().all(|c| c.is_ascii_graphic()) {
        return None;
    }
    Some(id.to_ascii_lowercase())
}

/// Tokenize an unfolded Authentication-Results field after removing comments.
/// The caller selects the topmost field and keeps its storage alive so these
/// method/property slices can remain borrowed through classification.
fn authentication_results(results: &str) -> Vec<AuthenticationResult<'_>> {
    results
        .split(';')
        .filter_map(|clause| {
            let mut tokens = clause.split_ascii_whitespace();
            let (method, result) = tokens.next()?.split_once('=')?;
            if method.contains('.') {
                // Property names (header.d, policy.authority, ...) cannot
                // begin a result clause.
                return None;
            }
            if !["bimi", "dmarc", "dkim", "compauth"]
                .iter()
                .any(|known| method.eq_ignore_ascii_case(known))
            {
                return None;
            }
            let properties = tokens
                .filter_map(|token| token.split_once('='))
                .filter(|(name, _)| {
                    ["policy.authority", "header.from", "header.d"]
                        .iter()
                        .any(|known| name.trim().eq_ignore_ascii_case(known))
                })
                .map(|(name, value)| {
                    (
                        name.trim(),
                        value
                            .trim_matches(|ch: char| ch == '"' || ch == '\'')
                            .trim_end_matches(','),
                    )
                })
                .collect();
            Some(AuthenticationResult {
                method,
                result: result.trim_end_matches(','),
                properties,
            })
        })
        .collect()
}

fn auth_property<'a>(result: &AuthenticationResult<'a>, name: &str) -> Option<&'a str> {
    result
        .properties
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| *value)
}

/// Classify only strong, receiver-reported authentication. SPF alone never
/// qualifies: it authenticates the envelope sender and survives neither From
/// spoofing nor many forwarding paths. Standard domain authentication needs
/// both DMARC and a DKIM signature aligned with the visible From domain.
fn sender_verification(
    results: &[AuthenticationResult<'_>],
    from: Option<&Address>,
) -> SenderVerification {
    if let Some(bimi) = results.iter().find(|result| {
        result.method.eq_ignore_ascii_case("bimi") && result.result.eq_ignore_ascii_case("pass")
    }) {
        return if auth_property(bimi, "policy.authority")
            .is_some_and(|value| value.eq_ignore_ascii_case("pass"))
        {
            SenderVerification::Brand
        } else {
            SenderVerification::Bimi
        };
    }

    let Some(from_domain) = from
        .map(|address| domain_of(&address.email))
        .filter(|domain| !domain.is_empty())
    else {
        return SenderVerification::None;
    };

    let dmarc_pass = results.iter().any(|result| {
        result.method.eq_ignore_ascii_case("dmarc")
            && result.result.eq_ignore_ascii_case("pass")
            && auth_property(result, "header.from")
                .is_some_and(|domain| domains_aligned(domain, from_domain))
    });
    let aligned_dkim_pass = results.iter().any(|result| {
        result.method.eq_ignore_ascii_case("dkim")
            && result.result.eq_ignore_ascii_case("pass")
            && auth_property(result, "header.d")
                .is_some_and(|domain| domains_aligned(domain, from_domain))
    });
    if dmarc_pass && aligned_dkim_pass {
        return SenderVerification::Domain;
    }

    if results.iter().any(|result| {
        result.method.eq_ignore_ascii_case("compauth") && result.result.eq_ignore_ascii_case("pass")
    }) {
        return SenderVerification::Microsoft;
    }

    SenderVerification::None
}

/// Split a List-Unsubscribe header into its URIs. RFC 2369 wraps each URI in
/// angle brackets; tolerate bare comma-separated values from sloppy senders.
pub fn parse_unsubscribe_uris(raw: &str) -> Vec<String> {
    unsubscribe_uris(raw).map(str::to_owned).collect()
}

/// Borrow URI text while choosing a mechanism; only the selected plan needs
/// owned strings. Any nonempty bracketed URI suppresses the bare fallback.
pub(crate) fn unsubscribe_uris(raw: &str) -> impl Iterator<Item = &str> + Clone {
    let mut bracketed = raw
        .match_indices('<')
        .filter_map(|(start, _)| {
            let rest = &raw[start + 1..];
            let end = rest.find('>')?;
            let uri = rest[..end].trim();
            (!uri.is_empty()).then_some(uri)
        })
        .peekable();
    let has_bracketed = bracketed.peek().is_some();
    let mut bare = raw.split(',').map(str::trim).filter(|s| !s.is_empty());
    std::iter::from_fn(move || {
        if has_bracketed {
            bracketed.next()
        } else {
            bare.next()
        }
    })
}

/// RFC 8058 §3.1: the header value must be exactly "List-Unsubscribe=One-Click"
/// (compared case-insensitively; some senders add stray whitespace).
pub fn is_one_click_post(raw: &str) -> bool {
    raw.trim()
        .eq_ignore_ascii_case("List-Unsubscribe=One-Click")
}

fn parse_headers(msg: &mail_parser::Message) -> ParsedHeaders {
    let mut refs: Vec<String> = Vec::new();
    if let Some(irt) = msg.in_reply_to().as_text_list() {
        refs.extend(irt.iter().map(|s| s.to_string()));
    }
    if let Some(r) = msg.references().as_text_list() {
        for s in r {
            if !refs.iter().any(|reference| reference == s.as_ref()) {
                refs.push(s.to_string());
            }
        }
    }

    let from = named_addrs(msg, "From", msg.from()).into_iter().next();
    let via = resolve_via(msg, from.as_ref());
    // Receiving MTAs prepend their result; older fields may be untrusted.
    // Remove comments before splitting clauses because they may contain
    // semicolons and text resembling method=result authentication claims.
    let authentication_header = first_raw_header(msg, "Authentication-Results").unwrap_or_default();
    let authentication_header = without_comments(&authentication_header);
    let authentication_results = authentication_results(&authentication_header);
    let sender_verification = sender_verification(&authentication_results, from.as_ref());
    let authserv_id = authserv_id(&authentication_header);

    // multipart/report is the DSN/MDN envelope: bounces and read receipts.
    let is_report = msg
        .content_type()
        .map(|ct| {
            ct.ctype().eq_ignore_ascii_case("multipart")
                && ct
                    .subtype()
                    .is_some_and(|s| s.eq_ignore_ascii_case("report"))
        })
        .unwrap_or(false);

    let is_automated = msg.header("List-Id").is_some()
        || msg.header("List-Unsubscribe").is_some()
        || msg
            .header("Precedence")
            .and_then(|h| h.as_text())
            .map(|v| {
                ["bulk", "list", "junk"]
                    .iter()
                    .any(|kind| v.eq_ignore_ascii_case(kind))
            })
            .unwrap_or(false)
        || msg
            .header("Auto-Submitted")
            .and_then(|header| header.as_text())
            .is_some_and(|value| !value.trim().eq_ignore_ascii_case("no"))
        || msg.header("X-Autoreply").is_some()
        || msg.header("X-Failed-Recipients").is_some()
        || is_report
        || from.as_ref().is_some_and(|a| robot_sender(&a.email));

    ParsedHeaders {
        message_id: msg.message_id().map(|s| s.to_string()),
        submission_id: raw_header(msg, SUBMISSION_ID_HEADER)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty() && !value.chars().any(char::is_whitespace)),
        subject: {
            let decoded = msg.subject().unwrap_or_default();
            if decoded.contains('\u{FFFD}') {
                raw_header(msg, "Subject")
                    .and_then(|raw| rejoin_split_words(&raw))
                    .unwrap_or_else(|| decoded.to_string())
            } else {
                decoded.to_string()
            }
        },
        from,
        to: named_addrs(msg, "To", msg.to()),
        cc: named_addrs(msg, "Cc", msg.cc()),
        bcc: named_addrs(msg, "Bcc", msg.bcc()),
        reply_to: named_addrs(msg, "Reply-To", msg.reply_to()),
        date_ms: msg.date().map(|d| d.to_timestamp() * 1000),
        references: refs,
        is_automated,
        importance: MailImportance::from_headers(
            raw_header(msg, "Importance").as_deref(),
            raw_header(msg, "X-Priority").as_deref(),
            raw_header(msg, "X-MSMail-Priority").as_deref(),
        )
        .code(),
        receipt_to: raw_header(msg, "Disposition-Notification-To")
            .as_deref()
            .and_then(first_email),
        // mail-parser types List-Unsubscribe as an Address header, so as_text()
        // is always None; read the raw value and unfold it ourselves.
        list_unsubscribe: raw_header(msg, "List-Unsubscribe"),
        list_unsubscribe_post: raw_header(msg, "List-Unsubscribe-Post"),
        via,
        sender_verification,
        authserv_id,
        returned_receipt: if is_report {
            returned_receipt(msg)
        } else {
            None
        },
    }
}

/// Parse a message, keeping the bytes `mail-parser` would lose: base64 sent
/// without its closing `=` has its last one or two bytes dropped there. Such a
/// part is decoded again with the padding added.
pub(crate) fn parse_mail(raw: &[u8]) -> Option<mail_parser::Message<'_>> {
    use mail_parser::{Encoding, PartType};
    let parser = mail_parser::MessageParser::default();
    let mut message = parser.parse(raw)?;
    for part in &mut message.parts {
        if part.encoding != Encoding::Base64 {
            continue;
        }
        let (start, body, end) = (
            part.offset_header as usize,
            part.offset_body as usize,
            part.offset_end as usize,
        );
        let Some(encoded) = raw.get(body..end) else {
            continue;
        };
        let symbols = encoded.iter().filter(|b| !b.is_ascii_whitespace()).count();
        let missing = match symbols % 4 {
            2 => "==",
            3 => "=",
            _ => continue,
        };
        if encoded.contains(&b'=') {
            continue;
        }
        let Some(entity) = raw.get(start..end) else {
            continue;
        };
        let mut entity = entity.to_vec();
        entity.extend_from_slice(missing.as_bytes());
        let Some(again) = parser.parse(&entity) else {
            continue;
        };
        let bytes = again.root_part().contents();
        match &mut part.body {
            PartType::Text(text) | PartType::Html(text) => {
                *text = String::from_utf8_lossy(bytes).into_owned().into();
            }
            PartType::Binary(data) | PartType::InlineBinary(data) => {
                *data = bytes.to_vec().into();
            }
            _ => {}
        }
    }
    Some(message)
}

/// Parse a full raw RFC 5322 message.
pub fn parse_message(raw: &[u8]) -> Result<ParsedBody> {
    let msg = parse_mail(raw).ok_or_else(|| CoreError::Mime("unparseable message".into()))?;

    let headers = parse_headers(&msg);

    let text = first_body_text(&msg);
    let html = msg.body_html(0).map(|h| sanitize_html(&h));

    let snippet = make_body_snippet(text.as_deref(), html.as_deref());

    let mut attachments = Vec::new();
    let mut calendar_parts = Vec::new();
    for (i, part) in msg.attachments().enumerate() {
        let filename = part.attachment_name().map(|s| s.to_string());
        let mime_type = part.content_type().map(|ct| match ct.subtype() {
            Some(sub) => format!("{}/{}", ct.ctype(), sub),
            None => ct.ctype().to_string(),
        });
        if mime_type
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("text/calendar"))
        {
            calendar_parts.push(String::from_utf8_lossy(part.contents()).into_owned());
        }
        let content_id = part.content_id().map(|s| s.to_string());
        // Mirrors `plan_bodystructure`: Content-Disposition decides, and a bare
        // Content-ID only counts when no disposition was declared.
        let is_inline = match part.content_disposition() {
            Some(cd) if cd.is_attachment() => false,
            Some(cd) if cd.is_inline() => true,
            _ => content_id.is_some(),
        };
        attachments.push(ParsedAttachment {
            part_id: i.to_string(),
            filename,
            mime_type,
            size: part.contents().len() as i64,
            is_inline,
            content_id,
        });
    }
    // Invites are often an *alternative* body part rather than an attachment.
    for part in msg.text_bodies() {
        let is_cal = part.content_type().is_some_and(|ct| {
            ct.subtype()
                .is_some_and(|s| s.eq_ignore_ascii_case("calendar"))
        });
        if is_cal {
            calendar_parts.push(String::from_utf8_lossy(part.contents()).into_owned());
        }
    }

    Ok(ParsedBody {
        headers,
        text,
        html,
        snippet,
        attachments,
        calendar_parts,
    })
}

/// Parse only headers (from a HEADER.FIELDS fetch).
pub fn parse_header_block(raw: &[u8]) -> Result<ParsedHeaders> {
    let msg = mail_parser::MessageParser::default()
        .parse_headers(raw)
        .ok_or_else(|| CoreError::Mime("unparseable headers".into()))?;
    Ok(parse_headers(&msg))
}

/// Extract one attachment's bytes from a raw message by attachment index.
pub fn extract_attachment(raw: &[u8], part_id: &str) -> Result<(Vec<u8>, Option<String>)> {
    let msg = parse_mail(raw).ok_or_else(|| CoreError::Mime("unparseable message".into()))?;
    let idx: usize = part_id
        .parse()
        .map_err(|_| CoreError::Mime("bad part id".into()))?;
    let part = msg
        .attachments()
        .nth(idx)
        .ok_or_else(|| CoreError::NotFound("attachment".into()))?;
    Ok((
        part.contents().to_vec(),
        part.attachment_name().map(|s| s.to_string()),
    ))
}

pub struct OutgoingAttachment {
    pub filename: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

pub struct OutgoingMessage<'a> {
    pub from: Address,
    /// Reply-To from the sender identity, when it differs from `from`.
    pub reply_to: Option<Address>,
    pub to: &'a [Address],
    pub cc: &'a [Address],
    pub bcc: &'a [Address],
    pub subject: &'a str,
    pub body_text: &'a str,
    /// Rich body. Embedded `data:` images are converted to inline CID parts.
    pub body_html: Option<&'a str>,
    /// Message-ID of the message being replied to.
    pub in_reply_to: Option<&'a str>,
    /// Full reference chain (oldest first), including in_reply_to last.
    pub references: &'a [String],
    /// Stable RFC 5322 Message-ID for retries/draft revisions. When absent a
    /// fresh id is generated and returned by [`build_message`].
    pub message_id: Option<&'a str>,
    pub message_id_domain: &'a str,
    pub attachments: Vec<OutgoingAttachment>,
}

/// An image extracted from the HTML body, to be sent as an inline CID part.
struct InlineImage {
    mime_type: String,
    cid: String,
    bytes: Vec<u8>,
}

/// Replace `src="data:image/...;base64,..."` with `src="cid:..."` and return
/// the decoded images. Editors embed pasted screenshots as data URIs, but
/// many mail clients (Gmail included) strip those - CID parts survive.
fn extract_data_uri_images(html: &str) -> (std::borrow::Cow<'_, str>, Vec<InlineImage>) {
    use base64::Engine;
    const MARKER: &str = "src=\"data:image/";

    if !html.contains(MARKER) {
        return (std::borrow::Cow::Borrowed(html), Vec::new());
    }
    let mut out: Option<String> = None;
    let mut images = Vec::new();
    let mut rest = html;
    let mut copied = 0;
    while let Some(pos) = rest.find(MARKER) {
        let source_start = html.len() - rest.len() + pos;
        let after = &rest[pos + 5..]; // past `src="`, starts at `data:image/`
        let Some(endq) = after.find('"') else {
            break;
        };
        let uri = &after[..endq];
        let decoded = uri
            .strip_prefix("data:")
            .and_then(|u| u.split_once(";base64,"))
            .and_then(|(mime, b64)| {
                base64::engine::general_purpose::STANDARD
                    .decode(b64.trim())
                    .ok()
                    .map(|bytes| (mime.to_owned(), bytes))
            });
        if let Some((mime_type, bytes)) = decoded {
            let cid = format!("img{}.{}", images.len() + 1, rand_token());
            let output = out.get_or_insert_with(String::new);
            output.push_str(&html[copied..source_start]);
            output.push_str("src=\"cid:");
            output.push_str(&cid);
            output.push('"');
            copied = source_start + 5 + endq + 1;
            // A picture pasted or dragged into the message leaves without its
            // hidden details too, when that Qubes option is on.
            let bytes = if crate::qubes::strip_metadata() {
                crate::metadata_strip::strip(&bytes).unwrap_or(bytes)
            } else {
                bytes
            };
            images.push(InlineImage {
                mime_type,
                cid,
                bytes,
            });
        }
        rest = &after[endq + 1..];
    }
    match out {
        Some(mut output) => {
            output.push_str(&html[copied..]);
            (std::borrow::Cow::Owned(output), images)
        }
        None => (std::borrow::Cow::Borrowed(html), images),
    }
}

struct MessageAttachment<'a> {
    filename: std::borrow::Cow<'a, str>,
    mime_type: std::borrow::Cow<'a, str>,
    bytes: std::borrow::Cow<'a, [u8]>,
}

/// Build a raw RFC 5322 message. Returns (message_id, raw_bytes).
pub fn build_message(out: &OutgoingMessage) -> Result<(String, Vec<u8>)> {
    build_message_with_attachments(
        out,
        out.attachments.iter().map(|att| MessageAttachment {
            filename: std::borrow::Cow::Borrowed(att.filename.as_str()),
            mime_type: std::borrow::Cow::Borrowed(att.mime_type.as_str()),
            bytes: std::borrow::Cow::Borrowed(att.bytes.as_slice()),
        }),
    )
}

/// Build a message while transferring attachment buffers into the MIME builder.
/// Send paths should use this when the attachments will not be needed again.
/// Prepend already-validated headers to a finished RFC 5322 message. Values
/// come from `MailConnectionSettings::outgoing_headers`, which rejects line
/// breaks. Messages without a header/body separator are returned unchanged.
pub fn insert_headers(raw: Vec<u8>, headers: &[(String, String)]) -> Vec<u8> {
    if headers.is_empty() || !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        return raw;
    }
    let mut out = Vec::with_capacity(raw.len() + 64);
    for (name, value) in headers {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    out.extend_from_slice(&raw);
    out
}

/// A lone CR (no LF after it) becomes a line break, as a bare CR would be sent
/// through as it is and Microsoft 365 refuses a message holding one. CRLF and a
/// lone LF stay as they are (the builder writes both as CRLF).
fn without_bare_cr(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\r') {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// How important the sender marked an outgoing message. Written as the
/// `Importance` and `X-Priority` headers, which mail clients read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MailImportance {
    #[default]
    Normal,
    High,
    Low,
}

impl MailImportance {
    /// `"high"` and `"low"` (any case); anything else is normal.
    pub fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "high" => Self::High,
            "low" => Self::Low,
            _ => Self::Normal,
        }
    }

    /// The number stored with a message: 0 normal, 1 high, 2 low.
    /// The stored code (0 normal, 1 high, 2 low) back to a value.
    pub fn from_code(code: i64) -> Self {
        match code {
            1 => Self::High,
            2 => Self::Low,
            _ => Self::Normal,
        }
    }

    pub fn code(self) -> i64 {
        match self {
            Self::Normal => 0,
            Self::High => 1,
            Self::Low => 2,
        }
    }

    /// The headers to add; none for a normal message.
    pub fn headers(self) -> Vec<(String, String)> {
        let (importance, priority) = match self {
            Self::Normal => return Vec::new(),
            Self::High => ("high", "1 (Highest)"),
            Self::Low => ("low", "5 (Lowest)"),
        };
        vec![
            ("Importance".into(), importance.into()),
            ("X-Priority".into(), priority.into()),
        ]
    }

    /// Read the sender's marking back from a received message's headers:
    /// `Importance`, then `X-Priority` (1-2 high, 4-5 low), then
    /// `X-MSMail-Priority`.
    pub fn from_headers(
        importance: Option<&str>,
        x_priority: Option<&str>,
        ms: Option<&str>,
    ) -> Self {
        if let Some(value) = importance.map(str::trim).filter(|v| !v.is_empty()) {
            return Self::parse(value);
        }
        if let Some(number) = x_priority
            .and_then(|v| v.trim().chars().next())
            .and_then(|c| c.to_digit(10))
        {
            return match number {
                1 | 2 => Self::High,
                4 | 5 => Self::Low,
                _ => Self::Normal,
            };
        }
        ms.map(Self::parse).unwrap_or_default()
    }
}

/// A header value on one line: a line break in a subject would otherwise end
/// the header and start another one.
fn single_line(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(['\r', '\n']) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(text.replace(['\r', '\n'], " "))
}

/// A Message-ID without its angle brackets, or `None` when it holds
/// whitespace, a control character or a bracket, which would let it end the
/// header and start another.
fn plain_message_id(id: &str) -> Option<&str> {
    let id = id.trim_matches(['<', '>']);
    (!id.is_empty()
        && !id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>')))
    .then_some(id)
}

pub fn build_message_owned(mut out: OutgoingMessage<'_>) -> Result<(String, Vec<u8>)> {
    let attachments = std::mem::take(&mut out.attachments);
    build_message_with_attachments(
        &out,
        attachments.into_iter().map(|att| MessageAttachment {
            filename: std::borrow::Cow::Owned(att.filename),
            mime_type: std::borrow::Cow::Owned(att.mime_type),
            bytes: std::borrow::Cow::Owned(att.bytes),
        }),
    )
}

fn build_message_with_attachments<'a>(
    out: &'a OutgoingMessage<'_>,
    attachments: impl IntoIterator<Item = MessageAttachment<'a>>,
) -> Result<(String, Vec<u8>)> {
    // A large binary part expands predictably under MIME base64. Reserve near
    // the final size so Vec growth does not leave substantial unused capacity
    // in the complete message held through protection and provider upload.
    const MIN_PREALLOCATED_BINARY_BYTES: usize = 1024 * 1024;
    const MAX_PREALLOCATED_MIME_BYTES: usize = 64 * 1024 * 1024;
    fn encoded_binary_len(bytes: usize) -> usize {
        let encoded = bytes.div_ceil(3).saturating_mul(4);
        encoded.saturating_add(encoded.div_ceil(76).saturating_mul(2))
    }
    let mut binary_output_bytes = 0usize;
    let mut other_source_bytes = out.body_text.len();
    let mut part_count = 0usize;
    let stable_id = out
        .message_id
        .map(str::trim)
        .map(|value| value.trim_matches(['<', '>']))
        .filter(|value| !value.is_empty() && !value.contains('\r') && !value.contains('\n'));
    let msg_id = stable_id
        .map(|value| format!("<{value}>"))
        .unwrap_or_else(|| {
            format!(
                "<{}.{}@{}>",
                chrono::Utc::now().timestamp_micros(),
                rand_token(),
                out.message_id_domain
            )
        });

    let addresses = |items: &'a [Address]| {
        mail_builder::headers::address::Address::new_list(
            items
                .iter()
                .map(|address| {
                    mail_builder::headers::address::Address::from((
                        address.name.as_deref().unwrap_or_default(),
                        address.email.as_str(),
                    ))
                })
                .collect(),
        )
    };

    let body_text = without_bare_cr(out.body_text);
    let body_html = out.body_html.map(without_bare_cr);
    let mut builder = mail_builder::MessageBuilder::new()
        .message_id(msg_id.trim_matches(['<', '>']))
        .header(
            SUBMISSION_ID_HEADER,
            mail_builder::headers::raw::Raw::new(msg_id.trim_matches(['<', '>'])),
        )
        .from((
            out.from.name.as_deref().unwrap_or_default(),
            out.from.email.as_str(),
        ))
        .subject(single_line(out.subject));
    builder.text_body = Some(plain_text_part(&body_text));
    if let Some(reply_to) = &out.reply_to {
        builder = builder.reply_to(mail_builder::headers::address::Address::new_address(
            reply_to
                .name
                .as_deref()
                .filter(|name| !name.trim().is_empty()),
            reply_to.email.as_str(),
        ));
    }

    if let Some(html) = body_html.as_deref()
        && !html.trim().is_empty()
    {
        let (html, inline_images) = extract_data_uri_images(html);
        other_source_bytes = other_source_bytes.saturating_add(html.len());
        builder = builder.html_body(html);
        for img in inline_images {
            binary_output_bytes =
                binary_output_bytes.saturating_add(encoded_binary_len(img.bytes.len()));
            part_count += 1;
            builder = builder.inline(img.mime_type, img.cid, img.bytes);
        }
    }

    if !out.to.is_empty() {
        builder = builder.to(addresses(out.to));
    }
    if !out.cc.is_empty() {
        builder = builder.cc(addresses(out.cc));
    }
    if !out.bcc.is_empty() {
        builder = builder.bcc(addresses(out.bcc));
    }
    for att in attachments {
        if att
            .mime_type
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("text/"))
        {
            other_source_bytes = other_source_bytes.saturating_add(att.bytes.len());
        } else {
            binary_output_bytes =
                binary_output_bytes.saturating_add(encoded_binary_len(att.bytes.len()));
        }
        part_count += 1;
        builder = builder.attachment(
            mail_builder::headers::content_type::ContentType::new(att.mime_type),
            att.filename,
            mail_builder::mime::BodyPart::Binary(att.bytes),
        );
    }
    // Ids come from stored mail, so a hostile sender could have put a line
    // break in one. Anything that is not a plain id is left out.
    if let Some(irt) = out.in_reply_to.and_then(plain_message_id) {
        builder = builder.in_reply_to(irt);
    }
    let references: Vec<&str> = out
        .references
        .iter()
        .filter_map(|reference| plain_message_id(reference))
        .collect();
    if !references.is_empty() {
        builder = builder.references(mail_builder::headers::message_id::MessageId::new_list(
            references.into_iter(),
        ));
    }

    // Quoted-printable and UTF-8 text may expand during serialization.
    let reserve = binary_output_bytes
        .saturating_add(other_source_bytes.saturating_mul(4))
        .saturating_add(64 * 1024)
        .saturating_add(part_count.saturating_mul(1024));
    let raw = if binary_output_bytes >= MIN_PREALLOCATED_BINARY_BYTES
        && other_source_bytes <= binary_output_bytes / 64
        && reserve <= MAX_PREALLOCATED_MIME_BYTES
    {
        let mut raw = Vec::with_capacity(reserve);
        builder
            .write_to(&mut raw)
            .map_err(|e| CoreError::Mime(e.to_string()))?;
        raw
    } else {
        builder
            .write_to_vec()
            .map_err(|e| CoreError::Mime(e.to_string()))?
    };
    Ok((msg_id, raw))
}

/// The message's text as a text/plain part in format=flowed (RFC 3676), which
/// mail apps that read it show at any width, and the rest as lines that fit
/// 78 columns. It goes as it is, in 7bit or 8bit: section 4.2 asks not to
/// use quoted-printable only to keep the trailing spaces that say a line
/// goes on. Only a line SMTP can't carry makes it base64.
fn plain_text_part(text: &str) -> mail_builder::mime::MimePart<'static> {
    use mail_builder::headers::content_type::ContentType;
    use mail_builder::mime::MimePart;

    let flowed = flowed::encode(text);
    let encoding = flowed::transfer_encoding(&flowed);
    let body = match encoding {
        flowed::TransferEncoding::Base64 => base64_lines(flowed.as_bytes()),
        flowed::TransferEncoding::SevenBit | flowed::TransferEncoding::EightBit => flowed,
    };
    let content_type = ContentType::new("text/plain")
        .attribute("charset", "utf-8")
        .attribute("format", "flowed")
        .attribute("delsp", "no");
    MimePart::new(content_type, body).transfer_encoding(encoding.as_str())
}

/// `bytes` in base64, in lines of 76 characters.
pub(crate) fn base64_lines(bytes: &[u8]) -> String {
    let mut encoded = Vec::with_capacity(bytes.len() / 3 * 4 + bytes.len() / 57 * 2 + 4);
    mail_builder::encoders::base64::base64_encode_mime(bytes, &mut encoded, false)
        .expect("writing to a Vec doesn't fail");
    String::from_utf8(encoded).expect("base64 is ASCII")
}

pub(crate) fn rand_token() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    (0..10)
        .map(|_| {
            let c: u8 = rng.random_range(0..36);
            if c < 10 {
                (b'0' + c) as char
            } else {
                (b'a' + c - 10) as char
            }
        })
        .collect()
}

static BODY_ATTR: Lazy<regex::Regex> =
    Lazy::new(|| regex::Regex::new(r#"([a-zA-Z-]+)\s*=\s*"([^"]*)""#).unwrap());

/// An original message's HTML made fit to sit inside a reply as a quote: what
/// is inside `<body>`, without scripts, forms or frames, and with every picture
/// that is not embedded in the message itself left out (a remote or `cid:`
/// picture would fetch from, or point at, someone else's server). Its style
/// sheets and the look of its `<body>` come along, limited to the quote. The
/// text was already sanitized when the message was stored.
pub fn quotable_html(html: &str) -> String {
    static DROP: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(
            r"(?is)<(style|script|form|iframe|object|embed|link|meta|title|base)\b[^>]*>.*?</\s*(?:style|script|form|iframe|object|embed|title)\s*>|<(?:style|script|form|iframe|object|embed|link|meta|title|base)\b[^>]*/?>",
        )
        .unwrap()
    });
    static IMG: Lazy<regex::Regex> =
        Lazy::new(|| regex::Regex::new(r#"(?is)<img\b[^>]*>"#).unwrap());
    let body = html_document_section(html, "body");
    let inner = body.map_or(html, |section| section.content);
    static STYLE_ATTR: Lazy<regex::Regex> =
        Lazy::new(|| regex::Regex::new(r#"(?is)\sstyle\s*=\s*"[^"]*""#).unwrap());
    let cleaned = DROP.replace_all(inner, "");
    let cleaned = IMG.replace_all(&cleaned, |caps: &regex::Captures<'_>| {
        let tag = &caps[0];
        let lower = tag.to_ascii_lowercase();
        let embedded = lower
            .split("src=")
            .nth(1)
            .map(|rest| rest.trim_start_matches(['"', '\'']).starts_with("data:"))
            .unwrap_or(false);
        if embedded {
            tag.to_owned()
        } else {
            String::new()
        }
    });
    let cleaned = STYLE_ATTR.replace_all(&cleaned, |found: &regex::Captures<'_>| {
        quote_style::without_remote_urls(&found[0]).into_owned()
    });
    styled_quote(
        html,
        body.map_or("", |section| section.attributes),
        cleaned.trim(),
    )
}

/// `inner` in a block of its own that carries the original's style sheets and
/// the look of its `<body>`; `inner` alone when the original had neither.
fn styled_quote(original: &str, body_attributes: &str, inner: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    original.hash(&mut hasher);
    let scope = format!("rmq-{:08x}", hasher.finish() as u32);
    let sheets = quote_style::scoped_sheets(original, &scope);
    let attribute = |name: &str| {
        BODY_ATTR
            .captures_iter(body_attributes)
            .find(|found| found[1].eq_ignore_ascii_case(name))
            .map(|found| found[2].to_owned())
    };
    let mut style = String::new();
    if let Some(color) = attribute("bgcolor") {
        style.push_str(&format!("background-color:{color};"));
    }
    if let Some(color) = attribute("text") {
        style.push_str(&format!("color:{color};"));
    }
    if let Some(own) = attribute("style") {
        style.push_str(&quote_style::without_remote_urls(&own));
    }
    let class = attribute("class");
    let dir = attribute("dir");
    if inner.is_empty()
        || (sheets.is_empty() && style.is_empty() && class.is_none() && dir.is_none())
    {
        return inner.to_owned();
    }
    let mut out = format!("<div class=\"{scope}");
    if let Some(class) = class {
        out.push(' ');
        out.push_str(&class);
    }
    out.push('"');
    if let Some(dir) = dir {
        out.push_str(&format!(" dir=\"{dir}\""));
    }
    if !style.is_empty() {
        out.push_str(&format!(" style=\"{style}\""));
    }
    out.push('>');
    if !sheets.is_empty() {
        out.push_str("<style>");
        out.push_str(&sheets);
        out.push_str("</style>");
    }
    out.push_str(inner);
    out.push_str("</div>");
    out
}

/// The text of `html` with each link's address after its words; `None` when it
/// has no web links, so the text the message came with is as good.
pub fn text_with_links(html: &str) -> Option<String> {
    static DROP: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(r"(?is)<(style|title)\b[^>]*>.*?</(style|title)\s*>").unwrap()
    });
    static LINK: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(r#"(?is)<a\b[^>]*?\shref\s*=\s*"(https?://[^"]*)"[^>]*>(.*?)</a\s*>"#)
            .unwrap()
    });
    if !LINK.is_match(html) {
        return None;
    }
    let html = DROP.replace_all(html, "");
    let marked = LINK.replace_all(&html, |found: &regex::Captures<'_>| {
        let (address, words) = (&found[1], &found[2]);
        if words.trim() == address {
            words.to_owned()
        } else {
            format!("{words} &lt;{address}&gt;")
        }
    });
    let text = mail_parser::decoders::html::html_to_text(&marked);
    (!text.trim().is_empty()).then(|| text.trim().to_owned())
}

/// The picture type of `bytes` from its first bytes, for the types mail
/// programs show: PNG, JPEG, GIF and WebP. Never from a file name.
pub fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Quote a message body for reply/forward.
pub fn quote_body(original_text: &str, from: &Address, date_ms: i64) -> String {
    let when = chrono::DateTime::from_timestamp_millis(date_ms)
        .map(|d| d.format("%a, %b %-d, %Y at %-I:%M %p").to_string())
        .unwrap_or_default();
    let who = from.name.as_deref().unwrap_or(&from.email);
    let prefix = format!("\n\nOn {when}, {who} <{}> wrote:\n", from.email);
    let quoted_len = original_text.lines().fold(0usize, |bytes, line| {
        bytes.saturating_add(line.len()).saturating_add(3)
    });
    let mut quoted = String::with_capacity(prefix.len().saturating_add(quoted_len));
    quoted.push_str(&prefix);
    for line in original_text.lines() {
        quoted.push_str("> ");
        quoted.push_str(line);
        quoted.push('\n');
    }
    quoted
}

/// Strip Re:/Fwd: prefixes and normalize whitespace/case for subject threading.
pub fn normalize_subject(subject: &str) -> String {
    static PREFIX: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(r"(?i)^\s*((re|fwd?|fw|aw|sv)\s*(\[\d+\])?\s*:\s*)+").unwrap()
    });
    static BRACKETS: Lazy<regex::Regex> =
        Lazy::new(|| regex::Regex::new(r"^\s*\[[^\]]{1,60}\]\s*").unwrap());
    let s = PREFIX.replace(subject, "");
    let s = BRACKETS.replace(&s, "");
    s.trim().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_split_between_two_encoded_words_is_joined_in_names_too() {
        let raw = b"From: =?UTF-8?Q?Jos=C3?= =?UTF-8?Q?=A9?= <jose@example.org>\r\n\
                    To: Ann <ann@example.org>, =?UTF-8?B?UmVuw6k=?= <r@example.org>\r\n\r\nx";
        let headers = parse_message(raw).unwrap().headers;
        assert_eq!(headers.from.unwrap().name.as_deref(), Some("Jos\u{e9}"));
        assert_eq!(headers.to[1].name.as_deref(), Some("Ren\u{e9}"));
    }

    #[test]
    fn base64_without_its_padding_keeps_every_byte() {
        // "abcd" and "abcde" without their closing "==" and "=".
        for (encoded, expected) in [("YWJjZA", "abcd"), ("YWJjZGU", "abcde")] {
            for (kind, name) in [
                ("application/octet-stream", "a.bin"),
                ("text/plain", "a.txt"),
            ] {
                let raw = format!(
                    "Subject: s\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
                     --b\r\nContent-Type: text/plain\r\n\r\nHello\r\n\
                     --b\r\nContent-Type: {kind}\r\nContent-Transfer-Encoding: base64\r\n\
                     Content-Disposition: attachment; filename={name}\r\n\r\n{encoded}\r\n--b--\r\n"
                );
                let parsed = parse_message(raw.as_bytes()).unwrap();
                assert_eq!(parsed.attachments[0].size, expected.len() as i64, "{kind}");
                let (bytes, _) = extract_attachment(raw.as_bytes(), "0").unwrap();
                assert_eq!(bytes, expected.as_bytes(), "{kind}");
            }
            let header =
                "Content-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n";
            assert_eq!(
                decode_attachment_section(header.as_bytes(), encoded.as_bytes()).unwrap(),
                expected.as_bytes()
            );
        }
    }

    #[test]
    fn submission_marker_survives_message_id_rewrite() {
        let mut message = outgoing("content", None);
        message.message_id = Some("stable-submission@test.dev");
        let (id, raw) = build_message(&message).unwrap();
        let raw = String::from_utf8(raw).unwrap();
        let rewritten = raw.replace(
            &format!("Message-ID: {id}"),
            "Message-ID: <rewritten@server>",
        );
        let parsed = parse_header_block(rewritten.as_bytes()).unwrap();
        assert_eq!(parsed.message_id.as_deref(), Some("rewritten@server"));
        assert_eq!(
            parsed.submission_id.as_deref(),
            Some("stable-submission@test.dev")
        );
    }

    #[test]
    fn image_extraction_preserves_invalid_neighbors_and_unterminated_tail() {
        let invalid = "<img src=\"data:image/png;base64,%%%\">";
        assert!(matches!(
            extract_data_uri_images(invalid).0,
            std::borrow::Cow::Borrowed(_)
        ));
        let tail = "<img src=\"data:image/png;base64,unterminated";
        let html = format!("é{invalid}<img src=\"data:image/png;base64,AAE=\">{invalid}{tail}");
        let (rewritten, images) = extract_data_uri_images(&html);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].bytes, [0, 1]);
        assert_eq!(
            rewritten,
            format!(
                "é{invalid}<img src=\"cid:{}\">{invalid}{tail}",
                images[0].cid
            )
        );
    }

    #[test]
    fn borrowed_attachment_keeps_source_and_round_trips_large_bytes() {
        let mut message = outgoing("body", None);
        message.attachments.push(OutgoingAttachment {
            filename: "é-large.bin".into(),
            mime_type: "application/octet-stream".into(),
            bytes: vec![0x93; 1024 * 1024],
        });
        let pointer = message.attachments[0].bytes.as_ptr();
        let (_, raw) = build_message(&message).unwrap();
        assert_eq!(message.attachments[0].bytes.as_ptr(), pointer);
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        let part = parsed.attachments().next().unwrap();
        assert_eq!(part.attachment_name(), Some("é-large.bin"));
        assert_eq!(part.contents(), message.attachments[0].bytes);
    }

    #[test]
    fn parsed_body_retains_decoded_unicode_and_generated_html_text() {
        let raw = b"From: alice@example.com\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nH=C3=A9llo";
        assert_eq!(parse_message(raw).unwrap().text.as_deref(), Some("Héllo"));
        let raw = b"From: alice@example.com\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Hello <b>mail</b></p>";
        let parsed = parse_message(raw).unwrap();
        assert!(parsed.text.unwrap().contains("Hello mail"));
        assert!(parsed.html.unwrap().contains("<b>mail</b>"));
    }

    #[test]
    fn cid_rewrite_preserves_unknown_markup_and_reuses_repeated_payload() {
        let uri = format!("data:image/png;base64,{}", "A".repeat(4096));
        let map = std::collections::HashMap::from([("logo".to_owned(), uri.clone())]);
        let html = "é<img SRC='cid: <logo> '><img src=\"cid:logo\"><img src='cid: missing '>";
        let expected = format!("é<img src=\"{uri}\"><img src=\"{uri}\"><img src='cid: missing '>");
        let rewritten = rewrite_cid_src(html, &map);
        assert_eq!(rewritten, expected);
        assert_eq!(rewritten.capacity(), rewritten.len());
        assert_eq!(
            rewrite_cid_src(html, &std::collections::HashMap::new()),
            html
        );
    }

    #[test]
    fn thread_references_preserve_reply_order_and_skip_repeated_ancestors() {
        let raw = b"From: a@example.com\r\nIn-Reply-To: <latest@example.com>\r\nReferences: <root@example.com> <latest@example.com> <root@example.com> <middle@example.com>\r\n\r\nbody";
        assert_eq!(
            parse_message(raw).unwrap().headers.references,
            [
                "latest@example.com",
                "root@example.com",
                "middle@example.com"
            ]
        );
    }

    #[test]
    fn html_signature_recognizes_bom_case_and_xml_without_decoding() {
        assert!(decoded_looks_like_html(
            b"\xef\xbb\xbf \r\n<HTML><body>mail"
        ));
        assert!(decoded_looks_like_html(b"<?XML version='1.0'?><HTML>\xff"));
        assert!(!decoded_looks_like_html(b"\xff<HTML>"));
        assert!(!decoded_looks_like_html(b"plain <html> text"));
        let mut xml = b"<?xml".to_vec();
        xml.resize(1024, b' ');
        xml.extend_from_slice(b"<html>");
        assert!(!decoded_looks_like_html(&xml));
    }

    #[test]
    fn transfer_header_detection_preserves_line_and_unicode_boundaries() {
        assert!(header_declares_base64(
            "Content-Transfer-Encoding: \u{2003}BaSe64\u{2003}\r\n".as_bytes()
        ));
        assert!(!header_declares_base64(
            b"X-Content-Transfer-Encoding: base64\r\n"
        ));
        assert!(!header_declares_base64(
            "éContent-Transfer-Encoding: base64".as_bytes()
        ));
        assert!(header_declares_qp(
            b"Content-Transfer-Encoding: QUOTED-PRINTABLE\r\n"
        ));
        assert!(header_declares_qp(b"\xff quoted-printable"));
    }

    #[test]
    fn base64_transfer_accepts_wrapping_and_missing_padding() {
        for encoded in [b"aGVsbG8=".as_slice(), b"aGVsbG8", b"aG Vs\r\nbG8=\t"] {
            assert_eq!(
                decode_base64_transfer(encoded).as_deref(),
                Some(b"hello".as_slice())
            );
        }
        assert_eq!(decode_base64_transfer(b" \r\n\t"), Some(Vec::new()));
        assert!(decode_base64_transfer(b"%%%invalid").is_none());
    }

    #[test]
    fn automated_sender_prefixes_preserve_case_tags_and_utf8() {
        for email in [
            "NoReply+ticket@example.com",
            "MAILER-DAEMON@example.com",
            "ALERTé@example.com",
        ] {
            assert!(robot_sender(email), "{email}");
        }
        for email in [
            "éalert@example.com",
            "alice+NOREPLY@example.com",
            "no@example.com",
        ] {
            assert!(!robot_sender(email), "{email}");
        }
        let raw = b"From: alice@example.com\r\nPrecedence: BuLk\r\n\r\nbody";
        assert!(parse_message(raw).unwrap().headers.is_automated);
    }

    #[test]
    fn aligned_sender_falls_through_to_misaligned_transmitter() {
        let raw = b"From: Alice <alice@corp.com>\r\nSender: Delegate <sender@MAIL.corp.COM>\r\nReturn-Path: <bounce@esp.example>\r\nDKIM-Signature: v=1; d=dkim.example;\r\n\r\nbody";
        assert_eq!(
            parse_message(raw).unwrap().headers.via.as_deref(),
            Some("bounce@esp.example")
        );
        let raw = b"From: alice@corp.com\r\nSender: sender@mail.corp.com\r\nReturn-Path: <bounce@corp.com>\r\nDKIM-Signature: v=1; d=dkim.example;\r\n\r\nbody";
        assert_eq!(
            parse_message(raw).unwrap().headers.via.as_deref(),
            Some("dkim.example")
        );
    }

    #[test]
    fn a_character_split_between_two_encoded_words_is_joined() {
        let raw = b"From: a@example.org\r\nSubject: =?UTF-8?Q?split_=E2?= =?UTF-8?Q?=9C=93_mid_char?=\r\n\r\nbody\r\n";
        assert_eq!(
            parse_message(raw).unwrap().headers.subject,
            "split \u{2713} mid char"
        );
        let raw =
            b"From: a@example.org\r\nSubject: =?UTF-8?B?4pw=?= =?UTF-8?B?kw==?= ok\r\n\r\nbody\r\n";
        assert_eq!(parse_message(raw).unwrap().headers.subject, "\u{2713} ok");
        // Ordinary subjects are untouched.
        let raw = b"From: a@example.org\r\nSubject: =?UTF-8?Q?caf=C3=A9?= =?ISO-8859-1?Q?_na=EFve?=\r\n\r\nbody\r\n";
        assert_eq!(
            parse_message(raw).unwrap().headers.subject,
            "caf\u{e9} na\u{ef}ve"
        );
    }

    #[test]
    fn normalizes_subjects() {
        assert_eq!(normalize_subject("Re: Re: Hello World"), "hello world");
        assert_eq!(normalize_subject("Fwd: [team] Standup"), "standup");
        assert_eq!(normalize_subject("FW: RE: x"), "x");
    }

    #[test]
    fn parses_simple_message() {
        let raw = b"Message-ID: <abc@example.com>\r\nFrom: Alice <alice@example.com>\r\nTo: Bob <bob@example.com>\r\nSubject: Hi\r\nDate: Mon, 1 Jan 2024 10:00:00 +0000\r\nContent-Type: text/plain\r\n\r\nHello Bob!\r\n";
        let parsed = parse_message(raw).unwrap();
        assert_eq!(parsed.headers.subject, "Hi");
        assert_eq!(
            parsed.headers.from.as_ref().unwrap().email,
            "alice@example.com"
        );
        assert!(parsed.text.unwrap().contains("Hello Bob"));
    }

    #[test]
    fn attachment_with_content_id_is_not_inline() {
        let raw = b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: Raport\r\nContent-Type: multipart/mixed; boundary=b1\r\n\r\n--b1\r\nContent-Type: text/plain\r\n\r\nHi\r\n--b1\r\nContent-Type: application/msword; name=\"raport.docx\"\r\nContent-Disposition: attachment; filename=\"raport.docx\"\r\nContent-ID: <f_mqkxxopb0>\r\nContent-Transfer-Encoding: base64\r\n\r\nAAAA\r\n--b1--\r\n";
        let parsed = parse_message(raw).unwrap();
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(
            parsed.attachments[0].filename.as_deref(),
            Some("raport.docx")
        );
        assert!(!parsed.attachments[0].is_inline);
    }

    #[test]
    fn embedded_image_with_content_id_stays_inline() {
        let raw = b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: Newsletter\r\nContent-Type: multipart/related; boundary=b1\r\n\r\n--b1\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:logo@cid\">\r\n--b1\r\nContent-Type: image/png\r\nContent-Disposition: inline; filename=\"logo.png\"\r\nContent-ID: <logo@cid>\r\nContent-Transfer-Encoding: base64\r\n\r\nAAAA\r\n--b1--\r\n";
        let parsed = parse_message(raw).unwrap();
        assert_eq!(parsed.attachments.len(), 1);
        assert!(parsed.attachments[0].is_inline);
    }

    #[test]
    fn captures_raw_list_unsubscribe_headers() {
        // mail-parser types List-Unsubscribe as an Address header, which once
        // made as_text() return None and left the DB column empty. The value
        // here is folded across lines to exercise unfolding too.
        let raw = b"From: news@example.com\r\nTo: bob@example.com\r\nSubject: Weekly\r\nList-Unsubscribe: <https://example.com/unsub?u=1>,\r\n <mailto:leave@example.com>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\nContent-Type: text/plain\r\n\r\nhi\r\n";
        let parsed = parse_message(raw).unwrap();
        assert_eq!(
            parsed.headers.list_unsubscribe.as_deref(),
            Some("<https://example.com/unsub?u=1>, <mailto:leave@example.com>")
        );
        assert_eq!(
            parsed.headers.list_unsubscribe_post.as_deref(),
            Some("List-Unsubscribe=One-Click")
        );
    }

    #[test]
    fn accepts_receiver_stamped_bimi_pass() {
        let raw = concat!(
            "Authentication-Results: mx.example; dkim=pass header.d=brand.example;\r\n",
            " dmarc=pass header.from=brand.example; bimi=pass header.d=brand.example\r\n",
            "From: Brand <hello@brand.example>\r\nSubject: hi\r\n\r\nbody"
        );
        let headers = parse_message(raw.as_bytes()).unwrap().headers;
        assert_eq!(headers.sender_verification, SenderVerification::Bimi);
    }

    #[test]
    fn bimi_authority_pass_is_a_verified_brand() {
        let raw = concat!(
            "Authentication-Results: mx.example; bimi=pass header.d=brand.example ",
            "header.selector=default policy.authority=pass\r\n",
            "From: Brand <hello@brand.example>\r\nSubject: hi\r\n\r\nbody"
        );
        let headers = parse_message(raw.as_bytes()).unwrap().headers;
        assert_eq!(headers.sender_verification, SenderVerification::Brand);
    }

    #[test]
    fn aligned_dmarc_and_dkim_authenticate_the_visible_domain() {
        let raw = concat!(
            "Authentication-Results: mx.example; dkim=pass header.d=brand.example; ",
            "dmarc=pass header.from=brand.example\r\n",
            "From: Brand <hello@brand.example>\r\nSubject: hi\r\n\r\nbody"
        );
        assert_eq!(
            parse_message(raw.as_bytes())
                .unwrap()
                .headers
                .sender_verification,
            SenderVerification::Domain
        );
    }

    #[test]
    fn microsoft_compauth_pass_authenticates_sender() {
        let raw = concat!(
            "Authentication-Results: spf=pass smtp.mailfrom=sender.example; ",
            "dkim=none; dmarc=none; compauth=pass reason=109\r\n",
            "From: Sender <hello@sender.example>\r\nSubject: hi\r\n\r\nbody"
        );
        assert_eq!(
            parse_message(raw.as_bytes())
                .unwrap()
                .headers
                .sender_verification,
            SenderVerification::Microsoft
        );
    }

    #[test]
    fn spf_or_unaligned_dkim_never_earn_a_badge() {
        for authentication in [
            "spf=pass smtp.mailfrom=brand.example",
            "dmarc=pass header.from=brand.example; dkim=none",
            "dmarc=pass header.from=brand.example; dkim=pass header.d=attacker.example",
        ] {
            let raw = format!(
                "Authentication-Results: mx.example; {authentication}\r\nFrom: Brand <hello@brand.example>\r\nSubject: hi\r\n\r\nbody"
            );
            assert_eq!(
                parse_message(raw.as_bytes())
                    .unwrap()
                    .headers
                    .sender_verification,
                SenderVerification::None,
                "unexpected verification for {authentication}"
            );
        }
    }

    #[test]
    fn ignores_a_lower_forged_authentication_results_field() {
        let raw = concat!(
            "Authentication-Results: mx.receiver.example; dmarc=fail header.from=brand.example\r\n",
            "Authentication-Results: attacker.example; dkim=pass header.d=brand.example; ",
            "dmarc=pass header.from=brand.example; bimi=pass policy.authority=pass\r\n",
            "From: Brand <hello@brand.example>\r\nSubject: hi\r\n\r\nbody"
        );
        let headers = parse_message(raw.as_bytes()).unwrap().headers;
        assert_eq!(headers.sender_verification, SenderVerification::None);
    }

    #[test]
    fn rejects_receiver_stamped_bimi_failure() {
        let raw = concat!(
            "Authentication-Results: mx.example; dmarc=fail header.from=brand.example; ",
            "bimi=fail header.d=brand.example\r\n",
            "From: Brand <hello@brand.example>\r\nSubject: hi\r\n\r\nbody"
        );
        assert_eq!(
            parse_message(raw.as_bytes())
                .unwrap()
                .headers
                .sender_verification,
            SenderVerification::None
        );
    }

    #[test]
    fn does_not_mistake_bimi_pass_in_a_comment_for_a_result() {
        let raw = concat!(
            "Authentication-Results: mx.example; dmarc=pass header.from=brand.example ",
            "(upstream said; bimi=pass policy.authority=pass)\r\n",
            "From: Brand <hello@brand.example>\r\nSubject: hi\r\n\r\nbody"
        );
        assert_eq!(
            parse_message(raw.as_bytes())
                .unwrap()
                .headers
                .sender_verification,
            SenderVerification::None
        );
    }

    #[test]
    fn html_snippets_extract_readable_text_without_double_decoding() {
        let html = "\n<div style=\"font-weight:bold\">Dear <b>Alice</b> &amp; Bob<br>Welcome</div><script>hidden()</script>";
        let snippet = make_html_snippet(html);
        assert_eq!(snippet, "Dear Alice & Bob Welcome");
        assert!(!snippet.contains("&#"));
        assert!(!snippet.contains("&lt;"));
        assert!(!snippet.contains('<'));
        assert!(!snippet.contains("hidden"));

        // Only one HTML entity layer is decoded. This preserves text that is
        // intentionally displaying the literal string "&lt;div&gt;".
        assert_eq!(
            make_html_snippet("<div>&amp;lt;div&amp;gt;</div>"),
            "&lt;div&gt;"
        );
        assert_eq!(make_snippet("2 < 3 &amp; 4"), "2 < 3 &amp; 4");
        assert_eq!(
            make_body_snippet(Some("\r\n\t"), Some("<p>HTML fallback</p>")),
            "HTML fallback"
        );
    }

    #[test]
    fn sanitizing_html_drops_data_links_and_refreshes() {
        let cleaned = sanitize_html(
            "<html><head><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">\
             <meta name=\"viewport\" content=\"width=device-width\"></head><body>\
             <a href=\"data:text/html,<p>Sign in</p>\">One</a>\
             <a href=\" \tDa\nTa:text/html,x\">Two</a>\
             <a href=\"https://example.com/data:x\">Three</a>\
             <img src=\"data:image/png;base64,iVBORw0KGgo=\" alt=\"Logo\"></body></html>",
        );
        assert!(!cleaned.contains("http-equiv"), "cleaned: {cleaned}");
        assert!(cleaned.contains("name=\"viewport\""), "cleaned: {cleaned}");
        assert!(!cleaned.contains("text/html"), "cleaned: {cleaned}");
        assert!(cleaned.contains(">One</a>"), "cleaned: {cleaned}");
        assert!(cleaned.contains(">Two</a>"), "cleaned: {cleaned}");
        assert!(
            cleaned.contains("href=\"https://example.com/data:x\""),
            "cleaned: {cleaned}"
        );
        assert!(
            cleaned.contains("src=\"data:image/png;base64,iVBORw0KGgo=\""),
            "cleaned: {cleaned}"
        );
    }

    #[test]
    fn a_quoted_original_keeps_its_formatting_but_not_its_scripts_or_remote_pictures() {
        let html = "<html><head><title>T</title><style>p{color:red}</style></head><body><p>Hello <b>world</b></p><img src=\"https://track.example/p.gif\"><img src=\"cid:logo\"><img src=\"data:image/png;base64,AAAA\"><script>x()</script><table><tr><td>cell</td></tr></table></body></html>";
        let quoted = quotable_html(html);
        assert!(quoted.contains("<p>Hello <b>world</b></p>"), "{quoted}");
        assert!(quoted.contains(" p{color:red}</style>"), "{quoted}");
        assert!(quoted.contains("<td>cell</td>"), "{quoted}");
        assert!(quoted.contains("data:image/png"), "{quoted}");
        for gone in [
            "<script",
            "track.example",
            "cid:logo",
            "<title",
            "<html",
            "<body",
        ] {
            assert!(!quoted.contains(gone), "{gone} in {quoted}");
        }
        // A fragment with no body tag is taken whole.
        assert_eq!(quotable_html("  <p>x</p> "), "<p>x</p>");
        assert_eq!(quotable_html(""), "");
    }

    #[test]
    fn html_nested_absurdly_deep_is_cut_and_ordinary_mail_is_not() {
        let deep = "<div>".repeat(200_000);
        let started = std::time::Instant::now();
        let cleaned = sanitize_html(&deep);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(cleaned.matches("<div>").count() <= MAX_HTML_NESTING);

        // Unclosed paragraphs and list items are not nesting.
        let sloppy = format!("<body>{}</body>", "<p>x<li>y".repeat(5000));
        assert_eq!(sanitize_html(&sloppy).matches("<p>").count(), 5000);
        // Tags inside a script do not count.
        let scripted = format!("<script>{}</script><p>kept</p>", "<div>".repeat(5000));
        assert!(sanitize_html(&scripted).contains("kept"));
        // Closed nesting well under the limit is untouched.
        let normal = format!("{}x{}", "<div>".repeat(300), "</div>".repeat(300));
        assert_eq!(sanitize_html(&normal).matches("<div>").count(), 300);
    }

    #[test]
    fn sanitizing_html_drops_windows_network_paths() {
        let cleaned = sanitize_html(
            "<body><a href=\"\\\\attacker\\share\\x\">One</a>\
             <a href=\" \t/\\attacker/share\">Two</a>\
             <img src=\"\\\\attacker\\share\\p.png\">\
             <a href=\"https://example.com/a\\b\">Three</a>\
             <a href=\"/relative/path\">Four</a></body>",
        );
        assert!(!cleaned.contains("attacker"), "cleaned: {cleaned}");
        assert!(cleaned.contains(">One</a>") && cleaned.contains(">Two</a>"));
        assert!(
            cleaned.contains("href=\"https://example.com/a"),
            "cleaned: {cleaned}"
        );
        assert!(
            cleaned.contains("href=\"/relative/path\""),
            "cleaned: {cleaned}"
        );
    }

    #[test]
    fn reads_flowed_messages_back_into_paragraphs() {
        let parsed = parse_message(
            b"Content-Type: text/plain; charset=utf-8; format=flowed; delsp=yes\r\n\r\n\
              A long line that was wrapped by the sender ends in a space \r\n\
              and carries on here.\r\n\r\nNext paragraph.\r\n",
        )
        .unwrap();
        let text = parsed.text.unwrap();
        assert!(
            text.contains("wrapped by the sender ends in a spaceand carries on here."),
            "{text:?}"
        );
        assert!(text.contains("\nNext paragraph."), "{text:?}");
        // Without the parameter every line break is kept.
        let fixed = parse_message(
            b"Content-Type: text/plain; charset=utf-8\r\n\r\nline one \r\nline two\r\n",
        )
        .unwrap();
        let fixed = fixed.text.unwrap();
        assert!(
            fixed.contains("line one") && !fixed.contains("line one line two"),
            "{fixed:?}"
        );
    }

    #[test]
    fn display_names_keep_no_bidirectional_controls() {
        assert_eq!(display_name(" \u{202E} "), None);
        let parsed = parse_message(
            "From: \"PayPal \u{202E}ecivres\" <x@example.com>\r\n\
             To: \"\u{2067}Ana\u{2069}\" <ana@example.com>\r\n\
             Subject: Hi\r\n\r\nbody\r\n"
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            parsed.headers.from.unwrap().name.as_deref(),
            Some("PayPal ecivres")
        );
        assert_eq!(parsed.headers.to[0].name.as_deref(), Some("Ana"));
    }

    #[test]
    fn sanitizing_html_keeps_css_but_removes_scripts() {
        let cleaned = sanitize_html(
            r#"<style>body { font-family: Georgia, serif; }</style><script>alert(1)</script><p>Mail</p>"#,
        );

        assert!(
            cleaned.contains("font-family: Georgia"),
            "cleaned: {cleaned}"
        );
        assert!(!cleaned.contains("<script"), "cleaned: {cleaned}");
        assert!(!cleaned.contains("alert(1)"), "cleaned: {cleaned}");
        assert!(cleaned.contains("<p>Mail</p>"), "cleaned: {cleaned}");
    }

    #[test]
    fn document_tag_scan_preserves_case_boundaries_and_quoted_angles() {
        let html = "é界<HTML class='a'><HEAD><TITLE>x</TITLE></HEAD><bodyguard>skip</bodyguard><BoDy data-test='>'>👩‍🚀</bOdY></HTML>";
        let body = html_document_section(html, "body").unwrap();
        assert_eq!(body.attributes, " data-test='>'");
        assert_eq!(body.content, "👩‍🚀");
        assert_eq!(
            html_document_section(html, "head").unwrap().content,
            "<TITLE>x</TITLE>"
        );
        assert!(html_document_section("<bodyguard>x</bodyguard>", "body").is_none());
        assert_eq!(
            html_document_section("<BODY>unterminated é", "body")
                .unwrap()
                .content,
            "unterminated é"
        );
        assert!(find_html_tag("é<body>x</body>", "body", 1, false).is_some());
    }

    #[test]
    fn sanitizing_complete_html_preserves_document_css_boundary_and_safe_hooks() {
        let cleaned = sanitize_html(
            r#"<!doctype html><html class="mail" style="margin:0"><head>
                <title>Preview metadata</title>
                <meta name="viewport" content="width=device-width">
                <style>.hidden{display:none}.content{height:40px}</style>
                <script>document.body.remove()</script>
            </head><body id="message" class="campaign" style="margin:0" onload="steal()">
                <span class="hidden">Hidden preview</span><div class="content">Visible body</div>
            </body></html>"#,
        );

        assert!(cleaned.starts_with("<html"), "cleaned: {cleaned}");
        assert!(cleaned.contains("<head>"), "cleaned: {cleaned}");
        assert!(
            cleaned.contains("<title>Preview metadata</title>"),
            "cleaned: {cleaned}"
        );
        assert!(cleaned.contains("class=\"hidden\""), "cleaned: {cleaned}");
        assert!(cleaned.contains("id=\"message\""), "cleaned: {cleaned}");
        assert!(cleaned.contains("class=\"campaign\""), "cleaned: {cleaned}");
        assert!(cleaned.contains("style=\"margin:0\""), "cleaned: {cleaned}");
        assert!(!cleaned.contains("onload"), "cleaned: {cleaned}");
        assert!(!cleaned.contains("document.body"), "cleaned: {cleaned}");
        assert!(!cleaned.contains("steal()"), "cleaned: {cleaned}");
        assert!(
            cleaned.find("</head>").expect("head should close")
                < cleaned
                    .find("Hidden preview")
                    .expect("body should follow head"),
            "cleaned: {cleaned}"
        );
    }

    fn outgoing<'a>(text: &'a str, html: Option<&'a str>) -> OutgoingMessage<'a> {
        OutgoingMessage {
            from: Address {
                name: Some("Me".into()),
                email: "me@example.com".into(),
            },
            reply_to: None,
            to: &[],
            cc: &[],
            bcc: &[],
            subject: "s",
            body_text: text,
            body_html: html,
            in_reply_to: None,
            references: &[],
            message_id: None,
            message_id_domain: "example.com",
            attachments: Vec::new(),
        }
    }

    #[test]
    fn text_goes_out_flowed() {
        let text = "word ".repeat(40);
        let text = text.trim_end();
        let (_, raw) = build_message(&outgoing(text, None)).unwrap();
        let message = mail_parser::MessageParser::default().parse(&raw).unwrap();
        let content_type = message.text_part(0).unwrap().content_type().unwrap();
        assert_eq!(content_type.attribute("charset"), Some("utf-8"));
        assert_eq!(content_type.attribute("format"), Some("flowed"));
        assert_eq!(content_type.attribute("delsp"), Some("no"));
        let written = String::from_utf8(raw.clone()).unwrap();
        let (_, body) = written.split_once("\r\n\r\n").unwrap();
        assert!(
            written.contains("Content-Transfer-Encoding: 7bit\r\n"),
            "{written}"
        );
        assert!(body.split("\r\n").all(|line| line.len() <= 72), "{body}");
        assert_eq!(parse_message(&raw).unwrap().text.as_deref(), Some(text));

        // Beyond ASCII it goes as 8bit, not quoted-printable (RFC 3676
        // section 4.2).
        let (_, raw) = build_message(&outgoing("Grüße aus Berlin", None)).unwrap();
        let written = String::from_utf8(raw).unwrap();
        assert!(
            written.contains("Content-Transfer-Encoding: 8bit\r\n\r\nGrüße aus Berlin"),
            "{written}"
        );

        // So does the text beside HTML.
        let (_, raw) = build_message(&outgoing(text, Some("<p>rich</p>"))).unwrap();
        let message = mail_parser::MessageParser::default().parse(&raw).unwrap();
        let content_type = message.text_part(0).unwrap().content_type().unwrap();
        assert_eq!(content_type.attribute("format"), Some("flowed"));
        let parsed = parse_message(&raw).unwrap();
        assert_eq!(parsed.text.as_deref().map(str::trim_end), Some(text));
    }

    #[test]
    fn a_line_too_long_for_smtp_goes_as_base64_and_reads_back() {
        let text = "x".repeat(5000);
        let (_, raw) = build_message(&outgoing(&text, None)).unwrap();
        let written = String::from_utf8(raw.clone()).unwrap();
        assert!(written.lines().all(|line| line.len() <= 998), "{written}");
        assert_eq!(
            parse_message(&raw)
                .unwrap()
                .text
                .as_deref()
                .map(str::trim_end),
            Some(text.as_str())
        );
    }

    #[test]
    fn html_body_builds_multipart_alternative() {
        let (_, raw) = build_message(&outgoing("plain", Some("<b>rich</b>"))).unwrap();
        let s = String::from_utf8_lossy(&raw);
        assert!(s.contains("multipart/alternative"), "raw:\n{s}");
        assert!(s.contains("text/html"));
        assert!(s.contains("text/plain"));
    }

    #[test]
    fn text_only_message_stays_plain() {
        let (_, raw) = build_message(&outgoing("plain", None)).unwrap();
        let s = String::from_utf8_lossy(&raw);
        assert!(!s.contains("text/html"));
        assert!(!s.contains("Reply-To:"));
    }

    #[test]
    fn identity_reply_to_is_written_as_a_header() {
        let mut message = outgoing("plain", None);
        message.reply_to = Some(Address {
            name: None,
            email: "desk@example.com".into(),
        });
        let (_, raw) = build_message(&message).unwrap();
        let s = String::from_utf8_lossy(&raw);
        assert!(s.contains("Reply-To: <desk@example.com>"), "raw:\n{s}");
    }

    #[test]
    fn caller_supplied_message_id_is_stable_and_header_safe() {
        let mut message = outgoing("plain", None);
        message.message_id = Some("<stable.retry@example.com>");
        let (first_id, first) = build_message(&message).unwrap();
        let (second_id, second) = build_message(&message).unwrap();
        assert_eq!(first_id, "<stable.retry@example.com>");
        assert_eq!(first_id, second_id);
        assert!(String::from_utf8_lossy(&first).contains("stable.retry@example.com"));
        assert!(String::from_utf8_lossy(&second).contains("stable.retry@example.com"));

        message.message_id = Some("bad\r\nBcc: injected@example.com");
        let (generated, raw) = build_message(&message).unwrap();
        assert_ne!(generated, "<bad\r\nBcc: injected@example.com>");
        assert!(!String::from_utf8_lossy(&raw).contains("Bcc: injected@example.com"));
    }

    #[test]
    fn a_read_receipt_request_gives_one_clean_address() {
        let parse = |value: &str| {
            let raw = format!(
                "From: a@example.org\r\nTo: b@example.org\r\nSubject: x\r\nDisposition-Notification-To: {value}\r\n\r\nbody\r\n"
            );
            parse_message(raw.as_bytes()).unwrap().headers.receipt_to
        };
        assert_eq!(parse("a@example.org").as_deref(), Some("a@example.org"));
        assert_eq!(
            parse("Anna Lee <anna@example.org>, other@example.org").as_deref(),
            Some("anna@example.org")
        );
        assert_eq!(parse("not an address"), None);
        assert_eq!(parse("a@b"), None);
        assert_eq!(parse("<a@b@c.org>"), None);
        assert_eq!(first_email("a b@example.org"), None);
        let raw = "From: a@example.org\r\nSubject: x\r\n\r\nbody\r\n";
        assert_eq!(
            parse_message(raw.as_bytes()).unwrap().headers.receipt_to,
            None
        );
    }

    #[test]
    fn received_importance_is_read_from_the_headers() {
        let parse = |extra: &str| {
            let raw = format!(
                "From: a@example.org\r\nTo: b@example.org\r\nSubject: x\r\n{extra}\r\nbody\r\n"
            );
            parse_message(raw.as_bytes()).unwrap().headers.importance
        };
        assert_eq!(parse(""), 0);
        assert_eq!(parse("Importance: High\r\n"), 1);
        assert_eq!(parse("X-Priority: 1 (Highest)\r\n"), 1);
        assert_eq!(parse("X-Priority: 2\r\n"), 1);
        assert_eq!(parse("Importance: low\r\n"), 2);
        assert_eq!(parse("X-Priority: 5 (Lowest)\r\n"), 2);
        assert_eq!(parse("X-Priority: 3 (Normal)\r\n"), 0);
        assert_eq!(parse("X-MSMail-Priority: High\r\n"), 1);
        // `Importance` wins over `X-Priority`.
        assert_eq!(parse("Importance: normal\r\nX-Priority: 1\r\n"), 0);
        assert_eq!(MailImportance::High.code(), 1);
        assert_eq!(MailImportance::Low.code(), 2);
    }

    #[test]
    fn importance_is_written_and_read_back() {
        assert!(MailImportance::Normal.headers().is_empty());
        assert_eq!(MailImportance::parse(" HIGH "), MailImportance::High);
        assert_eq!(MailImportance::parse("urgent"), MailImportance::Normal);
        let raw = insert_headers(
            b"Subject: x\r\n\r\nbody".to_vec(),
            &MailImportance::High.headers(),
        );
        let text = String::from_utf8(raw).unwrap();
        assert!(text.starts_with("Importance: high\r\nX-Priority: 1 (Highest)\r\n"));
        assert_eq!(
            MailImportance::from_headers(None, Some("1 (Highest)"), None),
            MailImportance::High
        );
        assert_eq!(
            MailImportance::from_headers(None, Some("5"), None),
            MailImportance::Low
        );
        assert_eq!(
            MailImportance::from_headers(Some("low"), Some("1"), None),
            MailImportance::Low
        );
        assert_eq!(
            MailImportance::from_headers(None, None, Some("High")),
            MailImportance::High
        );
        assert_eq!(
            MailImportance::from_headers(None, None, None),
            MailImportance::Normal
        );
    }

    #[test]
    fn line_breaks_in_subject_names_and_reply_ids_cannot_add_headers() {
        let mut message = outgoing("plain", None);
        message.subject = "Hello\r\nBcc: injected@example.com";
        let to = [Address {
            name: Some("Eve\r\nBcc: injected@example.com".into()),
            email: "eve@example.com".into(),
        }];
        message.to = &to;
        message.in_reply_to = Some("<a@example.com>\r\nBcc: injected@example.com");
        let references = vec!["<b@example.com>\r\nBcc: injected@example.com".to_string()];
        message.references = &references;
        // Either the builder refuses the input or it writes it without a
        // line break; it must never write a header the person did not set.
        if let Ok((_, raw)) = build_message(&message) {
            let text = String::from_utf8_lossy(&raw);
            let head = text.split("\r\n\r\n").next().unwrap_or_default();
            assert!(
                !head.lines().any(|l| l.trim_start().starts_with("Bcc:")),
                "injected header in:\n{head}"
            );
        }
    }

    #[test]
    fn owned_attachment_builder_preserves_attachment_content() {
        let mut message = outgoing("body", None);
        message.message_id = Some("stable.attachment@example.com");
        message.attachments.push(OutgoingAttachment {
            filename: "binary.bin".into(),
            mime_type: "application/octet-stream".into(),
            bytes: vec![0, 1, 2, 127, 128, 255],
        });
        let (borrowed_id, borrowed) = build_message(&message).unwrap();
        let (owned_id, owned) = build_message_owned(message).unwrap();
        assert_eq!(borrowed_id, owned_id);
        for raw in [&borrowed, &owned] {
            let parsed = mail_parser::MessageParser::default().parse(raw).unwrap();
            let parts: Vec<_> = parsed.attachments().collect();
            assert_eq!(parts.len(), 1);
            assert_eq!(parts[0].attachment_name(), Some("binary.bin"));
            assert_eq!(parts[0].contents(), &[0, 1, 2, 127, 128, 255]);
        }
    }

    #[test]
    fn large_owned_attachment_round_trips_without_truncation() {
        let mut message = outgoing("body", None);
        message.message_id = Some("stable.large@example.com");
        let payload = vec![0x5a; 1024 * 1024];
        message.attachments.push(OutgoingAttachment {
            filename: "large.bin".into(),
            mime_type: "application/octet-stream".into(),
            bytes: payload.clone(),
        });
        let (message_id, raw) = build_message_owned(message).unwrap();
        assert_eq!(message_id, "<stable.large@example.com>");
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        let part = parsed.attachments().next().unwrap();
        assert_eq!(part.attachment_name(), Some("large.bin"));
        assert_eq!(part.contents(), payload);
    }

    #[test]
    fn streamed_reply_quote_matches_original_for_unicode_and_line_endings() {
        for text in ["", "\n", "one", "one\n", "é\r\n界\n\n👩‍🚀", "one\r"] {
            for name in [None, Some("é界".to_owned())] {
                let from = Address {
                    name,
                    email: "sender@example.test".into(),
                };
                let timestamp = 1_700_000_000_000;
                let when = chrono::DateTime::from_timestamp_millis(timestamp)
                    .unwrap()
                    .format("%a, %b %-d, %Y at %-I:%M %p")
                    .to_string();
                let who = from.name.as_deref().unwrap_or(&from.email);
                let body: String = text.lines().map(|line| format!("> {line}\n")).collect();
                let expected = format!("\n\nOn {when}, {who} <{}> wrote:\n{body}", from.email);
                assert_eq!(quote_body(text, &from, timestamp), expected);
            }
        }
    }

    #[test]
    fn borrowed_domain_alignment_matches_case_and_dot_boundaries() {
        for (a, b) in [
            ("Sub.Example.COM.", " example.com "),
            ("badexample.com", "example.com"),
            ("é.EXAMPLE.com", "example.COM"),
            ("", "."),
            ("abc.", ""),
            ("é.com", "É.com"),
        ] {
            let old_a = a.trim().trim_end_matches('.').to_ascii_lowercase();
            let old_b = b.trim().trim_end_matches('.').to_ascii_lowercase();
            let expected = old_a == old_b
                || old_a.ends_with(&format!(".{old_b}"))
                || old_b.ends_with(&format!(".{old_a}"));
            assert_eq!(domains_aligned(a, b), expected, "{a} / {b}");
        }
    }

    #[test]
    fn outgoing_borrowed_headers_preserve_unicode_and_references() {
        let to = [Address {
            name: Some("é界".into()),
            email: "to@example.test".into(),
        }];
        let cc = [Address {
            name: None,
            email: "cc@example.test".into(),
        }];
        let bcc = [Address {
            name: Some("Hidden".into()),
            email: "bcc@example.test".into(),
        }];
        let references = vec!["<first@example.test>".into(), "second@example.test".into()];
        let mut message = outgoing("body", None);
        message.to = &to;
        message.cc = &cc;
        message.bcc = &bcc;
        message.in_reply_to = Some("<second@example.test>");
        message.references = &references;
        message.message_id = Some("<stable@example.test>");
        let (id, raw) = build_message_owned(message).unwrap();
        let parsed = parse_message(&raw).unwrap();
        assert_eq!(id, "<stable@example.test>");
        assert_eq!(parsed.headers.to[0].name.as_deref(), Some("é界"));
        assert_eq!(parsed.headers.cc[0].email, "cc@example.test");
        assert_eq!(parsed.headers.bcc[0].email, "bcc@example.test");
        assert!(
            parsed
                .headers
                .references
                .contains(&"first@example.test".to_owned())
        );
        assert!(
            parsed
                .headers
                .references
                .contains(&"second@example.test".to_owned())
        );
    }

    /// Microsoft 365 turns a posted MIME message into a draft or sends it only
    /// when it is well formed: CRLF line ends throughout (a bare LF fails the
    /// conversion), ASCII-only header lines, and lines within 998 bytes.
    #[test]
    fn outgoing_mime_is_strict_enough_for_microsoft_365() {
        let to = [Address {
            name: Some("Zoë Ångström 界".into()),
            email: "to@example.test".into(),
        }];
        let mut message = outgoing("one\ntwo\r\nthree\rfour\n\n", Some("<p>a</p>\n<p>é</p>"));
        message.to = &to;
        message.subject = "Réunion — état\ndu projet";
        message.attachments = vec![OutgoingAttachment {
            mime_type: "application/octet-stream".into(),
            filename: "résumé 界.bin".into(),
            bytes: vec![b'x'; 5_000],
        }];
        let (_, raw) = build_message_owned(message).unwrap();
        for (index, byte) in raw.iter().enumerate() {
            if *byte == b'\n' {
                assert!(
                    index > 0 && raw[index - 1] == b'\r',
                    "bare LF at byte {index}"
                );
            }
            if *byte == b'\r' {
                assert_eq!(raw.get(index + 1), Some(&b'\n'), "bare CR at byte {index}");
            }
        }
        let text = String::from_utf8_lossy(&raw);
        let (head, _) = text.split_once("\r\n\r\n").unwrap();
        assert!(
            head.is_ascii(),
            "a header line carries raw non-ASCII text:\n{head}"
        );
        assert!(!head.contains("\r\n\n") && !head.contains("\n\r"));
        assert!(
            text.split("\r\n").all(|line| line.len() <= 998),
            "a line is longer than 998 bytes"
        );
    }

    #[test]
    fn outgoing_html_without_embedded_images_is_borrowed() {
        let html = "<p>é界👩‍🚀</p>".repeat(100_000);
        let (rewritten, images) = extract_data_uri_images(&html);
        assert!(matches!(rewritten, std::borrow::Cow::Borrowed(_)));
        assert_eq!(rewritten.as_ptr(), html.as_ptr());
        assert!(images.is_empty());
    }

    #[test]
    fn embedded_image_rewrite_does_not_retain_base64_sized_capacity() {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(vec![7; 1024 * 1024]);
        let html = format!("<img src=\"data:image/png;base64,{encoded}\">");
        let (rewritten, images) = extract_data_uri_images(&html);
        let std::borrow::Cow::Owned(rewritten) = rewritten else {
            panic!("image must be rewritten")
        };
        assert_eq!(images[0].bytes.len(), 1024 * 1024);
        assert!(rewritten.capacity() < 1024);
        let invalid = "<img src=\"data:image/png;base64,invalid!\">";
        let (unchanged, images) = extract_data_uri_images(invalid);
        assert!(matches!(unchanged, std::borrow::Cow::Borrowed(_)));
        assert_eq!(unchanged.as_ptr(), invalid.as_ptr());
        assert!(images.is_empty());
    }

    #[test]
    fn data_uri_images_become_cid_inline_parts() {
        // 1x1 transparent PNG
        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        let html = format!(r#"before <img src="data:image/png;base64,{png_b64}" alt="dot"> after"#);
        let (rewritten, images) = extract_data_uri_images(&html);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert!(rewritten.contains(&format!("src=\"cid:{}\"", images[0].cid)));
        assert!(!rewritten.contains("data:image/"));
        // PNG magic bytes survived the round-trip
        assert_eq!(&images[0].bytes[..4], &[0x89, b'P', b'N', b'G']);

        // And the full message embeds it as an inline part with a Content-ID.
        let (_, raw) = build_message(&outgoing("plain", Some(&html))).unwrap();
        let s = String::from_utf8_lossy(&raw);
        assert!(s.contains("Content-ID"), "raw:\n{s}");
        assert!(s.contains("image/png"));
        assert!(s.contains("inline"));
    }

    #[test]
    fn malformed_data_uri_is_left_alone() {
        let html = r#"<img src="data:image/png;base64,@@notbase64@@">"#;
        let (rewritten, images) = extract_data_uri_images(html);
        assert!(images.is_empty());
        assert_eq!(rewritten, html);
    }
}

#[cfg(test)]
mod insert_header_tests {
    use super::insert_headers;

    #[test]
    fn prepends_headers_and_ignores_malformed_input() {
        let raw = b"Subject: hi\r\n\r\nbody".to_vec();
        let out = insert_headers(raw.clone(), &[("Organization".into(), "Acme".into())]);
        assert_eq!(out, b"Organization: Acme\r\nSubject: hi\r\n\r\nbody");
        assert_eq!(insert_headers(raw.clone(), &[]), raw);
        assert_eq!(
            insert_headers(b"no separator".to_vec(), &[("A".into(), "b".into())]),
            b"no separator"
        );
    }
}

#[cfg(test)]
mod inline_picture_strip_tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn a_picture_inside_the_message_body_loses_its_hidden_details_with_the_option_on() {
        let _turn = crate::qubes::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A JPEG with an EXIF segment that names a camera and a place.
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let exif = b"Exif\0\0GPS 51.5N 0.1W SecretCamera";
        jpeg.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(exif);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0, 4, 1, 2, 0x12, 0x34, 0xFF, 0xD9]);
        let html = format!(
            "<p><img src=\"data:image/jpeg;base64,{}\"></p>",
            base64::engine::general_purpose::STANDARD.encode(&jpeg)
        );
        let mut settings = crate::models::Settings {
            qubes_features: true,
            qubes_strip_metadata: false,
            ..crate::models::Settings::default()
        };
        crate::qubes::apply(&settings);
        let (_, images) = extract_data_uri_images(&html);
        assert_eq!(images[0].bytes, jpeg, "the option is off: sent as it was");
        settings.qubes_strip_metadata = true;
        crate::qubes::apply(&settings);
        let (_, images) = extract_data_uri_images(&html);
        assert!(!String::from_utf8_lossy(&images[0].bytes).contains("SecretCamera"));
        assert!(images[0].bytes.ends_with(&[0x12, 0x34, 0xFF, 0xD9]));
        crate::qubes::apply(&crate::models::Settings::default());
    }
}

#[cfg(test)]
mod link_text_tests {
    #[test]
    fn links_keep_their_addresses_in_plain_text() {
        let text = super::text_with_links(
            "<style>a{}</style><p>See <a href=\"https://example.org/x\">the plan</a> or \
             <a href=\"https://example.org/y\">https://example.org/y</a>.</p>",
        )
        .unwrap();
        assert!(text.contains("the plan <https://example.org/x>"), "{text}");
        assert_eq!(text.matches("https://example.org/y").count(), 1, "{text}");
        assert!(!text.contains("a{}"), "{text}");
        assert_eq!(super::text_with_links("<p>No links</p>"), None);
    }
}
