//! Parsers that read text from the network, from files the user imports or
//! from other people's mail must not panic on cut-off or damaged input: each
//! sample below is cut at every point and has single bytes replaced, and the
//! parser is called on every variant. A panic here is a crash in the app.

/// The sample, every prefix of it, and copies with one byte replaced.
fn variants(sample: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![sample.to_vec()];
    for cut in 0..sample.len() {
        out.push(sample[..cut].to_vec());
    }
    for at in 0..sample.len() {
        for value in [
            0u8, 0xFF, b'\r', b'\n', b'"', b'\\', b'=', b'<', b';', b':', b'\t',
        ] {
            let mut damaged = sample.to_vec();
            damaged[at] = value;
            out.push(damaged);
        }
    }
    out
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

const ICS: &str = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:abc@example\r\nSUMMARY:Lunch\r\n with fold\r\nDTSTART;TZID=Europe/Paris:20261201T120000\r\nDTEND:20261201T130000Z\r\nRRULE:FREQ=WEEKLY;BYDAY=MO,WE;COUNT=5\r\nORGANIZER;CN=\"A B\":mailto:a@example.org\r\nATTENDEE;PARTSTAT=ACCEPTED:mailto:b@example.org\r\nBEGIN:VALARM\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

const VCARD: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ann Example\r\nN:Example;Ann;;;\r\nEMAIL;TYPE=work:ann@example.org\r\nTEL:+1 555 0100\r\nORG:Example\\, Inc.\r\nNOTE:line one\\nline two\r\nEND:VCARD\r\n";

const CSV: &str = "Name,Email,Phone\r\n\"Example, Ann\",ann@example.org,555\r\n\"Quote \"\"x\"\"\",b@example.org,\r\n";

const MBOX: &[u8] = b"From a@example.org Mon Dec  7 10:00:00 2026\nFrom: a@example.org\nSubject: One\nStatus: RO\n\nBody\n>From quoted\n\nFrom b@example.org Mon Dec  7 11:00:00 2026\nFrom: b@example.org\nSubject: Two\n\nBody 2\n";

const MAIL: &[u8] = b"From: =?UTF-8?Q?J=C3=BCrgen?= <j@example.org>\r\nTo: a@example.org, \"B, C\" <b@example.org>\r\nSubject: =?utf-8?B?SGk=?=\r\nDate: Mon, 7 Dec 2026 10:00:00 +0100\r\nMessage-ID: <1@example.org>\r\nList-Unsubscribe: <https://example.org/u?x=1>, <mailto:u@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n<p style=3D\"x\">Hello=20<a href=3D\"javascript:1\">x</a><img src=3D\"cid:i1\"></p>\r\n--b1\r\nContent-Type: application/octet-stream; name=\"a.bin\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"a.bin\"\r\n\r\nAAEC\r\n--b1--\r\n";

#[test]
fn calendar_and_contact_parsers_survive_damaged_input() {
    for v in variants(ICS.as_bytes()) {
        let _ = crate::calendar::parse_ics(&text(&v));
    }
    for v in variants(VCARD.as_bytes()) {
        let _ = crate::contacts_io::from_vcards(&text(&v));
    }
    for v in variants(CSV.as_bytes()) {
        let _ = crate::contacts_io::from_csv(&text(&v));
    }
}

#[test]
fn news_parsers_survive_damaged_input() {
    use crate::nntp::client::*;
    let overview = "12\tSubject here\tAuthor <a@example.org>\tMon, 7 Dec 2026 10:00:00 +0000\t<1@x>\t<0@x> <9@x>\t1234\t20";
    for v in variants(overview.as_bytes()) {
        let _ = parse_overview_line(&text(&v));
    }
    for v in variants(b"comp.lang.rust 0000012345 0000000001 y") {
        let _ = parse_active_line(&text(&v));
    }
    for v in variants(b"211 1234 1 1234 comp.lang.rust") {
        let _ = parse_group_reply(&text(&v));
    }
    for v in variants(b"rust, comp.lang.*; alt.test\ncomp.lang.rust: 1-5,7,9-12\nalt.test! 3") {
        let _ = parse_group_list(&text(&v));
        let _ = parse_newsrc_marks(&text(&v));
    }
    for v in variants(b"Subject: x\r\n\r\n.dot line\r\n..two\r\nlast") {
        let _ = prepare_post_body(&v);
    }
}

#[test]
fn mailbox_and_message_parsers_survive_damaged_input() {
    for v in variants(MBOX) {
        let _ = crate::local::mbox::parse(&v);
    }
    for v in variants(MAIL) {
        let _ = crate::mime::parse_message(&v);
        let _ = crate::mime::parse_header_block(&v);
        let _ = crate::mime::extract_attachment(&v, "2");
        let _ = crate::mime::parse_unsubscribe_uris(&text(&v));
        let _ = crate::mime::first_email(&text(&v));
        let _ = crate::mime::normalize_subject(&text(&v));
        let _ = crate::mime::make_html_snippet(&text(&v));
        let _ = crate::mime::sanitize_html(&text(&v));
        let _ = crate::mime::quotable_html(&text(&v));
        let _ = crate::mime::referenced_cids(&text(&v));
        let _ = crate::mime::decode_attachment_section(&v, b"AAEC");
    }
}

const MULTISTATUS: &str = r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:response><d:href>/cal/a.ics</d:href><d:propstat><d:prop><d:getetag>"e1"</d:getetag><c:calendar-data>BEGIN:VCALENDAR&#13;
END:VCALENDAR</c:calendar-data><d:resourcetype><d:collection/><c:calendar/></d:resourcetype><d:current-user-principal><d:href>/p/</d:href></d:current-user-principal></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response><d:sync-token>t1</d:sync-token></d:multistatus>"#;

#[test]
fn server_xml_and_scripts_survive_damaged_input() {
    for v in variants(MULTISTATUS.as_bytes()) {
        let _ = crate::caldav::xml::parse_multistatus(&text(&v));
    }
    let script = "# rustmail auto reply\r\nrequire [\"vacation\",\"include\"];\r\ninclude :personal \"other\";\r\nvacation :days 1 :subject \"Away\" \"Back soon\";\r\n";
    for v in variants(script.as_bytes()) {
        let _ = crate::sieve::script::read(&text(&v));
        let _ = crate::sieve::script::rules_of(&text(&v));
        let _ = crate::sieve::script::includes(&text(&v));
    }
}

/// A repeat rule from a server may be hostile or nonsense: expanding it must
/// end quickly and never panic, whatever the numbers say.
#[test]
fn repeat_rules_end_quickly_and_never_panic() {
    let started = std::time::Instant::now();
    let day = 86_400_000i64;
    let rules = [
        "FREQ=SECONDLY",
        "FREQ=SECONDLY;INTERVAL=1;COUNT=99999999999",
        "FREQ=DAILY;INTERVAL=0",
        "FREQ=DAILY;INTERVAL=-3",
        "FREQ=DAILY;INTERVAL=99999999999999999999",
        "FREQ=WEEKLY;BYDAY=,,,;COUNT=0",
        "FREQ=MONTHLY;BYMONTHDAY=31,30,29,-1,0,99",
        "FREQ=MONTHLY;BYDAY=5MO,-5FR,0TU,99SU",
        "FREQ=YEARLY;BYMONTH=2;BYMONTHDAY=29;UNTIL=99991231T235959Z",
        "FREQ=YEARLY;BYYEARDAY=366,-366,0,400",
        "FREQ=YEARLY;BYWEEKNO=53,-53,0;BYSETPOS=1,-1,0",
        "FREQ=DAILY;UNTIL=garbage",
        "FREQ=;;=;=;",
        "",
        "COUNT=3",
    ];
    for rule in rules {
        for (start, length, all_day) in [
            (0i64, 0i64, false),
            (1_800_000_000_000, day, true),
            (i64::MAX / 4, i64::MAX / 4, false),
            (i64::MIN / 4, 1, false),
            (-day, -1, true),
        ] {
            for window in [
                (0i64, 10 * 365 * day),
                (i64::MIN / 8, i64::MAX / 8),
                (5, 5),
                (10, 0),
            ] {
                let _ = crate::caldav::rrule::expand(
                    rule, start, length, all_day, None, window.0, window.1,
                );
                let _ = crate::caldav::rrule::expand_in_zone(
                    rule,
                    start,
                    length,
                    all_day,
                    Some("EXDATE:20260101T000000Z\r\nRECURRENCE-ID:20260102T000000Z"),
                    window.0,
                    window.1,
                    Some("Europe/Paris"),
                );
            }
        }
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "expanding hostile rules took {:?}",
        started.elapsed()
    );
}

#[test]
fn importers_survive_damaged_input() {
    let mozilla: &[u8] = b"X-Mozilla-Status: 0001\nX-Mozilla-Status2: 00000000\nX-Mozilla-Keys: $label1 foo\nFrom: a@example.org\nSubject: x\n\nbody\n";
    for v in variants(mozilla) {
        let _ = crate::mail_import::mozilla_marks(&v);
        let _ = crate::mail_import::mozilla_keys(&v);
        let _ = crate::mail_import::without_mozilla_headers(&v);
    }
    for v in variants("INBOX.Sent.Fr&AOk-d&APw-s".as_bytes()) {
        let _ = crate::thunderbird_profile::decode_folder_name(&text(&v));
    }
    let prefs = "user_pref(\"mail.account.account1.server\", \"server1\");\nuser_pref(\"mail.server.server1.hostname\", \"imap.example.org\");\nuser_pref(\"mail.server.server1.port\", 993);\nuser_pref(\"mail.identity.id1.useremail\", \"a@example.org\");\nuser_pref(\"mailnews.tags.$label1.tag\", \"Important\");\nuser_pref(\"mailnews.tags.$label1.color\", \"#FF0000\");\n";
    for v in variants(prefs.as_bytes()) {
        let _ = crate::thunderbird::parse_prefs(&text(&v));
        let _ = crate::thunderbird::tag_definitions(&text(&v));
        let _ = crate::thunderbird::parse_k9_settings(&text(&v));
    }
    let k9 = "accountUuids=abc\nabc.storeUri=imap\\://a%40example.org@imap.example.org\nabc.email=a@example.org\nabc.port=993\n";
    for v in variants(k9.as_bytes()) {
        let _ = crate::thunderbird::parse_k9_settings(&text(&v));
    }
    let autoconfig = "<clientConfig><emailProvider id=\"example.org\"><incomingServer type=\"imap\"><hostname>imap.%EMAILDOMAIN%</hostname><port>993</port><socketType>SSL</socketType><username>%EMAILLOCALPART%</username><authentication>password-cleartext</authentication></incomingServer><outgoingServer type=\"smtp\"><hostname>smtp.example.org</hostname><port>587</port><socketType>STARTTLS</socketType></outgoingServer></emailProvider></clientConfig>";
    for v in variants(autoconfig.as_bytes()) {
        let _ = crate::autoconfig::parse(&text(&v), "ann@example.org");
    }
}

/// Well-known script-injection forms for HTML mail (the usual cheat-sheet
/// ones): none may survive `sanitize_html` as something a viewer could run or
/// that loads a page. The test lists what is left so a human can read it.
///
/// Left out on purpose, because `sanitize_html` keeps them and the viewer is
/// what makes them harmless: a `<meta>` without its `http-equiv` (does
/// nothing), `<style>` with `@import`, and inline `url(javascript:)`,
/// `expression()` and `behavior:` (old Internet Explorer features). The
/// viewer has no script engine, and its resource loader (`remote.rs`,
/// `LimitedImageProvider`) answers only `data:image/` URLs until the person
/// allows remote content, so a stylesheet or image URL in CSS is blocked too.
#[test]
fn known_script_injection_forms_do_not_survive_sanitizing() {
    let vectors = [
        "<script>alert(1)</script>",
        "<SCRIPT SRC=//evil.example/x.js></SCRIPT>",
        "<img src=x onerror=alert(1)>",
        "<IMG SRC=\"javascript:alert(1)\">",
        "<img src=\"  jav&#x09;ascript:alert(1)\">",
        "<a href=\"javascript:alert(1)\">x</a>",
        "<a href=\"JaVaScRiPt:alert(1)\">x</a>",
        "<a href=\"&#106;avascript:alert(1)\">x</a>",
        "<a href=\"vbscript:msgbox(1)\">x</a>",
        "<a href=\"data:text/html;base64,PHNjcmlwdD5hbGVydCgxKTwvc2NyaXB0Pg==\">x</a>",
        "<body onload=alert(1)>",
        "<svg onload=alert(1)>",
        "<svg><script>alert(1)</script></svg>",
        "<iframe src=\"https://evil.example\"></iframe>",
        "<iframe srcdoc=\"<script>alert(1)</script>\"></iframe>",
        "<object data=\"https://evil.example/x.swf\"></object>",
        "<embed src=\"https://evil.example/x.swf\">",
        "<base href=\"https://evil.example/\">",
        "<link rel=stylesheet href=\"https://evil.example/x.css\">",
        "<form action=\"https://evil.example\"><input name=p></form>",
        "<input onfocus=alert(1) autofocus>",
        "<details open ontoggle=alert(1)>",
        "<math><mtext><script>alert(1)</script></mtext></math>",
        "<img src=\"x\" onerror=\"&#97;lert(1)\">",
        "<a href=\"https://ok.example\" onclick=\"alert(1)\">x</a>",
        "<!--[if gte IE 4]><script>alert(1)</script><![endif]-->",
        "<noscript><p title=\"</noscript><img src=x onerror=alert(1)>\">",
        "<video><source onerror=alert(1)></video>",
        "<button formaction=\"javascript:alert(1)\">x</button>",
        "<img src=\"https://tracker.example/pixel.gif\">",
    ];
    let mut survivors = Vec::new();
    for vector in vectors {
        let clean = crate::mime::sanitize_html(vector).to_lowercase();
        let squashed: String = clean.chars().filter(|c| !c.is_whitespace()).collect();
        for needle in [
            "<script",
            "onerror",
            "onload",
            "onclick",
            "onfocus",
            "ontoggle",
            "javascript:",
            "vbscript:",
            "data:text/html",
            "<iframe",
            "<object",
            "<embed",
            "expression(",
            "srcdoc",
            "http-equiv",
            "<base",
            "<link",
            "@import",
            "behavior:",
            "<form",
            "<input",
            "<button",
            "formaction",
            "evil.example",
        ] {
            if squashed.contains(needle) {
                survivors.push(format!("{vector}  =>  {clean}  (has {needle})"));
                break;
            }
        }
    }
    assert!(
        survivors.is_empty(),
        "forms that survived:\n{}",
        survivors.join("\n")
    );
}

/// Big and deeply nested messages, the way a hostile sender builds them: each
/// is parsed and cleaned on a thread with the 2 MiB stack the app's worker
/// threads have, and must come back quickly without a panic or a stack
/// overflow (which would end the whole test run).
#[test]
fn hostile_message_shapes_finish_quickly() {
    use std::time::{Duration, Instant};

    fn run(name: &'static str, work: impl FnOnce() + Send + 'static) {
        let started = Instant::now();
        std::thread::Builder::new()
            .name(name.into())
            .stack_size(2 * 1024 * 1024)
            .spawn(work)
            .unwrap()
            .join()
            .unwrap_or_else(|_| panic!("{name} panicked"));
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{name} took {:?}",
            started.elapsed()
        );
    }

    fn every_parser(raw: &[u8]) {
        let _ = crate::mime::parse_message(raw);
        let _ = crate::mime::parse_header_block(raw);
        let _ = crate::mime::extract_attachment(raw, "1");
        let _ = crate::mime::extract_attachment(raw, "1.1.1.1.1");
    }

    // Multiparts inside multiparts, thousands of levels.
    run("nested multipart", || {
        let depth = 3000;
        let mut raw = String::from("From: a@example.org\r\nMIME-Version: 1.0\r\n");
        raw.push_str("Content-Type: multipart/mixed; boundary=\"b0\"\r\n\r\n");
        for level in 0..depth {
            raw.push_str(&format!(
                "--b{level}\r\nContent-Type: multipart/mixed; boundary=\"b{}\"\r\n\r\n",
                level + 1
            ));
        }
        raw.push_str(&format!(
            "--b{depth}\r\nContent-Type: text/plain\r\n\r\nbottom\r\n"
        ));
        every_parser(raw.as_bytes());
    });

    // Tens of thousands of parts, and a boundary that is a prefix of text.
    run("many parts", || {
        let mut raw = String::from("From: a@example.org\r\nMIME-Version: 1.0\r\n");
        raw.push_str("Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n");
        for n in 0..30_000 {
            raw.push_str(&format!(
                "--b\r\nContent-Type: text/plain; name=\"{n}.txt\"\r\nContent-Disposition: attachment; filename=\"{n}.txt\"\r\n\r\nx\r\n"
            ));
        }
        raw.push_str("--b--\r\n");
        every_parser(raw.as_bytes());
    });

    // A very long header, many headers, and many addresses in one header.
    run("big headers", || {
        let mut raw = format!("Subject: {}\r\n", "A".repeat(4 * 1024 * 1024));
        for n in 0..100_000 {
            raw.push_str(&format!("X-H{n}: v\r\n"));
        }
        let recipients: Vec<String> = (0..20_000).map(|n| format!("u{n}@example.org")).collect();
        raw.push_str(&format!("To: {}\r\n\r\nbody\r\n", recipients.join(", ")));
        every_parser(raw.as_bytes());
    });

    // Encoded words and folded lines without end.
    run("encoded words", || {
        let word = "=?UTF-8?B?".to_owned() + &"QUJD".repeat(50_000) + "?=";
        let raw = format!(
            "Subject: {}\r\nFrom: {} <a@example.org>\r\n\r\nx\r\n",
            vec![word.clone(); 20].join(" "),
            word
        );
        every_parser(raw.as_bytes());
        let _ = crate::mime::normalize_subject(&raw);
    });

    // HTML: deep nesting, an unclosed tag storm, many links and attributes.
    run("html shapes", || {
        let nested = "<div>".repeat(200_000) + "text" + &"</div>".repeat(200_000);
        let tables = "<table><tr><td>".repeat(50_000);
        let storm = "<a ".repeat(300_000);
        let links = "<a href=\"https://example.org/x\">l</a>".repeat(100_000);
        let style = format!("<p style=\"{}\">x</p>", "color:red;".repeat(200_000));
        let comments = "<!--".repeat(200_000);
        let entities = "&#".repeat(200_000) + &"&amp;".repeat(200_000);
        for html in [nested, tables, storm, links, style, comments, entities] {
            let cleaned = crate::mime::sanitize_html(&html);
            let _ = crate::mime::make_html_snippet(&html);
            let _ = crate::mime::quotable_html(&html);
            let _ = crate::mime::referenced_cids(&html);
            drop(cleaned);
        }
    });

    // Bodies that decode to far more than they hold.
    run("transfer encodings", || {
        let qp = "=".repeat(2_000_000);
        let b64 = "A".repeat(3_000_000);
        for (encoding, body) in [("quoted-printable", &qp), ("base64", &b64)] {
            let raw = format!(
                "From: a@example.org\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: {encoding}\r\n\r\n{body}\r\n"
            );
            every_parser(raw.as_bytes());
        }
    });
}
