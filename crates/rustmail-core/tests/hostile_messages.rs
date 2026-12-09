//! Robustness checks for the message parsing paths (ROADMAP F2).
//!
//! Nothing here asserts what a hostile message *means*; each test asserts that
//! reading it neither panics, overflows the stack, nor takes unreasonable time.
//! Test threads have a 2 MiB stack, which is smaller than the main thread's, so
//! a recursion that would crash the app crashes here first.

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rustmail_core::mime;
use std::time::{Duration, Instant};

/// Every parser entry point a received message goes through.
fn read_everywhere(raw: &[u8]) {
    let _ = mime::parse_header_block(raw);
    if let Ok(body) = mime::parse_message(raw) {
        for attachment in &body.attachments {
            let _ = mime::extract_attachment(raw, &attachment.part_id);
        }
        let _ = mime::make_body_snippet(body.text.as_deref(), body.html.as_deref());
    }
    let _ = mime::extract_attachment(raw, "0");
    let _ = mime::extract_attachment(raw, "999999");
    let text = String::from_utf8_lossy(raw);
    let _ = mime::sanitize_html(&text);
    let _ = mime::parse_unsubscribe_uris(&text);
    let _ = mime::first_email(&text);
    let _ = mime::normalize_subject(&text);
}

fn within(limit: Duration, what: &str, work: impl FnOnce()) {
    let started = Instant::now();
    work();
    let took = started.elapsed();
    assert!(took < limit, "{what} took {took:?}, limit {limit:?}");
}

fn message(headers: &str, body: &str) -> Vec<u8> {
    format!("From: a@example.org\r\nTo: b@example.org\r\nSubject: s\r\nDate: Mon, 7 Dec 2026 10:00:00 +0000\r\nMessage-ID: <m@example.org>\r\n{headers}\r\n{body}").into_bytes()
}

fn seeds() -> Vec<Vec<u8>> {
    vec![
        message("Content-Type: text/plain; charset=utf-8\r\n", "hello\r\n"),
        message(
            "MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n",
            "--b1\r\nContent-Type: multipart/alternative; boundary=\"b2\"\r\n\r\n--b2\r\nContent-Type: text/plain\r\n\r\nplain\r\n--b2\r\nContent-Type: text/html; charset=iso-8859-1\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n<p style=3D\"color:red\">caf=E9 <a href=3D\"https://x.example\">x</a></p>\r\n--b2--\r\n--b1\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\nContent-Disposition: attachment; filename=\"a.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--b1\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\nBEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:1\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n--b1--\r\n",
        ),
        message(
            "Content-Type: text/html; charset=utf-8\r\nList-Unsubscribe: <https://u.example/x>, <mailto:u@example.org>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n",
            "<html><body><table><tr><td><img src=\"cid:a\"><script>alert(1)</script></td></tr></table></body></html>",
        ),
        message(
            "Subject: =?UTF-8?B?w6nDqcOp?= =?iso-8859-1?q?caf=E9?=\r\nContent-Type: text/plain; format=flowed; delsp=yes\r\n",
            "a \r\nb\r\n> quoted \r\n> more\r\n",
        ),
    ]
}

#[test]
fn random_damage_to_real_looking_messages_never_panics() {
    let mut rng = StdRng::seed_from_u64(0x005e_edf2);
    within(Duration::from_secs(120), "mutation run", || {
        for seed in seeds() {
            for _ in 0..1500 {
                let mut raw = seed.clone();
                for _ in 0..rng.random_range(1..=12) {
                    if raw.is_empty() {
                        break;
                    }
                    let at = rng.random_range(0..raw.len());
                    match rng.random_range(0..5) {
                        0 => raw[at] = rng.random(),
                        1 => {
                            raw.remove(at);
                        }
                        2 => raw.insert(at, rng.random()),
                        3 => raw.truncate(at),
                        _ => {
                            let end = (at + rng.random_range(1..64)).min(raw.len());
                            let copy = raw[at..end].to_vec();
                            let to = rng.random_range(0..raw.len());
                            raw.splice(to..to, copy);
                        }
                    }
                }
                read_everywhere(&raw);
            }
        }
    });
}

#[test]
fn pure_noise_never_panics() {
    let mut rng = StdRng::seed_from_u64(0x00f2_0001);
    for _ in 0..500 {
        let len = rng.random_range(0..4096);
        let raw: Vec<u8> = (0..len).map(|_| rng.random()).collect();
        read_everywhere(&raw);
    }
}

#[test]
fn multiparts_nested_thousands_deep_do_not_overflow_the_stack() {
    let depth = 5000;
    let mut raw =
        String::from("MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b0\"\r\n\r\n");
    for level in 0..depth {
        raw.push_str(&format!(
            "--b{level}\r\nContent-Type: multipart/mixed; boundary=\"b{}\"\r\n\r\n",
            level + 1
        ));
    }
    raw.push_str("--b5000\r\nContent-Type: text/plain\r\n\r\ndeep\r\n");
    within(Duration::from_secs(30), "deep multipart", || {
        read_everywhere(raw.as_bytes());
    });
}

#[test]
fn forwarded_messages_nested_deep_do_not_overflow_the_stack() {
    let mut raw = String::from("Subject: end\r\n\r\nbody\r\n");
    for _ in 0..2000 {
        raw = format!("Content-Type: message/rfc822\r\nSubject: fwd\r\n\r\n{raw}");
    }
    within(Duration::from_secs(30), "deep message/rfc822", || {
        read_everywhere(raw.as_bytes());
    });
}

#[test]
fn a_message_of_many_thousand_parts_is_read_in_reasonable_time() {
    let mut raw =
        String::from("MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"x\"\r\n\r\n");
    for i in 0..20_000 {
        raw.push_str(&format!(
            "--x\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"f{i}.bin\"\r\n\r\nabc\r\n"
        ));
    }
    raw.push_str("--x--\r\n");
    within(Duration::from_secs(60), "20000 parts", || {
        let body = mime::parse_message(raw.as_bytes()).expect("parses");
        assert!(body.attachments.len() > 1000);
    });
}

#[test]
fn enormous_headers_are_read_without_blowing_up() {
    let long_line = format!("Subject: {}\r\n\r\nx", "a".repeat(2_000_000));
    within(Duration::from_secs(30), "2 MB header line", || {
        read_everywhere(long_line.as_bytes());
    });

    let mut many = String::new();
    for i in 0..60_000 {
        many.push_str(&format!("X-H{i}: v\r\n"));
    }
    many.push_str("\r\nbody");
    within(Duration::from_secs(30), "60000 headers", || {
        read_everywhere(many.as_bytes());
    });

    let folded = format!("Subject: x{}\r\n\r\nbody", "\r\n  y".repeat(200_000));
    within(Duration::from_secs(30), "200000 folded lines", || {
        read_everywhere(folded.as_bytes());
    });
}

#[test]
fn encoded_word_and_address_bombs_are_bounded() {
    let words = "=?UTF-8?B?w6k=?= ".repeat(100_000);
    within(Duration::from_secs(30), "encoded words", || {
        read_everywhere(format!("Subject: {words}\r\n\r\nx").as_bytes());
    });
    let broken = "=?".repeat(200_000);
    within(
        Duration::from_secs(30),
        "unterminated encoded words",
        || {
            read_everywhere(format!("Subject: {broken}\r\n\r\nx").as_bytes());
        },
    );
    let addresses = format!("To: {}\r\n\r\nx", "\"a\" <a@b.example>, ".repeat(100_000));
    within(Duration::from_secs(30), "100000 recipients", || {
        read_everywhere(addresses.as_bytes());
    });
    let quotes = format!("To: {}\r\n\r\nx", "(".repeat(300_000));
    within(Duration::from_secs(30), "unclosed comments", || {
        read_everywhere(quotes.as_bytes());
    });
    let angle = format!("To: {}\r\n\r\nx", "<".repeat(300_000));
    within(Duration::from_secs(30), "unclosed angle brackets", || {
        read_everywhere(angle.as_bytes());
    });
}

#[test]
fn html_that_nests_or_never_closes_is_sanitized() {
    let nested = "<div>".repeat(200_000);
    within(Duration::from_secs(30), "200000 open divs", || {
        let _ = mime::sanitize_html(&nested);
    });
    let tables = "<table><tr><td>".repeat(50_000);
    within(Duration::from_secs(30), "50000 nested tables", || {
        let _ = mime::sanitize_html(&tables);
    });
    let attribute = format!("<a href=\"{}\">x</a>", "h".repeat(5_000_000));
    within(Duration::from_secs(30), "5 MB attribute", || {
        let _ = mime::sanitize_html(&attribute);
    });
    let open = "<".repeat(1_000_000);
    within(Duration::from_secs(30), "a million open brackets", || {
        let _ = mime::sanitize_html(&open);
    });
    let comments = "<!--".repeat(500_000);
    within(Duration::from_secs(30), "unclosed comments", || {
        let _ = mime::sanitize_html(&comments);
    });
    let entities = "&#x110000;&#99999999999;&amp".repeat(100_000);
    within(Duration::from_secs(30), "bad entities", || {
        let _ = mime::sanitize_html(&entities);
    });
    let styles = format!(
        "<style>{}</style><p style=\"{}\">x</p>",
        "a{".repeat(300_000),
        "color:".repeat(300_000)
    );
    within(Duration::from_secs(30), "style bombs", || {
        let _ = mime::sanitize_html(&styles);
    });
}

#[test]
fn text_in_many_charsets_is_decoded_or_refused_not_trusted() {
    for charset in [
        "utf-8",
        "utf-7",
        "utf-16",
        "utf-16le",
        "utf-32",
        "iso-2022-jp",
        "gb18030",
        "big5",
        "shift_jis",
        "euc-kr",
        "koi8-r",
        "windows-1252",
        "x-unknown",
        "",
        "\u{0}",
        "'\"",
    ] {
        let mut raw =
            format!("Content-Type: text/plain; charset=\"{charset}\"\r\n\r\n").into_bytes();
        raw.extend((0..=255u8).cycle().take(20_000));
        read_everywhere(&raw);
    }
    let mut raw =
        b"Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n"
            .to_vec();
    raw.extend(b"====@@@@!!!!".repeat(50_000));
    read_everywhere(&raw);
    let mut raw =
        b"Content-Type: text/plain\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n".to_vec();
    raw.extend(b"=\r\n=ZZ=".repeat(100_000));
    read_everywhere(&raw);
}

#[test]
fn a_long_thread_of_references_is_cheap_to_normalize() {
    let subject = format!("{}hello", "Re: ".repeat(100_000));
    within(Duration::from_secs(10), "100000 Re: prefixes", || {
        let _ = mime::normalize_subject(&subject);
    });
    let refs = format!("References: {}\r\n\r\nx", "<a@b.example> ".repeat(100_000));
    within(Duration::from_secs(20), "100000 references", || {
        read_everywhere(refs.as_bytes());
    });
}
