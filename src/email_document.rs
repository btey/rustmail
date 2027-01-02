//! Non-rendering email policies. Tokenization bounds work before recursive layout.
use html5ever::tokenizer::{BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer};
use std::cell::RefCell;

pub const MAX_HTML_BYTES: usize = 24 * 1024 * 1024;
const MAX_TAGS: usize = 20_000;
const MAX_DEPTH: usize = 96;
const MAX_TEXT_BYTES: usize = 1_000_000;
/// Characters in a row with nowhere to break a line, and marks stacked on one
/// letter, before laying the text out takes minutes.
const MAX_RUN: usize = 10_000;
const MAX_MARKS: usize = 32;
/// Where a plain-text fallback breaks a longer run.
const FALLBACK_RUN: usize = 2_000;

/// How far into an unbreakable run, and into a stack of marks, the text is.
#[derive(Default, Clone, Copy)]
struct Run {
    length: usize,
    marks: usize,
}
impl Run {
    fn push(&mut self, c: char) {
        // Combining and zero-width characters.
        if matches!(c, '\u{300}'..='\u{36F}' | '\u{483}'..='\u{489}' | '\u{591}'..='\u{5C7}'
            | '\u{610}'..='\u{61A}' | '\u{64B}'..='\u{65F}' | '\u{E31}' | '\u{E34}'..='\u{E3A}'
            | '\u{E47}'..='\u{E4E}' | '\u{1AB0}'..='\u{1AFF}' | '\u{1DC0}'..='\u{1DFF}'
            | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
            | '\u{20D0}'..='\u{20FF}' | '\u{FE00}'..='\u{FE0F}' | '\u{FE20}'..='\u{FE2F}')
        {
            self.marks += 1;
            self.length += 1;
        } else if c.is_whitespace()
            // Chinese, Japanese and Korean break between characters.
            || matches!(c, '\u{3000}'..='\u{9FFF}' | '\u{AC00}'..='\u{D7AF}'
                | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{3FFFF}')
        {
            *self = Self::default();
        } else {
            self.marks = 0;
            self.length += 1;
        }
    }
}

/// `text` as it can be put on screen or in the composer without stalling: as
/// it is, unless it holds a run or a stack of marks past the limits.
pub(crate) fn layout_safe(text: String) -> String {
    let mut run = Run::default();
    let stalls = text.chars().any(|c| {
        run.push(c);
        run.length > MAX_RUN || run.marks > MAX_MARKS
    });
    if stalls { break_runs(&text) } else { text }
}

/// `text` with no run or stack of marks past the limits.
fn break_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = Run::default();
    for c in text.chars() {
        run.push(c);
        if run.marks > MAX_MARKS {
            continue;
        }
        if run.length > FALLBACK_RUN {
            out.push('\n');
            run = Run::default();
            run.push(c);
        }
        out.push(c);
    }
    out
}

pub fn escape(text: &str) -> String {
    let extra: usize = text
        .bytes()
        .map(|byte| match byte {
            b'&' => 4,
            b'<' | b'>' => 3,
            b'"' => 5,
            _ => 0,
        })
        .sum();
    let mut output = String::with_capacity(text.len() + extra);
    append_escaped(&mut output, text);
    output
}

pub(crate) fn append_escaped(output: &mut String, text: &str) {
    let mut start = 0;
    for (index, byte) in text.bytes().enumerate() {
        let escaped = match byte {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            _ => continue,
        };
        output.push_str(&text[start..index]);
        output.push_str(escaped);
        start = index + 1;
    }
    output.push_str(&text[start..]);
}

#[derive(Default)]
struct Scan {
    stack: Vec<html5ever::LocalName>,
    count: usize,
    excessive: bool,
    text: String,
    remote: bool,
    export: String,
    raw: Option<html5ever::LocalName>,
    emit_export: bool,
    collect_text: bool,
    truncated: bool,
    run: Run,
}
impl Scan {
    fn append_text(&mut self, text: &str) {
        if !self.collect_text {
            return;
        }
        for c in text.chars() {
            self.run.push(c);
            self.excessive |= self.run.length > MAX_RUN || self.run.marks > MAX_MARKS;
        }
        let remaining = MAX_TEXT_BYTES.saturating_sub(self.text.len());
        let end = text.floor_char_boundary(remaining.min(text.len()));
        self.text.push_str(&text[..end]);
        if end < text.len() {
            self.truncated = true;
            self.excessive = true;
        }
    }
}
struct Sink(RefCell<Scan>);
impl TokenSink for Sink {
    type Handle = ();
    fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
        let mut s = self.0.borrow_mut();
        match token {
            Token::TagToken(tag) => {
                let name = tag.name;
                // A new block or line ends a word; an inline tag does not.
                if matches!(
                    name.as_str(),
                    "p" | "div" | "br" | "tr" | "td" | "li" | "pre" | "h1" | "h2" | "h3" | "style"
                ) {
                    s.run = Run::default();
                }
                if tag.kind == TagKind::EndTag {
                    if let Some(index) = s.stack.iter().rposition(|n| n == &name) {
                        s.stack.truncate(index);
                    }
                    if matches!(name.as_str(), "script" | "style" | "title") {
                        s.raw = None;
                    }
                    if s.emit_export
                        && !matches!(name.as_str(), "meta" | "base" | "link" | "script")
                    {
                        s.export.push_str("</");
                        s.export.push_str(&name);
                        s.export.push('>');
                    }
                    if matches!(
                        name.as_str(),
                        "p" | "div" | "tr" | "li" | "pre" | "h1" | "h2" | "h3"
                    ) {
                        s.append_text("\n");
                    }
                } else {
                    s.count += 1;
                    if !matches!(
                        name.as_str(),
                        "area"
                            | "base"
                            | "br"
                            | "col"
                            | "embed"
                            | "hr"
                            | "img"
                            | "input"
                            | "link"
                            | "meta"
                            | "param"
                            | "source"
                            | "track"
                            | "wbr"
                    ) {
                        if s.stack.len() <= MAX_DEPTH {
                            s.stack.push(name.clone());
                        } else {
                            s.excessive = true;
                        }
                    }
                    if s.count > MAX_TAGS || s.stack.len() > MAX_DEPTH {
                        s.excessive = true;
                    }
                    for attr in &tag.attrs {
                        let value = attr.value.as_ref();
                        let attr_name = attr.name.local.as_str();
                        if (matches!(attr_name, "colspan" | "rowspan" | "span")
                            && value.parse::<u64>().is_ok_and(|n| n > 512))
                            || (attr_name == "style" && excessive_css(value))
                        {
                            s.excessive = true;
                        }
                        if (name.as_str() == "img"
                            && attr.name.local.as_str() == "src"
                            && is_remote(value))
                            || (attr.name.local.as_str() == "style" && css_remote(value))
                        {
                            s.remote = true;
                        }
                    }
                    if s.emit_export
                        && !matches!(name.as_str(), "meta" | "base" | "link" | "script")
                    {
                        s.export.push('<');
                        s.export.push_str(&name);
                        for attr in &tag.attrs {
                            let n = attr.name.local.as_str();
                            if !n.starts_with("on") && n != "srcdoc" {
                                s.export.push(' ');
                                s.export.push_str(n);
                                s.export.push_str("=\"");
                                append_escaped(&mut s.export, &attr.value);
                                s.export.push('"');
                            }
                        }
                        s.export.push('>');
                    }
                    if name.as_str() == "br" {
                        s.append_text("\n");
                    }
                    if name.as_str() == "img"
                        && let Some(alt) = tag.attrs.iter().find(|a| a.name.local.as_str() == "alt")
                    {
                        s.append_text(&alt.value);
                    }
                    if matches!(name.as_str(), "script" | "style" | "title") {
                        s.raw = Some(name.clone());
                        return TokenSinkResult::RawData(if name.as_str() == "title" {
                            html5ever::tokenizer::states::RawKind::Rcdata
                        } else {
                            html5ever::tokenizer::states::RawKind::Rawtext
                        });
                    }
                }
            }
            Token::CharacterTokens(text) => {
                if s.raw.as_deref() == Some("style") {
                    s.remote |= css_remote(&text);
                    s.excessive |= excessive_css(&text);
                    if s.emit_export {
                        s.export.push_str(&text);
                    }
                } else if s.raw.as_deref() != Some("script") {
                    if s.emit_export {
                        append_escaped(&mut s.export, &text);
                    }
                    if s.raw.is_none() {
                        s.append_text(&text);
                    }
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}
fn scan(html: &str, emit_export: bool, collect_text: bool) -> Scan {
    scan_into(html, emit_export, collect_text, String::new())
}

fn scan_into(html: &str, emit_export: bool, collect_text: bool, export: String) -> Scan {
    let sink = Sink(RefCell::new(Scan {
        emit_export,
        collect_text,
        export,
        ..Default::default()
    }));
    let tokenizer = Tokenizer::new(sink, Default::default());
    let input = BufferQueue::default();
    input.push_back(html.into());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    tokenizer.sink.0.into_inner()
}
fn excessive_css(css: &str) -> bool {
    if css.len() > 512 * 1024 {
        return true;
    }
    css_tokens_excessive(&mut cssparser::Parser::new(css), 0)
}

fn css_tokens_excessive(parser: &mut cssparser::Parser<'_>, depth: usize) -> bool {
    use cssparser::Token as CssToken;
    if depth > 64 {
        return true;
    }
    while let Ok(token) = parser.next() {
        match token {
            // Bound numeric magnitude, not decimal precision or digits in URLs,
            // selectors, comments, strings, and colors. Marketing generators
            // routinely emit widths such as 172.89473684210526px.
            CssToken::Number { value, .. } | CssToken::Dimension { value, .. }
                if !value.is_finite() || value.abs() >= 100_000_000.0 =>
            {
                return true;
            }
            CssToken::Percentage { unit_value, .. }
                if !unit_value.is_finite() || unit_value.abs() >= 1_000_000.0 =>
            {
                return true;
            }
            CssToken::Function(name) if name.eq_ignore_ascii_case("url") => {
                // Contents are resource identifiers, not layout expressions.
            }
            CssToken::Function(name) => {
                let repeat = name.eq_ignore_ascii_case("repeat");
                let mut excessive = false;
                let _: Result<(), cssparser::ParseError<()>> =
                    parser.parse_nested_block(|nested| {
                        if repeat
                            && nested
                                .try_parse(|p| p.expect_number())
                                .is_ok_and(|n| n > 512.0)
                        {
                            excessive = true;
                        }
                        excessive |= css_tokens_excessive(nested, depth + 1);
                        Ok(())
                    });
                if excessive {
                    return true;
                }
            }
            CssToken::ParenthesisBlock
            | CssToken::CurlyBracketBlock
            | CssToken::SquareBracketBlock => {
                let mut excessive = false;
                let _: Result<(), cssparser::ParseError<()>> =
                    parser.parse_nested_block(|nested| {
                        excessive = css_tokens_excessive(nested, depth + 1);
                        Ok(())
                    });
                if excessive {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

// HTML templates contain indentation and empty spacer rows. Preserve paragraph
// separation and preformatted indentation without making recovery text start
// thousands of blank lines below the viewport.
fn readable_fallback(text: &str) -> String {
    let mut result = String::new();
    let mut blank = false;
    for line in text.trim().lines() {
        if line.trim().is_empty() {
            if !blank {
                result.push('\n');
            }
            blank = true;
        } else {
            result.push_str(line.trim_end());
            result.push('\n');
            blank = false;
        }
    }
    result.truncate(result.trim_end().len());
    break_runs(&result)
}

fn is_remote(value: &str) -> bool {
    let value = value.trim().as_bytes();
    value
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https:"))
        || value
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"http:"))
        || value.starts_with(b"//")
}
fn css_remote(css: &str) -> bool {
    // CSS escapes are conservatively counted as remote when a URL is present.
    contains_ascii_case_insensitive(css, b"url(")
        && (contains_ascii_case_insensitive(css, b"http:")
            || contains_ascii_case_insensitive(css, b"https:")
            || css.contains("//")
            || css.contains('\\'))
}

fn contains_ascii_case_insensitive(value: &str, needle: &[u8]) -> bool {
    value
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}
pub fn has_remote_images(html: &str) -> bool {
    scan(
        &html[..html.floor_char_boundary(html.len().min(MAX_HTML_BYTES))],
        false,
        false,
    )
    .remote
}
pub fn bounded_html(html: &str) -> (String, Option<String>) {
    if html.len() > MAX_HTML_BYTES {
        return ("<p>This message is too large to render. Use the original source or plain text view.</p>".into(), Some("Message exceeds the HTML size limit.".into()));
    }
    let s = scan(html, false, true);
    if s.excessive {
        return (
            format!(
                "<pre style='margin:16px;white-space:pre-wrap;overflow-wrap:anywhere;color:#111;background:#fff'>{}</pre>",
                escape(&readable_fallback(&s.text))
            ),
            Some(if s.truncated { "Message text exceeds the display limit. Full content is available in the original source." } else { "Complex message shown as plain text." }.into()),
        );
    }
    (html.into(), None)
}
pub fn fallback(html: &str) -> String {
    readable_fallback(
        &scan(
            &html[..html.floor_char_boundary(html.len().min(MAX_HTML_BYTES))],
            false,
            true,
        )
        .text,
    )
}

pub fn export_html(html: &str, print: bool) -> String {
    // Exports never fetch live remote content. Embedded MIME resources remain
    // available; explicit clicked links still open normally in the browser.
    const PRINT: &str = "window.addEventListener('load',()=>window.print())";
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let policy = if print {
        format!(
            "script-src 'sha256-{}'",
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(PRINT.as_bytes()))
        )
    } else {
        "script-src 'none'".into()
    };
    let prefix = format!(
        "<!doctype html><html><head><meta charset='utf-8'><meta http-equiv='Content-Security-Policy' content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'; font-src data:; {policy}; base-uri 'none'; form-action 'none'\"></head><body>"
    );
    let mut output = scan_into(html, true, false, prefix).export;
    if print {
        output.push_str("<script>");
        output.push_str(PRINT);
        output.push_str("</script>");
    }
    output.push_str("</body></html>");
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_that_cannot_be_laid_out_quickly_is_shown_broken_up() {
        for hostile in [
            format!("<p>{}</p>", "a".repeat(50_000)),
            format!("<p>a<b></b>{}</p>", "a".repeat(MAX_RUN)),
            format!("<p>e{}</p>", "\u{301}".repeat(100)),
        ] {
            let (html, notice) = bounded_html(&hostile);
            assert!(notice.is_some());
            let longest = html.split_whitespace().map(|w| w.chars().count()).max();
            assert!(longest.unwrap() <= FALLBACK_RUN + 100, "{longest:?}");
            assert!(html.matches('\u{301}').count() <= MAX_MARKS);
        }
        // Long text with places to break, and accents, are left alone.
        for ordinary in [
            format!("<p>{}</p>", "word ".repeat(20_000)),
            format!("<p>{}</p>", "\u{4E2D}".repeat(50_000)),
            format!("<p>{}</p>", "a".repeat(5_000)).repeat(3),
            "<p>e\u{301}\u{302}</p>".to_owned(),
        ] {
            assert!(bounded_html(&ordinary).1.is_none());
        }
    }
    #[test]
    fn remote_checks_preserve_ascii_case_and_unicode_edges() {
        for value in [
            " HtTpS://test.dev/a ",
            "HTTP:x",
            "//test.dev",
            "éHTTPS:x",
            "https",
            "cid:x",
            "",
        ] {
            let old = value.trim().to_ascii_lowercase();
            assert_eq!(
                is_remote(value),
                old.starts_with("https:") || old.starts_with("http:") || old.starts_with("//")
            );
        }
        for value in [
            "éURL(HTTPS:x)",
            "URL(\\68ttp:x)",
            "url(cid:x)",
            "Url(//test.dev)",
            "url(x) HTTP:y",
            "url",
            "",
        ] {
            let old = value.to_ascii_lowercase();
            assert_eq!(
                css_remote(value),
                old.contains("url(")
                    && (old.contains("http:")
                        || old.contains("https:")
                        || old.contains("//")
                        || old.contains('\\'))
            );
        }
    }
    #[test]
    fn escaping_reserves_only_the_final_unicode_output() {
        let text = "<&\"é👩‍🚀>".repeat(10_000);
        let escaped = escape(&text);
        assert_eq!(escaped, "&lt;&amp;&quot;é👩‍🚀&gt;".repeat(10_000));
        assert_eq!(escaped.capacity(), escaped.len());
    }
    #[test]
    fn remote_and_export_scans_do_not_retain_recovery_text() {
        let html = format!(
            "<p>{}</p><img src='https://example.test/a'>",
            "é".repeat(500_000)
        );
        let remote = scan(&html, false, false);
        assert!(remote.remote);
        assert_eq!(remote.text.capacity(), 0);
        let export = scan(&html, true, false);
        assert!(export.export.contains("é"));
        assert_eq!(export.text.capacity(), 0);
        assert_eq!(scan(&html, false, true).text.len(), MAX_TEXT_BYTES);
    }
    #[test]
    fn generated_css_precision_and_identifiers_are_not_complexity() {
        for css in [
            "width:33.333333333333336%;max-width:172.89473684210526px",
            ".mj-column-per-33-333333333333336 { width:33.333333333333336% !important }",
            "background:url(https://example.test/12345678901234567890.png)",
            "background:url('https://example.test/12345678901234567890.png')",
            "content:'12345678901234567890'; /* ((([[[ 999999999999999 */",
            "max-width:NaNpx;padding:auto;font-size:max(16px,1rem)",
        ] {
            assert!(!excessive_css(css), "{css}");
        }
        for css in [
            "width:100000000px",
            "width:1e12px",
            "width:1e999px",
            "width:100000000%",
            "grid-template-columns:repeat(513,1px)",
            "@media screen { .grid {grid-template-columns:RePeAt(1000000,1px)} }",
        ] {
            assert!(excessive_css(css), "{css}");
        }
        assert!(excessive_css(&format!(
            "width:{}1px{}",
            "calc(".repeat(70),
            ")".repeat(70)
        )));
    }

    #[test]
    fn marketing_templates_keep_html_and_recovery_starts_with_content() {
        for html in [
            include_str!("../resources/test-emails/revolut-precision.html"),
            include_str!("../resources/test-emails/mailersend-precision.html"),
        ] {
            let (bounded, notice) = bounded_html(html);
            assert!(notice.is_none(), "{notice:?}");
            assert_eq!(bounded, html);
        }
        let html = format!(
            "<body>{}<div style='width:1e12px'>Visible recovery</div>{}<p>Second paragraph</p></body>",
            "\n ".repeat(500),
            "\n ".repeat(500)
        );
        let (bounded, notice) = bounded_html(&html);
        assert!(notice.is_some());
        assert!(
            bounded.contains(">Visible recovery\n\n Second paragraph"),
            "{bounded}"
        );
        assert!(bounded.len() < 250);
        assert!(fallback(&html).starts_with("Visible recovery"));
    }

    #[test]
    fn limits_and_export_policy() {
        let html = format!("{}text{}", "<div>".repeat(100), "</div>".repeat(100));
        assert!(bounded_html(&html).1.is_some());
        let exported = export_html(
            "<meta http-equiv='refresh' content='0;url=https://evil.test'><p>Hello</p><script>bad()</script>",
            false,
        );
        assert!(!exported.contains("refresh"));
        assert!(!exported.contains("bad()"));
        assert!(exported.contains("img-src data:"));
        assert!(has_remote_images(
            "<img src='&#104;ttps://example.com/a.png'>"
        ));
        assert!(!has_remote_images("<a href='https://example.com'>link</a>"));
        let huge = "é".repeat(MAX_TEXT_BYTES);
        let result = scan(&huge, false, true);
        assert!(result.truncated);
        assert!(result.text.len() <= MAX_TEXT_BYTES);
        assert!(bounded_html(&huge).1.unwrap().contains("display limit"));
        assert!(
            bounded_html("<table><tr><td colspan='1000000'>Large span</td></tr></table>")
                .1
                .is_some()
        );
        assert!(bounded_html("<div style='display:grid;grid-template-columns:repeat(1000000,1px)'>Large grid</div>").1.is_some());
        assert!(export_html("<p>Print</p>", true).contains("script-src 'sha256-"));
        assert!(
            !export_html("<body onload='steal()'><script>steal()</script>", true)
                .contains("steal()")
        );
    }
}
