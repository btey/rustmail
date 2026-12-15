//! Reads a mail folder tree with the local backends and prints one line per
//! message, `folder|subject|flags`, so another program's files can be checked
//! against what Python's `mailbox` module wrote:
//! `cargo run -p rustmail-core --example local_probe -- mbox|maildir|mh <root>`
use rustmail_core::local::{maildir, mbox, mh};

fn subject(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    text.lines()
        .find_map(|line| line.strip_prefix("Subject: "))
        .unwrap_or("")
        .to_owned()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (kind, root) = match args.as_slice() {
        [kind, root] => (kind.as_str(), std::path::PathBuf::from(root)),
        _ => {
            eprintln!("usage: local_probe mbox|maildir|mh <root>");
            std::process::exit(2);
        }
    };
    match kind {
        "mbox" => {
            for folder in mbox::discover(&root).expect("discover") {
                let bytes = mbox::read_file(&folder.path).expect("read");
                for message in mbox::parse(&bytes) {
                    let f = &message.flags;
                    println!(
                        "{}|{}|{}",
                        folder.name,
                        subject(&message.raw),
                        flag_text(f.seen, f.replied, f.flagged, f.draft)
                    );
                }
            }
        }
        "maildir" => {
            for folder in maildir::discover(&root).expect("discover") {
                for entry in maildir::list(&folder.dir).expect("list") {
                    let raw = std::fs::read(&entry.path).expect("read");
                    let f = &entry.flags;
                    println!(
                        "{}|{}|{}",
                        folder.name,
                        subject(&raw),
                        flag_text(f.seen, f.replied, f.flagged, f.draft)
                    );
                }
            }
        }
        "mh" => {
            for folder in mh::discover(&root).expect("discover") {
                for entry in mh::list(&folder.dir).expect("list") {
                    let raw = std::fs::read(&entry.path).expect("read");
                    let f = &entry.flags;
                    println!(
                        "{}|{}|{}",
                        folder.name,
                        subject(&raw),
                        flag_text(f.seen, f.replied, f.flagged, f.draft)
                    );
                }
            }
        }
        _ => std::process::exit(2),
    }
}

fn flag_text(seen: bool, replied: bool, flagged: bool, draft: bool) -> String {
    let mut out = String::new();
    for (on, letter) in [(draft, 'D'), (flagged, 'F'), (replied, 'R'), (seen, 'S')] {
        if on {
            out.push(letter);
        }
    }
    out
}
