//! Builds outgoing messages the way a send does and writes them as `.eml`
//! files, so another program's mail parser (Python's `email` with the strict
//! policy) can judge them: `cargo run -p rustmail-core --example build_probe -- <folder>`
use rustmail_core::mime::{OutgoingAttachment, OutgoingMessage, build_message};
use rustmail_core::models::Address;

type Case<'a> = (
    &'a str,
    &'a str,
    &'a str,
    Option<&'a str>,
    Vec<OutgoingAttachment>,
);

fn main() {
    let out = std::path::PathBuf::from(std::env::args().nth(1).expect("output folder"));
    std::fs::create_dir_all(&out).expect("folder");
    let to = [
        Address {
            name: Some("Zoë Müller, Jr.".into()),
            email: "zoe@example.org".into(),
        },
        Address {
            name: Some("日本語 名前".into()),
            email: "nihon@example.org".into(),
        },
    ];
    let long_line = "word ".repeat(600);
    let long_subject = "Long subject word ".repeat(12);
    let html = "<p>Hello <b>wörld</b></p><img src=\"data:image/png;base64,iVBORw0KGgo=\">";
    let cases: Vec<Case> = vec![
        (
            "plain",
            "Plain subject",
            "Hello\nFrom the start of a line\n",
            None,
            vec![],
        ),
        (
            "unicode",
            "Grüße aus Köln — ünïcödé ✓",
            "Ünïcödé body ✓\n",
            None,
            vec![],
        ),
        ("long", &long_subject, &long_line, None, vec![]),
        ("html", "With HTML", "Hello wörld", Some(html), vec![]),
        (
            "attach",
            "With attachments",
            "See attached.\n",
            None,
            vec![
                OutgoingAttachment {
                    filename: "Ünïcödé résumé (final) 日本.pdf".into(),
                    mime_type: "application/pdf".into(),
                    bytes: (0..=255u8).cycle().take(5000).collect(),
                },
                OutgoingAttachment {
                    filename: "quote\"and;semicolon.txt".into(),
                    mime_type: "text/plain".into(),
                    bytes: b"line one\r\nline two\n".to_vec(),
                },
            ],
        ),
    ];
    for (name, subject, text, html, attachments) in cases {
        let message = OutgoingMessage {
            from: Address {
                name: Some("Anne Ünder".into()),
                email: "anne@example.org".into(),
            },
            reply_to: None,
            to: &to,
            cc: &[],
            bcc: &[],
            subject,
            body_text: text,
            body_html: html,
            in_reply_to: Some("<parent@example.org>"),
            references: &[
                "<root@example.org>".to_owned(),
                "<parent@example.org>".to_owned(),
            ],
            message_id: None,
            message_id_domain: "example.org",
            attachments,
        };
        let (_id, raw) = build_message(&message).expect("build");
        std::fs::write(out.join(format!("{name}.eml")), raw).expect("write");
    }
}
