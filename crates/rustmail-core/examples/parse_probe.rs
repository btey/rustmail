//! Reads every `.eml` file in a folder with the production parser and writes
//! `<name>.json` next to it: subject, sender, recipients, text and attachments.
//! `scripts/check-with-real-tools.sh` compares that with Python's `email`.
//! cargo run -p rustmail-core --example parse_probe -- <folder>
use rustmail_core::mime;

fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn main() {
    let folder = std::path::PathBuf::from(std::env::args().nth(1).expect("folder"));
    for entry in std::fs::read_dir(&folder).expect("folder").flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("eml") {
            continue;
        }
        let raw = std::fs::read(&path).expect("file");
        let json = match mime::parse_message(&raw) {
            Ok(body) => {
                let addr = |a: &rustmail_core::models::Address| {
                    format!(
                        "[{},{}]",
                        quote(a.name.as_deref().unwrap_or("")),
                        quote(&a.email)
                    )
                };
                let from = body
                    .headers
                    .from
                    .as_ref()
                    .map(addr)
                    .unwrap_or("null".into());
                let to: Vec<String> = body.headers.to.iter().map(addr).collect();
                let files: Vec<String> = body
                    .attachments
                    .iter()
                    .map(|a| {
                        format!(
                            "[{},{},{}]",
                            quote(a.filename.as_deref().unwrap_or("")),
                            quote(a.mime_type.as_deref().unwrap_or("")),
                            a.size
                        )
                    })
                    .collect();
                format!(
                    "{{\"date\":{},\"subject\":{},\"from\":{},\"to\":[{}],\"text\":{},\"files\":[{}]}}",
                    body.headers
                        .date_ms
                        .map_or("null".into(), |d| d.to_string()),
                    quote(&body.headers.subject),
                    from,
                    to.join(","),
                    quote(body.text.as_deref().unwrap_or("")),
                    files.join(",")
                )
            }
            Err(e) => format!("{{\"error\":{}}}", quote(&e.to_string())),
        };
        std::fs::write(path.with_extension("json"), json).expect("write");
    }
}
