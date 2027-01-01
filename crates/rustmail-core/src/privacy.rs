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

/// Redirect pages that only record the click: the host, the path and the
/// parameter that holds the real address. Scanners that check a link when it is
/// clicked (Outlook Safe Links, Proofpoint) are deliberately not listed.
const REDIRECTS: &[(&str, &str, &[&str])] = &[
    ("google.com", "/url", &["q", "url"]),
    ("www.google.com", "/url", &["q", "url"]),
    ("l.facebook.com", "/l.php", &["u"]),
    ("lm.facebook.com", "/l.php", &["u"]),
    ("l.instagram.com", "/", &["u"]),
    ("www.youtube.com", "/redirect", &["q"]),
    ("out.reddit.com", "", &["url"]),
    ("slack-redir.net", "/link", &["url"]),
    ("www.linkedin.com", "/redir/redirect", &["url"]),
    ("www.linkedin.com", "/safety/go", &["url"]),
];

/// The web address a known redirect page sends to.
fn redirect_target(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let (_, _, names) = REDIRECTS
        .iter()
        .find(|(known, path, _)| host == *known && (path.is_empty() || parsed.path() == *path))?;
    let target = names.iter().find_map(|name| {
        parsed
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    })?;
    // Only another web address; anything else stays behind the redirect page.
    let next = url::Url::parse(&target).ok()?;
    (matches!(next.scheme(), "http" | "https") && next.host_str().is_some())
        .then(|| next.to_string())
}

/// `url` without a recording redirect page and without tracking parameters, or
/// `None` when it has neither.
pub fn strip_tracking(url: &str) -> Option<String> {
    let mut current = url.trim().to_owned();
    let mut changed = false;
    // A few layers at most, so a loop of redirects ends.
    for _ in 0..3 {
        let Some(next) = redirect_target(&current) else {
            break;
        };
        current = next;
        changed = true;
    }
    match strip_parameters(&current) {
        Some(stripped) => Some(stripped),
        None => changed.then_some(current),
    }
}

/// Where a web address written in running text ends.
fn address_end(text: &str, html: bool) -> usize {
    let mut end = text
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`'))
        .unwrap_or(text.len());
    if html {
        for entity in ["&lt;", "&gt;", "&quot;", "&nbsp;", "&#"] {
            end = text[..end].find(entity).unwrap_or(end);
        }
    }
    let trimmed = text[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '\'']);
    trimmed.len()
}

/// `url` as written in HTML, cleaned and written the same way.
fn clean_written(url: &str) -> Option<String> {
    // Other entities could stand for a separator, so such an address stays.
    if url.replace("&#38;", "&").contains("&#") {
        return None;
    }
    let decoded = url.replace("&amp;", "&").replace("&#38;", "&");
    let cleaned = strip_tracking(&decoded)?;
    Some(
        cleaned
            .replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;")
            .replace('<', "&lt;"),
    )
}

fn clean_run(text: &str, html: bool, out: &mut String) {
    let mut rest = text;
    while let Some(at) = rest.find("http") {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if !(rest.starts_with("http://") || rest.starts_with("https://")) {
            out.push_str("http");
            rest = &rest[4..];
            continue;
        }
        let (url, after) = rest.split_at(address_end(rest, html));
        let cleaned = if html {
            clean_written(url)
        } else {
            strip_tracking(url)
        };
        out.push_str(cleaned.as_deref().unwrap_or(url));
        rest = after;
    }
    out.push_str(rest);
}

/// Plain text with the tracking removed from the addresses in it.
pub fn clean_text_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    clean_run(text, false, &mut out);
    out
}

/// Where the tag that starts `html` ends (after its `>`), quotes respected.
fn tag_end(html: &str) -> usize {
    let mut quote = None;
    let mut previous = ' ';
    for (at, c) in html.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '>' => return at + 1,
            None if matches!(c, '"' | '\'') && previous == '=' => quote = Some(c),
            None => {}
        }
        if !c.is_whitespace() {
            previous = c;
        }
    }
    html.len()
}

/// One `<a …>` or `<area …>` tag with its `href` cleaned.
fn clean_tag(tag: &str, out: &mut String) {
    let lower = tag.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut at = 0;
    while let Some(found) = lower[at..].find("href") {
        let name = at + found;
        at = name + 4;
        if !bytes[name - 1].is_ascii_whitespace() && !matches!(bytes[name - 1], b'"' | b'\'') {
            continue;
        }
        let Some(value) = tag[at..]
            .trim_start()
            .strip_prefix('=')
            .map(str::trim_start)
        else {
            continue;
        };
        let (value, end) = match value.chars().next() {
            Some(q @ ('"' | '\'')) => (&value[1..], value[1..].find(q)),
            _ => (value, value.find(|c: char| c.is_whitespace() || c == '>')),
        };
        let Some(end) = end else { break };
        let start = tag.len() - value.len();
        match clean_written(value[..end].trim()) {
            Some(cleaned) => {
                out.push_str(&tag[..start]);
                out.push_str(&cleaned);
                out.push_str(&tag[start + end..]);
            }
            None => out.push_str(tag),
        }
        return;
    }
    out.push_str(tag);
}

/// HTML with the tracking removed from link targets and from addresses written
/// in the text. Everything else is kept byte for byte.
pub fn clean_html_links(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        clean_run(&rest[..at], true, &mut out);
        rest = &rest[at..];
        let end = if rest.starts_with("<!--") {
            rest.find("-->").map_or(rest.len(), |i| i + 3)
        } else if rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!') {
            tag_end(rest)
        } else {
            1
        };
        let (tag, after) = rest.split_at(end);
        let name: String = tag[1..]
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_lowercase();
        match name.as_str() {
            "a" | "area" => clean_tag(tag, &mut out),
            _ => out.push_str(tag),
        }
        rest = after;
        // Style and script text is not prose.
        if matches!(name.as_str(), "style" | "script") {
            let close = format!("</{name}");
            let skip = rest.to_ascii_lowercase().find(&close).unwrap_or(rest.len());
            out.push_str(&rest[..skip]);
            rest = &rest[skip..];
        }
    }
    clean_run(rest, true, &mut out);
    out
}

/// The rest of the address is kept byte for byte.
fn strip_parameters(url: &str) -> Option<String> {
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
    fn quoted_links_lose_tracking_and_nothing_else_changes() {
        let html = concat!(
            "<div class=\"a>b\" style='color:red'><!-- http://x.org/?utm_source=c -->",
            "<a data-href=\"keep\" href=\"https://x.org/p?a=1&amp;utm_source=m&amp;b=2\">",
            "https://x.org/p?a=1&amp;fbclid=9</a>, see (https://x.org/?gclid=1). ",
            "<img src=\"https://x.org/i?utm_id=1\"><A HREF='https://x.org/?a=&#39;1'>t</A> 1 < 2</div>"
        );
        let expected = concat!(
            "<div class=\"a>b\" style='color:red'><!-- http://x.org/?utm_source=c -->",
            "<a data-href=\"keep\" href=\"https://x.org/p?a=1&amp;b=2\">",
            "https://x.org/p?a=1</a>, see (https://x.org/). ",
            "<img src=\"https://x.org/i?utm_id=1\"><A HREF='https://x.org/?a=&#39;1'>t</A> 1 < 2</div>"
        );
        assert_eq!(clean_html_links(html), expected);
        assert_eq!(
            clean_text_links("> <https://x.org/?utm_source=a&q=1>, http and httpx://y"),
            "> <https://x.org/?q=1>, http and httpx://y"
        );
    }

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
    fn known_redirect_pages_are_skipped() {
        for (given, wanted) in [
            (
                "https://www.google.com/url?q=https%3A%2F%2Fx.org%2Fa%3Fid%3D1%26utm_source%3Dn&sa=D",
                "https://x.org/a?id=1",
            ),
            (
                "https://l.facebook.com/l.php?u=https%3A%2F%2Fx.org%2F&h=AT0",
                "https://x.org/",
            ),
            (
                "https://www.youtube.com/redirect?event=v&q=https%3A%2F%2Fx.org%2Fpage",
                "https://x.org/page",
            ),
        ] {
            assert_eq!(strip_tracking(given).as_deref(), Some(wanted), "{given}");
        }
        for same in [
            // Not a web address behind it, another path, another host, a scanner.
            "https://www.google.com/url?q=javascript%3Aalert(1)",
            "https://www.google.com/search?q=https%3A%2F%2Fx.org",
            "https://google.com.evil.test/url?q=https%3A%2F%2Fx.org",
            "https://eur01.safelinks.protection.outlook.com/?url=https%3A%2F%2Fx.org",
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
