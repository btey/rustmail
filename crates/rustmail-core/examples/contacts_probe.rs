//! CSV export and import against Python's `csv` module (see
//! `scripts/check-with-real-tools.sh`).
//!   contacts_probe export <file.csv>   writes awkward contacts as CSV
//!   contacts_probe import <file.csv> <out.tsv>   reads a CSV, writes name, email, notes per line (JSON array rows)
use rustmail_core::{contacts_io, models::ContactRecord};

fn record(name: &str, email: &str, notes: &str) -> ContactRecord {
    ContactRecord {
        id: 0,
        name: name.into(),
        email: email.into(),
        phone: "+1 (555) 010-0100".into(),
        company: "Acme, Inc. \"Quality\"".into(),
        job_title: String::new(),
        website: String::new(),
        birthday: String::new(),
        postal_address: "1 Main St\nSpringfield".into(),
        notes: notes.into(),
        tags: String::new(),
        is_favorite: false,
        interactions: 0,
        last_interacted: None,
        account_ids: vec![],
        is_managed: true,
        extras: Default::default(),
        has_photo: false,
    }
}

fn json(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("export") => {
            let records = vec![
                record(
                    "Zoë Müller, Jr.",
                    "zoe@example.org",
                    "line one\nline two, with comma",
                ),
                record("日本語 名前", "nihon@example.org", "quote \" inside"),
                record(
                    "=HYPERLINK(\"http://x\")",
                    "formula@example.org",
                    "+1 plus\r\nwindows break",
                ),
                record("Plain", "plain@example.org", ""),
            ];
            std::fs::write(&args[1], contacts_io::to_csv(&records)).expect("write");
        }
        Some("import") => {
            let text = std::fs::read_to_string(&args[1]).expect("read");
            let rows = match contacts_io::from_csv(&text) {
                Ok((records, _, _)) => records
                    .iter()
                    .map(|r| format!("[{},{},{}]", json(&r.name), json(&r.email), json(&r.notes)))
                    .collect::<Vec<_>>(),
                Err(e) => vec![format!("{{\"error\":{}}}", json(&e.to_string()))],
            };
            std::fs::write(&args[2], format!("[{}]", rows.join(","))).expect("write");
        }
        _ => eprintln!("export <file> | import <file> <out>"),
    }
}
