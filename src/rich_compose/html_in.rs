//! Reading the HTML the composer writes (`body_html`) back into a document, so
//! a draft opens with its formatting. It understands exactly what the writer
//! produces and nothing else: any tag, attribute or entity it does not know
//! makes it give up, and the caller opens the draft's plain text instead.

use super::*;

#[derive(Debug)]
enum Token {
    Open { name: String, attrs: Vec<(String, String)> },
    Close(String),
    Text(String),
}

fn decode_entities(text: &str) -> Option<String> {
    if !text.contains('&') {
        return Some(text.to_owned());
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.find(';')?;
        out.push_str(match &rest[..=end] {
            "&amp;" => "&",
            "&lt;" => "<",
            "&gt;" => ">",
            "&quot;" => "\"",
            "&#39;" => "'",
            "&nbsp;" => " ",
            "&emsp;" => "\t",
            _ => return None,
        });
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

fn tokenize(html: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut rest = html;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('<') {
            let end = tag_end(after)?;
            let inner = &after[..end];
            rest = &after[end + 1..];
            if let Some(name) = inner.strip_prefix('/') {
                tokens.push(Token::Close(name.trim().to_ascii_lowercase()));
                continue;
            }
            let inner = inner.strip_suffix('/').unwrap_or(inner);
            let name_len = inner
                .find(|c: char| c.is_whitespace())
                .unwrap_or(inner.len());
            let name = inner[..name_len].to_ascii_lowercase();
            let mut attrs = Vec::new();
            let mut attr_text = inner[name_len..].trim_start();
            while !attr_text.is_empty() {
                let eq = attr_text.find("=\"")?;
                let key = attr_text[..eq].trim().to_ascii_lowercase();
                let value_start = eq + 2;
                let value_end = attr_text[value_start..].find('"')? + value_start;
                attrs.push((key, decode_entities(&attr_text[value_start..value_end])?));
                attr_text = attr_text[value_end + 1..].trim_start();
            }
            tokens.push(Token::Open { name, attrs });
        } else {
            let end = rest.find('<').unwrap_or(rest.len());
            tokens.push(Token::Text(decode_entities(&rest[..end])?));
            rest = &rest[end..];
        }
    }
    Some(tokens)
}

/// The index of the `>` that ends a tag, leaving quoted values alone.
fn tag_end(after_open: &str) -> Option<usize> {
    let mut quoted = false;
    for (index, byte) in after_open.bytes().enumerate() {
        match byte {
            b'"' => quoted = !quoted,
            b'>' if !quoted => return Some(index),
            _ => {}
        }
    }
    None
}

struct Piece {
    text: String,
    style: CharacterStyle,
}

enum Inline {
    Pieces(Vec<Piece>),
    /// `<br>` alone: an empty line.
    Empty,
}

struct Reader {
    tokens: Vec<Token>,
    at: usize,
    lines: Vec<Vec<Piece>>,
    images: usize,
}

impl Reader {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn take(&mut self) -> Option<Token> {
        let token = self.tokens.get_mut(self.at).map(|t| std::mem::replace(t, Token::Text(String::new())))?;
        self.at += 1;
        Some(token)
    }

    fn expect_close(&mut self, name: &str) -> Option<()> {
        match self.take()? {
            Token::Close(found) if found == name => Some(()),
            _ => None,
        }
    }

    fn blocks(&mut self) -> Option<()> {
        while let Some(token) = self.peek() {
            let Token::Open { name, attrs } = token else {
                return None;
            };
            match name.as_str() {
                "div" => {
                    let mark = match attrs.as_slice() {
                        [] => None,
                        [(key, value)] if key == "style" && value == "text-align:center" => {
                            Some(CENTER_MARK)
                        }
                        [(key, value)] if key == "style" && value == "text-align:right" => {
                            Some(RIGHT_MARK)
                        }
                        _ => return None,
                    };
                    self.at += 1;
                    let inline = self.inline(&["div"], false)?;
                    self.expect_close("div")?;
                    let mut line = Vec::new();
                    if let Some(mark) = mark {
                        line.push(Piece {
                            text: mark.to_string(),
                            style: CharacterStyle::default(),
                        });
                    }
                    if let Inline::Pieces(pieces) = inline {
                        line.extend(pieces);
                    }
                    self.lines.push(line);
                }
                "blockquote" => {
                    if !attrs.is_empty() {
                        return None;
                    }
                    self.at += 1;
                    let inline = self.inline(&["blockquote"], false)?;
                    self.expect_close("blockquote")?;
                    let mut line = vec![Piece {
                        text: "│ ".into(),
                        style: CharacterStyle::default(),
                    }];
                    if let Inline::Pieces(pieces) = inline {
                        line.extend(pieces);
                    }
                    self.lines.push(line);
                }
                "ul" | "ol" => self.list(0)?,
                _ => return None,
            }
        }
        Some(())
    }

    fn list(&mut self, depth: usize) -> Option<()> {
        let Token::Open { name, attrs } = self.take()? else {
            return None;
        };
        if !attrs.is_empty() || !matches!(name.as_str(), "ul" | "ol") || depth * INDENT_STEP > MAX_INDENT {
            return None;
        }
        let ordered = name == "ol";
        let mut number = 0usize;
        loop {
            match self.take()? {
                Token::Close(found) if found == name => return Some(()),
                Token::Open { name: item, attrs } if item == "li" && attrs.is_empty() => {
                    number += 1;
                    let marker = if ordered {
                        format!("{number}. ")
                    } else {
                        "• ".to_owned()
                    };
                    let mut line = vec![Piece {
                        text: format!("{}{marker}", " ".repeat(depth * INDENT_STEP)),
                        style: CharacterStyle::default(),
                    }];
                    if let Inline::Pieces(pieces) = self.inline(&["li"], true)? {
                        line.extend(pieces);
                    }
                    self.lines.push(line);
                    if matches!(self.peek(), Some(Token::Open { name, .. }) if name == "ul" || name == "ol") {
                        self.list(depth + 1)?;
                    }
                    self.expect_close("li")?;
                }
                _ => return None,
            }
        }
    }

    /// Inline content up to (not including) the closing tag in `until`, or the
    /// start of a list when `stop_at_list`.
    fn inline(&mut self, until: &[&str], stop_at_list: bool) -> Option<Inline> {
        let mut pieces: Vec<Piece> = Vec::new();
        let mut style = CharacterStyle::default();
        let mut stack: Vec<(String, CharacterStyle)> = Vec::new();
        let mut only_break = false;
        loop {
            match self.peek()? {
                Token::Close(name) if stack.is_empty() && until.contains(&name.as_str()) => break,
                Token::Open { name, .. } if stop_at_list && stack.is_empty() && matches!(name.as_str(), "ul" | "ol") => break,
                _ => {}
            }
            match self.take()? {
                Token::Text(text) => {
                    if !text.is_empty() {
                        only_break = false;
                        pieces.push(Piece { text, style: style.clone() });
                    }
                }
                Token::Close(name) => {
                    let (open, previous) = stack.pop()?;
                    if open != name {
                        return None;
                    }
                    style = previous;
                }
                Token::Open { name, attrs } => match name.as_str() {
                    "br" => {
                        if !pieces.is_empty() || !attrs.is_empty() {
                            return None;
                        }
                        only_break = true;
                    }
                    "img" => {
                        let piece = self.image_piece(&attrs)?;
                        only_break = false;
                        pieces.push(piece);
                    }
                    tag => {
                        let previous = style.clone();
                        match tag {
                            "strong" => style.marks |= BOLD,
                            "em" => style.marks |= ITALIC,
                            "s" => style.marks |= STRIKE,
                            "u" => style.marks |= UNDERLINE,
                            "code" => style.marks |= CODE,
                            "a" => {
                                let [(key, href)] = attrs.as_slice() else {
                                    return None;
                                };
                                if key != "href" {
                                    return None;
                                }
                                style.link = Some(Arc::from(href.as_str()));
                                style.link_is_auto = false;
                            }
                            "span" => {
                                let [(key, css)] = attrs.as_slice() else {
                                    return None;
                                };
                                if key != "style" {
                                    return None;
                                }
                                apply_css(css, &mut style)?;
                            }
                            _ => return None,
                        }
                        if !matches!(tag, "a" | "span") && !attrs.is_empty() {
                            return None;
                        }
                        stack.push((tag.to_owned(), previous));
                    }
                },
            }
        }
        if !stack.is_empty() {
            return None;
        }
        Some(if only_break && pieces.is_empty() {
            Inline::Empty
        } else {
            Inline::Pieces(pieces)
        })
    }

    fn image_piece(&mut self, attrs: &[(String, String)]) -> Option<Piece> {
        use base64::Engine;
        let [(src_key, src), (alt_key, alt)] = attrs else {
            return None;
        };
        if src_key != "src" || alt_key != "alt" {
            return None;
        }
        let rest = src.strip_prefix("data:")?;
        let (mime, data) = rest.split_once(";base64,")?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(data).ok()?;
        let sniffed = sniff_image(&bytes)?;
        self.images += 1;
        if sniffed != mime || bytes.len() > MAX_INLINE_IMAGE_BYTES || self.images > MAX_INLINE_IMAGES {
            return None;
        }
        // A picture with no name (a signature's) is called "picture".
        let alt = if alt.is_empty() { "picture" } else { alt.as_str() };
        let label = format!("[image: {alt}]");
        Some(Piece {
            text: label.clone(),
            style: CharacterStyle {
                image: Some(Arc::new(InlineImage {
                    id: NEXT_IMAGE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                    name: alt.to_owned(),
                    mime: sniffed,
                    bytes,
                    label,
                })),
                ..Default::default()
            },
        })
    }
}

/// The colour, size and font a `<span style>` of the writer carries.
fn apply_css(css: &str, style: &mut CharacterStyle) -> Option<()> {
    for declaration in css.split(';').filter(|d| !d.is_empty()) {
        let (key, value) = declaration.split_once(':')?;
        match key {
            "color" => {
                let found = PALETTE.iter().position(|&(r, g, b)| {
                    value.eq_ignore_ascii_case(&format!("#{r:02x}{g:02x}{b:02x}"))
                })?;
                style.color = u8::try_from(found + 1).ok()?;
            }
            "font-size" => {
                let found = SIZE_CSS.iter().position(|css| !css.is_empty() && *css == value)?;
                style.size = u8::try_from(found).ok()?;
            }
            "font-family" => {
                let found = if value == "'Courier New',Courier,monospace" {
                    // Drafts written before the bundled monospace font.
                    2
                } else {
                    FAMILY_CSS.iter().position(|css| !css.is_empty() && *css == value)?
                };
                style.family = u8::try_from(found).ok()?;
            }
            _ => return None,
        }
    }
    Some(())
}

impl RichComposeDocument {
    /// Replace the document with what `html` (as `body_html` writes it)
    /// describes. `None`, with the document untouched, when `html` is anything
    /// else.
    pub(crate) fn load_html(&mut self, html: &str) -> Option<ComposeSelection> {
        // The font block the message went out in is not part of the text.
        let html = html
            .strip_prefix(TYPED_OPEN)
            .and_then(|inner| inner.strip_suffix("</div>"))
            .unwrap_or(html);
        let mut reader = Reader {
            tokens: tokenize(html)?,
            at: 0,
            lines: Vec::new(),
            images: 0,
        };
        reader.blocks()?;
        if reader.lines.is_empty() {
            return None;
        }
        let mut text = String::new();
        let mut styles: Vec<ComposeStyleRun> = Vec::new();
        let mut push = |piece_text: &str, style: CharacterStyle| {
            if piece_text.is_empty() {
                return;
            }
            let start = text.len();
            text.push_str(piece_text);
            match styles.last_mut() {
                Some(last) if last.style == style => last.range.end = text.len(),
                _ => styles.push(ComposeStyleRun {
                    range: start..text.len(),
                    style,
                }),
            }
        };
        for (index, line) in reader.lines.iter().enumerate() {
            if index > 0 {
                push("\n", CharacterStyle::default());
            }
            for piece in line {
                push(&piece.text, piece.style.clone());
            }
        }
        self.reset();
        self.text = text;
        self.styles = styles;
        self.bump_revision();
        let end = to_i32(self.text.len());
        Some(self.update_selection(end, end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(document: &RichComposeDocument) -> String {
        document.body_html().unwrap()
    }

    #[test]
    fn legacy_monospace_drafts_reopen_with_the_bundled_font() {
        let mut document = RichComposeDocument::default();
        document.load_html(
            "<div><span style=\"font-family:'Courier New',Courier,monospace;\">fixed text</span></div>",
        ).expect("legacy draft opens");
        assert_eq!(document.text(), "fixed text");
        assert!(written(&document).contains("font-family:'JetBrains Mono NL',monospace;"));
    }

    #[test]
    fn what_the_editor_writes_opens_again_the_same() {
        let mut original = RichComposeDocument::default();
        let text = "Hello world & <you>\\n\\n• one\\n    • nested\\n• two\\n1. first\\n2. second\\n│ quoted\\nlast line";
        let text = text.replace("\\n", "\n");
        original.synchronize(&text, 0, 0);
        original.format("bold", &text, 0, 5);
        original.format("italic", &text, 3, 11);
        original.format("color:4", &text, 6, 11);
        original.format("size:2", &text, 12, 15);
        original.format("family:2", &text, 12, 15);
        original.format("underline", &text, 0, 5);
        original.format("strike", &text, 16, 20);
        original.format("code", &text, 21, 24);
        let html = written(&original);
        assert!(html.contains("<ul>") && html.contains("<ol>") && html.contains("<blockquote>"), "{html}");

        let mut reopened = RichComposeDocument::default();
        reopened.load_html(&html).expect("the writer's own html opens");
        assert_eq!(reopened.text(), original.text());
        assert_eq!(written(&reopened), html);
    }

    #[test]
    fn links_alignment_pictures_and_empty_lines_survive_the_round_trip() {
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        let mut original = RichComposeDocument::default();
        original.synchronize("see here\n\ncentred\nright\nend", 0, 0);
        let text = original.text().to_owned();
        original.set_link("https://example.org/a?x=1&y=2", &text, 4, 8);
        let text = original.text().to_owned();
        original.format("align:center", &text, 10, 17);
        let text = original.text().to_owned();
        let at = text.find("right").unwrap() as i32;
        original.format("align:right", &text, at, at + 5);
        let end = original.text().len() as i32;
        original.update_selection(end, end);
        original.insert_image("logo.png", png.to_vec()).unwrap();
        let html = written(&original);
        assert!(html.contains("<br>") && html.contains("text-align:center") && html.contains("<img "), "{html}");

        let mut reopened = RichComposeDocument::default();
        reopened.load_html(&html).unwrap();
        assert_eq!(reopened.text(), original.text());
        assert_eq!(written(&reopened), html);
        // The plain text of the message is the same with and without the round trip.
        assert_eq!(
            without_alignment_marks(reopened.text()),
            without_alignment_marks(original.text())
        );
    }

    #[test]
    fn anything_the_writer_does_not_make_is_refused_and_leaves_the_document_alone() {
        let mut document = RichComposeDocument::default();
        document.synchronize("keep me", 0, 0);
        for html in [
            "<p>paragraph</p>",
            "<div>a<script>x()</script></div>",
            "<div style=\"color:red\">x</div>",
            "<div><span style=\"color:#123456;\">unknown colour</span></div>",
            "<div><a href=\"x\" onclick=\"y\">x</a></div>",
            "<blockquote type=\"cite\">a reply's quote</blockquote>",
            "<div>&copy;</div>",
            "<div><strong>unclosed</div>",
            "<div><img src=\"https://track.example/p.png\" alt=\"\"></div>",
            "<div><img src=\"data:image/png;base64,bm90IGEgcGljdHVyZQ==\" alt=\"x\"></div>",
            "",
            "plain text, no tags",
        ] {
            assert!(document.load_html(html).is_none(), "{html}");
            assert_eq!(document.text(), "keep me", "{html}");
        }
    }
}
