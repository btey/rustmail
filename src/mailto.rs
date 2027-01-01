//! `mailto:` links: what they may fill into a new message.
//!
//! A link comes from outside (another program, a web page, a received
//! message), so it only ever fills the visible fields of a draft the person
//! still has to send. Other header names (`attach`, `in-reply-to`, `x-...`)
//! are ignored, control characters are removed and every field is bounded.
//! Bidirectional control characters are removed so an address cannot be
//! shown in a different order than it is sent.

use rustmail_core::mime::without_bidi_controls;

/// Longest address list, and longest subject, taken from a link.
const MAX_FIELD_CHARS: usize = 2_000;
/// Longest body taken from a link.
const MAX_BODY_CHARS: usize = 20_000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Mailto {
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
}

/// Whether `text` is a `mailto:` link (any letter case).
pub(crate) fn is_mailto(text: &str) -> bool {
    text.get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("mailto:"))
}

fn clean(text: &str, keep_newlines: bool, limit: usize) -> String {
    let text = without_bidi_controls(text);
    let text = if keep_newlines {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.into_owned()
    };
    text.chars()
        .filter(|c| {
            !c.is_control() || (keep_newlines && matches!(c, '\n' | '\t')) || (!keep_newlines && *c == '\t')
        })
        .map(|c| if c == '\t' && !keep_newlines { ' ' } else { c })
        .take(limit)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Join address lists the way the composer shows them.
fn join(parts: &[String]) -> String {
    parts
        .iter()
        .flat_map(|part| part.split(','))
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Read a `mailto:` link, or `None` when it is not one.
pub(crate) fn parse(link: &str) -> Option<Mailto> {
    if !is_mailto(link.trim()) {
        return None;
    }
    let url = url::Url::parse(link.trim()).ok()?;
    let path = percent_encoding::percent_decode_str(url.path())
        .decode_utf8_lossy()
        .into_owned();
    let (mut to, mut cc, mut bcc) = (vec![clean(&path, false, MAX_FIELD_CHARS)], vec![], vec![]);
    let mut mailto = Mailto::default();
    for (key, value) in url.query_pairs() {
        match key.to_ascii_lowercase().as_str() {
            "to" => to.push(clean(&value, false, MAX_FIELD_CHARS)),
            "cc" => cc.push(clean(&value, false, MAX_FIELD_CHARS)),
            "bcc" => bcc.push(clean(&value, false, MAX_FIELD_CHARS)),
            "subject" if mailto.subject.is_empty() => {
                mailto.subject = clean(&value, false, MAX_FIELD_CHARS);
            }
            "body" if mailto.body.is_empty() => {
                mailto.body = clean(&value, true, MAX_BODY_CHARS);
            }
            _ => {}
        }
    }
    mailto.to = join(&to);
    mailto.cc = join(&cc);
    mailto.bcc = join(&bcc);
    Some(mailto)
}

/// Open a new message filled from a `mailto:` link. Returns false when the
/// link is not one, and then leaves the composer alone.
pub(crate) fn open(app: &crate::AppWindow, link: &str) -> bool {
    let Some(mailto) = parse(link) else {
        return false;
    };
    // A message being written is not written over.
    if app.get_compose_open() {
        crate::composer_window::keep_writing(app);
        return true;
    }
    app.invoke_open_compose();
    app.set_compose_to(mailto.to.into());
    app.set_compose_cc(mailto.cc.into());
    app.set_compose_bcc(mailto.bcc.into());
    app.set_compose_subject(mailto.subject.into());
    if !mailto.body.is_empty() {
        app.invoke_edit_compose_body(mailto.body.into(), 0, 0, "".into());
    }
    true
}

/// Opens the message when the accounts are loaded, so that the sender can be
/// chosen from them; after 30 seconds without accounts it opens anyway.
#[cfg(desktop)]
pub(crate) fn open_when_ready(
    app: &crate::AppWindow,
    state: std::rc::Rc<std::cell::RefCell<crate::InboxState>>,
    link: String,
) {
    let timer = std::rc::Rc::new(slint::Timer::default());
    let started = std::time::Instant::now();
    let (weak, keep) = (slint::ComponentHandle::as_weak(app), std::rc::Rc::clone(&timer));
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(200),
        move || {
            if !state.borrow().using_core && started.elapsed() < std::time::Duration::from_secs(30)
            {
                return;
            }
            keep.stop();
            if let Some(app) = weak.upgrade() {
                open(&app, &link);
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_link_fills_the_fields() {
        let m = parse("mailto:ann@example.com,bob@example.com?cc=carol@example.com&subject=Hello%20there&body=Hi%0D%0Abye").unwrap();
        assert_eq!(m.to, "ann@example.com, bob@example.com");
        assert_eq!(m.cc, "carol@example.com");
        assert_eq!(m.subject, "Hello there");
        assert_eq!(m.body, "Hi\nbye");
        assert_eq!(m.bcc, "");
    }

    #[test]
    fn the_scheme_is_case_insensitive_and_other_links_are_refused() {
        assert!(parse("MAILTO:a@example.com").is_some());
        assert!(parse("https://example.com").is_none());
        assert!(parse("mailto").is_none());
        assert!(!is_mailto("mail"));
    }

    #[test]
    fn to_in_the_query_adds_to_the_path_and_empty_paths_work() {
        let m = parse("mailto:?to=a@example.com&to=b@example.com&subject=x").unwrap();
        assert_eq!(m.to, "a@example.com, b@example.com");
        let m = parse("mailto:a@example.com?to=b@example.com").unwrap();
        assert_eq!(m.to, "a@example.com, b@example.com");
    }

    #[test]
    fn line_breaks_controls_and_bidi_characters_are_removed_from_single_line_fields() {
        let m = parse(
            "mailto:a@example.com%0D%0ABcc:%20evil@example.com?subject=Hi%0D%0ABcc:%20x%00%E2%80%AEgnp",
        )
        .unwrap();
        assert!(!m.to.contains(['\r', '\n']));
        assert!(!m.subject.contains(['\r', '\n', '\0', '\u{202E}']));
        assert_eq!(m.bcc, "");
    }

    #[test]
    fn other_header_names_are_ignored() {
        let m = parse(
            "mailto:a@example.com?attach=/etc/passwd&in-reply-to=%3Cx%3E&from=eve@example.com&x-header=1",
        )
        .unwrap();
        assert_eq!(
            m,
            Mailto {
                to: "a@example.com".into(),
                ..Mailto::default()
            }
        );
    }

    #[test]
    fn fields_are_bounded() {
        let long = "a".repeat(MAX_BODY_CHARS * 2);
        let m = parse(&format!("mailto:a@example.com?subject={long}&body={long}")).unwrap();
        assert_eq!(m.subject.chars().count(), MAX_FIELD_CHARS);
        assert_eq!(m.body.chars().count(), MAX_BODY_CHARS);
    }

    #[test]
    fn only_the_first_subject_and_body_count() {
        let m = parse("mailto:a@example.com?subject=one&subject=two&body=b1&body=b2").unwrap();
        assert_eq!((m.subject.as_str(), m.body.as_str()), ("one", "b1"));
    }
}
