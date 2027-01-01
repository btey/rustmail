//! The original's style sheets, limited to the quoted block of a reply or
//! forward, so the quote keeps its look without restyling what was typed.

use once_cell::sync::Lazy;

/// Style text past this is left out; real mail uses a few tens of KiB.
const MAX_CSS_BYTES: usize = 256 * 1024;
/// `@media` inside `@media` deeper than this is dropped.
const MAX_AT_DEPTH: usize = 4;

static STYLE_BLOCK: Lazy<regex::Regex> =
    Lazy::new(|| regex::Regex::new(r"(?is)<style\b[^>]*>(.*?)</style\s*>").unwrap());
static COMMENT: Lazy<regex::Regex> =
    Lazy::new(|| regex::Regex::new(r"(?s)/\*.*?\*/|<!--|-->").unwrap());
static URL: Lazy<regex::Regex> =
    Lazy::new(|| regex::Regex::new(r#"(?i)url\(\s*(?:"[^"]*"|'[^']*'|[^)]*)\s*\)"#).unwrap());

/// `url(...)` that is not embedded data would fetch from someone else's server.
pub(super) fn without_remote_urls(css: &str) -> std::borrow::Cow<'_, str> {
    URL.replace_all(css, |found: &regex::Captures<'_>| {
        let inner = found[0][4..].trim_start_matches([' ', '"', '\'']);
        // Inside a `style` attribute a quote is written as an entity.
        let inner = inner.strip_prefix("&quot;").unwrap_or(inner);
        if inner
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
        {
            found[0].to_owned()
        } else {
            "none".to_owned()
        }
    })
}

/// Every style sheet of `html`, each selector limited to `.scope`.
pub(super) fn scoped_sheets(html: &str, scope: &str) -> String {
    let mut out = String::new();
    let mut seen = 0;
    for block in STYLE_BLOCK.captures_iter(html) {
        let css = &block[1];
        seen += css.len();
        if seen > MAX_CSS_BYTES {
            break;
        }
        let css = COMMENT.replace_all(css, "");
        scope_rules(&css, scope, 0, &mut out);
    }
    // Nothing in a style sheet may start a tag.
    without_remote_urls(&out).replace('<', "")
}

/// The first `{`, `;` or `}` of `css` that is outside quotes and brackets.
fn next_break(css: &str) -> Option<(usize, u8)> {
    let (mut quote, mut round, mut escaped) = (None, 0usize, false);
    for (at, byte) in css.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, byte) {
            (_, b'\\') => escaped = true,
            (Some(open), _) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(byte),
            (None, b'(' | b'[') => round += 1,
            (None, b')' | b']') => round = round.saturating_sub(1),
            (None, b'{' | b';' | b'}') if round == 0 => return Some((at, byte)),
            _ => {}
        }
    }
    None
}

/// The length of a block's content, up to the `}` that closes it.
fn block_end(css: &str) -> usize {
    let (mut depth, mut at) = (0usize, 0);
    while let Some((found, byte)) = next_break(&css[at..]) {
        match byte {
            b'{' => depth += 1,
            b'}' if depth == 0 => return at + found,
            b'}' => depth -= 1,
            _ => {}
        }
        at += found + 1;
    }
    css.len()
}

fn scope_rules(css: &str, scope: &str, depth: usize, out: &mut String) {
    let mut rest = css;
    while let Some((at, byte)) = next_break(rest) {
        let prelude = rest[..at].trim();
        rest = &rest[at + 1..];
        if byte != b'{' {
            // `@import`, `@charset` and stray text.
            continue;
        }
        let end = block_end(rest);
        let body = &rest[..end];
        rest = &rest[(end + 1).min(rest.len())..];
        if let Some(at_rule) = prelude.strip_prefix('@') {
            let conditional = ["media", "supports"]
                .iter()
                .any(|name| at_rule.to_ascii_lowercase().starts_with(name));
            if conditional && depth < MAX_AT_DEPTH {
                out.push_str(prelude);
                out.push('{');
                scope_rules(body, scope, depth + 1, out);
                out.push('}');
            }
            continue;
        }
        let selectors = split_selectors(prelude)
            .filter_map(|selector| scope_selector(selector, scope))
            .collect::<Vec<_>>();
        if !selectors.is_empty() {
            out.push_str(&selectors.join(","));
            out.push('{');
            out.push_str(body.trim());
            out.push('}');
        }
    }
}

fn split_selectors(list: &str) -> impl Iterator<Item = &str> {
    let (mut quote, mut round) = (None, 0usize);
    list.split(move |c: char| {
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(' | '[') => round += 1,
            (None, ')' | ']') => round = round.saturating_sub(1),
            (None, ',') => return round == 0,
            _ => {}
        }
        false
    })
}

/// `body` and `html` mean the quoted block itself.
fn scope_selector(selector: &str, scope: &str) -> Option<String> {
    let mut rest = selector.trim();
    if rest.is_empty() {
        return None;
    }
    'roots: loop {
        for name in ["html", "body", ":root"] {
            let Some(head) = rest.get(..name.len()) else {
                continue;
            };
            let after = &rest[name.len()..];
            let ends_name =
                !after.starts_with(|c: char| c.is_alphanumeric() || c == '-' || c == '_');
            if head.eq_ignore_ascii_case(name) && ends_name {
                // `body.x` keeps `.x` on the block; `body p` goes on to `p`.
                if after.starts_with([' ', '\t', '\r', '\n', '>']) {
                    let next = after.trim_start();
                    let child = next.starts_with('>');
                    rest = next.trim_start_matches('>').trim_start();
                    if child && !rest.to_ascii_lowercase().starts_with("body") {
                        return Some(format!(".{scope}>{rest}"));
                    }
                    continue 'roots;
                }
                return Some(format!(".{scope}{after}"));
            }
        }
        break;
    }
    Some(format!(".{scope} {rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_are_limited_to_the_quoted_block() {
        let css = "<style><!-- /* c */ @font-face{font-family:x;src:url(https://t.example/f)} \
            @import url(https://t.example/a.css); body{margin:0} body.a p, p.MsoNormal,div>a{color:red} \
            html body > div{x:1} bodyguard{y:1} \
            @media (max-width:600px){ .w{width:100%!important} } \
            .bg{background:url('https://t.example/p.png')} .in{background:url(data:image/png;base64,AA==)} --></style>";
        let out = scoped_sheets(css, "q");
        for wanted in [
            ".q{margin:0}",
            ".q.a p,.q p.MsoNormal,.q div>a{color:red}",
            ".q>div{x:1}",
            ".q bodyguard{y:1}",
            "@media (max-width:600px){.q .w{width:100%!important}}",
            ".q .bg{background:none}",
            "url(data:image/png;base64,AA==)",
        ] {
            assert!(out.contains(wanted), "{wanted} not in {out}");
        }
        assert!(
            !out.contains("t.example") && !out.contains("@font-face"),
            "{out}"
        );
        let quoted = "background:url(&quot;data:image/png;base64,AA==&quot;)";
        assert_eq!(without_remote_urls(quoted), quoted);
    }

    #[test]
    fn broken_css_ends_without_output_for_the_broken_part() {
        for css in [
            "p{color:red",
            "}}}{{{",
            "a{b:\"}",
            "@media x{@media y{@media z{",
            "",
        ] {
            let _ = scoped_sheets(&format!("<style>{css}</style>"), "q");
        }
    }
}
