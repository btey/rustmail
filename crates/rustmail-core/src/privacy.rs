//! What a message would tell its sender: pictures that report it was opened
//! and links that carry tracking parameters. Everything is judged from the
//! message itself; nothing is sent anywhere.

use html5ever::tokenizer::{
    BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer,
};
use std::cell::RefCell;

/// Longer bodies are only checked up to here.
const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
const MAX_ITEMS: usize = 1000;

/// Query parameters that only identify a campaign or a reader. Names that a
/// site may need to work (`ref`, `id`, `source`) are left alone.
const TRACKING: &[&str] = &[
    "_hsenc",
    "_hsmi",
    "_openstat",
    "dclid",
    "fbclid",
    "gbraid",
    "gclid",
    "hsctatracking",
    "igshid",
    "mc_cid",
    "mc_eid",
    "mkt_tok",
    "ml_subscriber",
    "ml_subscriber_hash",
    "msclkid",
    "oly_anon_id",
    "oly_enc_id",
    "s_cid",
    "twclid",
    "vero_id",
    "wbraid",
    "wickedid",
    "yclid",
];

fn is_tracking(parameter: &str) -> bool {
    let name = parameter
        .split_once('=')
        .map_or(parameter, |(name, _)| name)
        .to_ascii_lowercase();
    name.starts_with("utm_") || TRACKING.contains(&name.as_str())
}

/// `url` without its tracking parameters, or `None` when it has none. The rest
/// of the address is kept byte for byte.
pub fn strip_tracking(url: &str) -> Option<String> {
    let url = url.trim();
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return None;
    }
    let (before_fragment, fragment) = match url.split_once('#') {
        Some((before, fragment)) => (before, Some(fragment)),
        None => (url, None),
    };
    let (base, query) = before_fragment.split_once('?')?;
    let kept: Vec<&str> = query.split('&').filter(|p| !is_tracking(p)).collect();
    if kept.len() == query.split('&').count() {
        return None;
    }
    let mut out = base.to_owned();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    Some(out)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PrivacyReport {
    /// Pictures fetched from a server when remote images are shown.
    pub remote_images: u32,
    /// Those of them too small or hidden to be anything but a read marker.
    pub hidden_images: u32,
    /// Links carrying tracking parameters.
    pub tracked_links: u32,
}

impl PrivacyReport {
    pub fn add(&mut self, other: Self) {
        self.remote_images = self.remote_images.saturating_add(other.remote_images);
        self.hidden_images = self.hidden_images.saturating_add(other.hidden_images);
        self.tracked_links = self.tracked_links.saturating_add(other.tracked_links);
    }
}

fn attribute<'a>(tag: &'a Tag, name: &str) -> Option<&'a str> {
    tag.attrs
        .iter()
        .find(|a| &*a.name.local == name)
        .map(|a| &*a.value)
}

fn hidden(tag: &Tag) -> bool {
    let tiny = |name: &str| {
        attribute(tag, name)
            .and_then(|v| v.trim().trim_end_matches("px").parse::<u32>().ok())
            .is_some_and(|v| v <= 1)
    };
    let style: String = attribute(tag, "style")
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    (tiny("width") && tiny("height"))
        || style.contains("display:none")
        || style.contains("visibility:hidden")
}

struct Sink(RefCell<PrivacyReport>, RefCell<usize>);

impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
        let Token::TagToken(tag) = token else {
            return TokenSinkResult::Continue;
        };
        let mut seen = self.1.borrow_mut();
        if tag.kind != TagKind::StartTag || *seen >= MAX_ITEMS {
            return TokenSinkResult::Continue;
        }
        let mut report = self.0.borrow_mut();
        match &*tag.name {
            "img" => {
                *seen += 1;
                let source = attribute(&tag, "src").unwrap_or_default().trim();
                let source = source.get(..8).unwrap_or(source).to_ascii_lowercase();
                if source.starts_with("http://")
                    || source.starts_with("https://")
                    || source.starts_with("//")
                {
                    report.remote_images += 1;
                    report.hidden_images += u32::from(hidden(&tag));
                }
            }
            "a" => {
                *seen += 1;
                let tracked = attribute(&tag, "href").and_then(strip_tracking).is_some();
                report.tracked_links += u32::from(tracked);
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

pub fn report(html: &str) -> PrivacyReport {
    let mut end = html.len().min(MAX_HTML_BYTES);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    let tokenizer = Tokenizer::new(
        Sink(RefCell::default(), RefCell::new(0)),
        Default::default(),
    );
    let input = BufferQueue::default();
    input.push_back(html[..end].into());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    *tokenizer.sink.0.borrow()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tracking_parameters_are_removed() {
        for (given, wanted) in [
            (
                "https://x.org/a?id=7&utm_source=n&UTM_medium=m&q=a%20b#part",
                "https://x.org/a?id=7&q=a%20b#part",
            ),
            ("http://x.org/?fbclid=abc", "http://x.org/"),
            ("HTTPS://x.org/?mc_eid=1&x", "HTTPS://x.org/?x"),
        ] {
            assert_eq!(strip_tracking(given).as_deref(), Some(wanted), "{given}");
        }
        for same in [
            "https://x.org/a?ref=7&source=mail",
            "https://x.org/utm_source=1",
            "https://x.org/#?utm_source=1",
            "mailto:a@x.org?utm_source=1",
            "é",
        ] {
            assert_eq!(strip_tracking(same), None, "{same}");
        }
    }

    #[test]
    fn pictures_and_tracked_links_are_counted() {
        let html = r#"<img src="https://t.test/o.gif" width="1" height="1">
            <img src="//t.test/p.png" style="Display: none">
            <img src="https://x.test/logo.png" width="120" height="1">
            <img src="cid:part1" width="1" height="1">
            <a href="https://x.test/?utm_campaign=a">one</a><a href="https://x.test/">two</a>"#;
        assert_eq!(
            report(html),
            PrivacyReport {
                remote_images: 3,
                hidden_images: 2,
                tracked_links: 1,
            }
        );
    }
}
