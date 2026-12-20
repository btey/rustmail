//! WBXML 1.3 as Exchange ActiveSync uses it (MS-ASWBXML): a typed tree, an
//! encoder and a bounded decoder.
//!
//! ActiveSync uses a small part of WBXML: the fixed header (`03 01 6A 00`:
//! version 1.3, unknown public identifier, UTF-8, no string table), code
//! page switches, tags with or without content, inline strings and opaque
//! data. Attributes, entities, processing instructions, literal tags and
//! extension tokens never occur; the decoder refuses them. A string table is
//! accepted (and looked up for `STR_T`) so that a server that sends one is
//! not rejected, but it is bounded.
//!
//! The decoder never panics and never allocates more than its [`Limits`]
//! allow, whatever the input.

use super::codepages;
use crate::error::{CoreError, Result};

const SWITCH_PAGE: u8 = 0x00;
const END: u8 = 0x01;
const STR_I: u8 = 0x03;
const STR_T: u8 = 0x83;
const OPAQUE: u8 = 0xC3;
const HAS_CONTENT: u8 = 0x40;
const HAS_ATTRIBUTES: u8 = 0x80;

/// What a server answer may cost us before it is refused.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_depth: usize,
    pub max_nodes: usize,
    /// Longest inline string or string-table entry, in bytes.
    pub max_text: usize,
    /// Longest opaque block (a MIME message or an attachment), in bytes.
    pub max_opaque: usize,
    pub max_string_table: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: 48,
            max_nodes: 500_000,
            max_text: 16 * 1024 * 1024,
            max_opaque: 64 * 1024 * 1024,
            max_string_table: 64 * 1024,
        }
    }
}

/// The content of an element.
#[derive(Clone, PartialEq, Eq, Default)]
pub enum Value {
    #[default]
    None,
    Text(String),
    Opaque(Vec<u8>),
}

impl std::fmt::Debug for Value {
    /// Sizes only: values can be mail text or a password.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Text(text) => write!(f, "Text({} chars)", text.chars().count()),
            Self::Opaque(bytes) => write!(f, "Opaque({} bytes)", bytes.len()),
        }
    }
}

/// The tree of `node` as indented text for a person looking for a protocol
/// problem: names, and values of up to 40 characters (longer text and opaque
/// data are shown by size only, since they can be mail).
pub fn outline(node: &Node) -> String {
    fn walk(node: &Node, depth: usize, out: &mut String) {
        let name = node.name().map_or_else(
            || format!("?{}:{}", node.page, node.tag),
            |(page, tag)| format!("{page}:{tag}"),
        );
        let value = match &node.value {
            Value::None => String::new(),
            Value::Text(text) if text.chars().count() <= 40 => format!(" = {text:?}"),
            Value::Text(text) => format!(" = ({} chars)", text.chars().count()),
            Value::Opaque(bytes) => format!(" = ({} bytes)", bytes.len()),
        };
        out.push_str(&format!("{}{name}{value}\n", "  ".repeat(depth)));
        for child in &node.children {
            walk(child, depth + 1, out);
        }
    }
    let mut out = String::new();
    walk(node, 0, &mut out);
    out
}

/// One element: its code page and tag token, an optional text or opaque value
/// and its children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub page: u8,
    pub tag: u8,
    pub value: Value,
    pub children: Vec<Node>,
}

impl Node {
    /// An empty element named `namespace:name` (for example
    /// `Node::el("FolderHierarchy", "FolderSync")`). The names are fixed
    /// literals in the callers; an unknown name is a programming error that
    /// the tests of the caller catch, so it panics here. Data from the wire
    /// never goes through this function.
    pub fn el(namespace: &str, name: &str) -> Self {
        let (page, tag) = codepages::tag_token(namespace, name)
            .unwrap_or_else(|| panic!("unknown ActiveSync tag {namespace}:{name}"));
        Self {
            page,
            tag,
            value: Value::None,
            children: Vec::new(),
        }
    }

    /// An element with a text value.
    pub fn text(namespace: &str, name: &str, text: impl Into<String>) -> Self {
        let mut node = Self::el(namespace, name);
        node.value = Value::Text(text.into());
        node
    }

    /// An element with an opaque value (a MIME message, a picture).
    pub fn opaque(namespace: &str, name: &str, bytes: Vec<u8>) -> Self {
        let mut node = Self::el(namespace, name);
        node.value = Value::Opaque(bytes);
        node
    }

    /// This element with `child` added.
    pub fn with(mut self, child: Node) -> Self {
        self.children.push(child);
        self
    }

    /// Add a child in place.
    pub fn push(&mut self, child: Node) {
        self.children.push(child);
    }

    /// The `namespace:name` of this element, when the tables know it.
    pub fn name(&self) -> Option<(&'static str, &'static str)> {
        codepages::tag_name(self.page, self.tag)
    }

    /// Is this element `namespace:name`?
    pub fn is(&self, namespace: &str, name: &str) -> bool {
        codepages::tag_token(namespace, name) == Some((self.page, self.tag))
    }

    /// The first child `namespace:name`.
    pub fn child(&self, namespace: &str, name: &str) -> Option<&Node> {
        let key = codepages::tag_token(namespace, name)?;
        self.children
            .iter()
            .find(|child| (child.page, child.tag) == key)
    }

    /// The first child `namespace:name`, to change or take from.
    pub fn child_mut(&mut self, namespace: &str, name: &str) -> Option<&mut Node> {
        let key = codepages::tag_token(namespace, name)?;
        self.children
            .iter_mut()
            .find(|child| (child.page, child.tag) == key)
    }

    /// Move the value out as bytes, leaving no value behind. A mail body can
    /// be megabytes; taking it avoids a second copy next to the parsed tree.
    pub fn take_bytes(&mut self) -> Vec<u8> {
        match std::mem::take(&mut self.value) {
            Value::Text(text) => text.into_bytes(),
            Value::Opaque(bytes) => bytes,
            Value::None => Vec::new(),
        }
    }

    /// Every child `namespace:name`, in order.
    pub fn children_named<'a>(
        &'a self,
        namespace: &str,
        name: &str,
    ) -> impl Iterator<Item = &'a Node> + 'a {
        let key = codepages::tag_token(namespace, name);
        self.children
            .iter()
            .filter(move |child| key == Some((child.page, child.tag)))
    }

    /// The text value, when there is one.
    pub fn text_value(&self) -> Option<&str> {
        match &self.value {
            Value::Text(text) => Some(text),
            _ => None,
        }
    }

    /// The opaque value, when there is one.
    pub fn opaque_value(&self) -> Option<&[u8]> {
        match &self.value {
            Value::Opaque(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// The text of the first child `namespace:name`.
    pub fn child_text(&self, namespace: &str, name: &str) -> Option<&str> {
        self.child(namespace, name)?.text_value()
    }

    /// Number of elements in this subtree, itself included.
    pub fn count(&self) -> usize {
        1 + self.children.iter().map(Node::count).sum::<usize>()
    }
}

fn bad(message: &str) -> CoreError {
    CoreError::Network(format!("ActiveSync answer is not valid WBXML: {message}"))
}

// ---------------------------------------------------------------- encoding

/// Encode `root` as a complete WBXML document.
pub fn encode(root: &Node) -> Result<Vec<u8>> {
    let mut out = vec![0x03, 0x01, 0x6A, 0x00];
    let mut page = 0u8;
    encode_node(root, &mut page, &mut out, 0)?;
    Ok(out)
}

fn write_mb_u_int32(out: &mut Vec<u8>, mut value: u32) {
    let mut bytes = [0u8; 5];
    let mut count = 0;
    loop {
        bytes[count] = (value & 0x7F) as u8;
        value >>= 7;
        count += 1;
        if value == 0 {
            break;
        }
    }
    for index in (0..count).rev() {
        let mut byte = bytes[index];
        if index != 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
}

fn encode_node(node: &Node, page: &mut u8, out: &mut Vec<u8>, depth: usize) -> Result<()> {
    if depth > Limits::default().max_depth {
        return Err(CoreError::Other(
            "ActiveSync request is nested too deeply".into(),
        ));
    }
    if node.tag < 0x05 || node.tag > 0x3F {
        return Err(CoreError::Other(
            "ActiveSync request has an invalid tag".into(),
        ));
    }
    if node.page != *page {
        out.push(SWITCH_PAGE);
        out.push(node.page);
        *page = node.page;
    }
    let has_content = !matches!(node.value, Value::None) || !node.children.is_empty();
    out.push(if has_content {
        node.tag | HAS_CONTENT
    } else {
        node.tag
    });
    if !has_content {
        return Ok(());
    }
    match &node.value {
        Value::None => {}
        Value::Text(text) => {
            if text.contains('\0') {
                return Err(CoreError::Other(
                    "ActiveSync request text contains a NUL character".into(),
                ));
            }
            out.push(STR_I);
            out.extend_from_slice(text.as_bytes());
            out.push(0);
        }
        Value::Opaque(bytes) => {
            let length = u32::try_from(bytes.len())
                .map_err(|_| CoreError::Other("ActiveSync request block is too large".into()))?;
            out.push(OPAQUE);
            write_mb_u_int32(out, length);
            out.extend_from_slice(bytes);
        }
    }
    for child in &node.children {
        encode_node(child, page, out, depth + 1)?;
    }
    out.push(END);
    Ok(())
}

// ---------------------------------------------------------------- decoding

/// Decode a WBXML document with the default [`Limits`].
pub fn decode(bytes: &[u8]) -> Result<Node> {
    decode_with(bytes, &Limits::default())
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    limits: &'a Limits,
    table: &'a [u8],
    nodes: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8> {
        let byte = *self
            .bytes
            .get(self.at)
            .ok_or_else(|| bad("ends too early"))?;
        self.at += 1;
        Ok(byte)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn mb_u_int32(&mut self) -> Result<u32> {
        let mut value: u32 = 0;
        for _ in 0..5 {
            let byte = self.byte()?;
            value = value
                .checked_mul(128)
                .and_then(|shifted| shifted.checked_add(u32::from(byte & 0x7F)))
                .ok_or_else(|| bad("a length is out of range"))?;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(bad("a length is too long"))
    }

    fn inline_string(&mut self) -> Result<String> {
        let rest = &self.bytes[self.at..];
        let end = rest
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| bad("a string is not terminated"))?;
        if end > self.limits.max_text {
            return Err(bad("a string is too long"));
        }
        let text = std::str::from_utf8(&rest[..end]).map_err(|_| bad("a string is not UTF-8"))?;
        self.at += end + 1;
        Ok(text.to_owned())
    }

    fn table_string(&mut self) -> Result<String> {
        let offset = self.mb_u_int32()? as usize;
        let rest = self
            .table
            .get(offset..)
            .ok_or_else(|| bad("a string-table offset is out of range"))?;
        let end = rest
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| bad("a string-table entry is not terminated"))?;
        std::str::from_utf8(&rest[..end])
            .map(str::to_owned)
            .map_err(|_| bad("a string-table entry is not UTF-8"))
    }

    fn opaque(&mut self) -> Result<Vec<u8>> {
        let length = self.mb_u_int32()? as usize;
        if length > self.limits.max_opaque {
            return Err(bad("an opaque block is too large"));
        }
        let end = self
            .at
            .checked_add(length)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| bad("an opaque block is cut off"))?;
        let data = self.bytes[self.at..end].to_vec();
        self.at = end;
        Ok(data)
    }

    /// Follow page switches; `page` is the page in force afterwards.
    fn switch_pages(&mut self, page: &mut u8) -> Result<()> {
        while self.peek() == Some(SWITCH_PAGE) {
            self.at += 1;
            *page = self.byte()?;
        }
        Ok(())
    }

    fn element(&mut self, page: &mut u8, depth: usize) -> Result<Node> {
        if depth > self.limits.max_depth {
            return Err(bad("elements are nested too deeply"));
        }
        self.switch_pages(page)?;
        let byte = self.byte()?;
        if matches!(byte, END | STR_I | STR_T | OPAQUE) || byte & 0x3F < 0x05 {
            return Err(bad("an element was expected"));
        }
        if byte & HAS_ATTRIBUTES != 0 {
            return Err(bad("attributes are not used by ActiveSync"));
        }
        self.nodes += 1;
        if self.nodes > self.limits.max_nodes {
            return Err(bad("too many elements"));
        }
        let mut node = Node {
            page: *page,
            tag: byte & 0x3F,
            value: Value::None,
            children: Vec::new(),
        };
        if byte & HAS_CONTENT == 0 {
            return Ok(node);
        }
        loop {
            self.switch_pages(page)?;
            match self.peek().ok_or_else(|| bad("ends too early"))? {
                END => {
                    self.at += 1;
                    return Ok(node);
                }
                STR_I | STR_T => {
                    let text = if self.byte()? == STR_I {
                        self.inline_string()?
                    } else {
                        self.table_string()?
                    };
                    match &mut node.value {
                        Value::Text(existing) => {
                            if existing.len() + text.len() > self.limits.max_text {
                                return Err(bad("a string is too long"));
                            }
                            existing.push_str(&text);
                        }
                        Value::None => node.value = Value::Text(text),
                        Value::Opaque(_) => return Err(bad("text after opaque data")),
                    }
                }
                OPAQUE => {
                    self.at += 1;
                    let data = self.opaque()?;
                    if !matches!(node.value, Value::None) {
                        return Err(bad("two values in one element"));
                    }
                    node.value = Value::Opaque(data);
                }
                _ => {
                    let child = self.element(page, depth + 1)?;
                    node.children.push(child);
                }
            }
        }
    }
}

/// Decode a WBXML document under `limits`.
pub fn decode_with(bytes: &[u8], limits: &Limits) -> Result<Node> {
    let mut reader = Reader {
        bytes,
        at: 0,
        limits,
        table: &[],
        nodes: 0,
    };
    let version = reader.byte()?;
    if version > 0x03 {
        return Err(bad("unknown WBXML version"));
    }
    let _public_id = reader.mb_u_int32()?;
    let charset = reader.mb_u_int32()?;
    if charset != 0x6A {
        return Err(bad("the character set is not UTF-8"));
    }
    let table_length = reader.mb_u_int32()? as usize;
    if table_length > limits.max_string_table {
        return Err(bad("the string table is too large"));
    }
    let table_end = reader
        .at
        .checked_add(table_length)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| bad("the string table is cut off"))?;
    reader.table = &bytes[reader.at..table_end];
    reader.at = table_end;
    let mut page = 0u8;
    let root = reader.element(&mut page, 0)?;
    if reader.at != bytes.len() {
        return Err(bad("data follows the document"));
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder_sync_request() -> Node {
        Node::el("FolderHierarchy", "FolderSync").with(Node::text(
            "FolderHierarchy",
            "SyncKey",
            "0",
        ))
    }

    #[test]
    fn a_folder_sync_request_is_the_documented_bytes() {
        // MS-ASCMD FolderSync request: header, switch to page 7, FolderSync
        // (0x16 + content flag), SyncKey (0x12 + content flag), "0", END, END.
        let bytes = [
            0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x56, 0x52, 0x03, b'0', 0x00, 0x01, 0x01,
        ];
        assert_eq!(encode(&folder_sync_request()).unwrap(), bytes);
        assert_eq!(decode(&bytes).unwrap(), folder_sync_request());
    }

    #[test]
    fn a_provision_request_round_trips_with_a_long_string() {
        let request = Node::el("Provision", "Provision").with(
            Node::el("Provision", "Policies").with(Node::el("Provision", "Policy").with(
                Node::text("Provision", "PolicyType", "MS-EAS-Provisioning-WBXML"),
            )),
        );
        let bytes = encode(&request).unwrap();
        assert_eq!(&bytes[..6], &[0x03, 0x01, 0x6A, 0x00, 0x00, 0x0E]);
        assert_eq!(&bytes[6..10], &[0x45, 0x46, 0x47, 0x48]);
        assert_eq!(decode(&bytes).unwrap(), request);
    }

    #[test]
    fn empty_elements_have_no_content_flag_and_pages_switch_only_on_change() {
        let sync = Node::el("AirSync", "Sync").with(
            Node::el("AirSync", "Collections").with(
                Node::el("AirSync", "Collection")
                    .with(Node::text("AirSync", "SyncKey", "0"))
                    .with(Node::text("AirSync", "CollectionId", "5"))
                    .with(Node::el("AirSync", "GetChanges"))
                    .with(Node::el("AirSync", "Options").with(
                        Node::el("AirSyncBase", "BodyPreference").with(Node::text(
                            "AirSyncBase",
                            "Type",
                            "4",
                        )),
                    )),
            ),
        );
        let bytes = encode(&sync).unwrap();
        // The document starts on page 0, so no switch is needed first; the
        // empty GetChanges (0x13) is written without the content flag; there
        // is one switch into AirSyncBase (page 17).
        assert_eq!(bytes[4], 0x45);
        assert!(bytes.windows(2).any(|pair| pair == [0x13, 0x57]));
        assert_eq!(
            bytes
                .windows(2)
                .filter(|pair| *pair == [0x00, 0x11])
                .count(),
            1
        );
        assert_eq!(decode(&bytes).unwrap(), sync);
    }

    #[test]
    fn opaque_data_and_long_lengths_round_trip() {
        let payload: Vec<u8> = (0..70_000u32).map(|n| (n % 251) as u8).collect();
        let node = Node::el("ItemOperations", "Fetch").with(Node::opaque(
            "ItemOperations",
            "Data",
            payload.clone(),
        ));
        let back = decode(&encode(&node).unwrap()).unwrap();
        assert_eq!(
            back.child("ItemOperations", "Data").unwrap().opaque_value(),
            Some(payload.as_slice())
        );
        let mut out = Vec::new();
        for value in [0, 127, 128, 70_000] {
            write_mb_u_int32(&mut out, value);
        }
        assert_eq!(out, [0x00, 0x7F, 0x81, 0x00, 0x84, 0xA2, 0x70]);
    }

    #[test]
    fn unicode_text_and_the_string_table_are_read() {
        let node = Node::text("FolderHierarchy", "DisplayName", "Entrée – 受信箱");
        assert_eq!(decode(&encode(&node).unwrap()).unwrap(), node);
        // The text sits in a string table: "Inbox\0" (6 bytes).
        let bytes = [
            0x03, 0x01, 0x6A, 0x06, b'I', b'n', b'b', b'o', b'x', 0x00, 0x00, 0x07, 0x47, 0x83,
            0x00, 0x01,
        ];
        let node = decode(&bytes).unwrap();
        assert_eq!(node.text_value(), Some("Inbox"));
        assert!(node.is("FolderHierarchy", "DisplayName"));
    }

    #[test]
    fn unknown_tokens_are_kept_by_number_and_skipped_by_name() {
        // Page 7 token 0x3E is not in the tables.
        let bytes = [
            0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x56, 0x7E, 0x03, b'x', 0x00, 0x01, 0x01,
        ];
        let node = decode(&bytes).unwrap();
        assert_eq!(node.children.len(), 1);
        assert_eq!(node.children[0].name(), None);
        assert!(node.child("FolderHierarchy", "SyncKey").is_none());
    }

    #[test]
    fn things_activesync_never_uses_are_refused_not_guessed() {
        for tail in [
            &[0x00u8, 0x07, 0xD6][..],           // attributes
            &[0x00, 0x07, 0x44][..],             // LITERAL_C
            &[0x00, 0x07, 0x56, 0x02, 0x01][..], // entity
            &[0x00, 0x07, 0x56, 0x43, 0x01][..], // processing instruction
            &[0x00, 0x07, 0x56, 0x40, 0x01][..], // extension token
        ] {
            let mut bytes = vec![0x03, 0x01, 0x6A, 0x00];
            bytes.extend_from_slice(tail);
            assert!(decode(&bytes).is_err(), "{tail:02x?}");
        }
        // Another character set, and data after the document.
        assert!(decode(&[0x03, 0x01, 0x04, 0x00, 0x05]).is_err());
        assert!(decode(&[0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x16, 0x00]).is_err());
    }

    #[test]
    fn truncated_deep_and_huge_input_fails_cleanly() {
        let full = encode(&folder_sync_request()).unwrap();
        for cut in 0..full.len() {
            assert!(decode(&full[..cut]).is_err(), "cut at {cut}");
        }
        // Nesting beyond the limit.
        let mut deep = vec![0x03, 0x01, 0x6A, 0x00, 0x00, 0x07];
        deep.extend(std::iter::repeat_n(0x56u8, 200));
        deep.extend(std::iter::repeat_n(0x01u8, 200));
        assert!(decode(&deep).is_err());
        // Too many elements.
        let limits = Limits {
            max_nodes: 10,
            ..Limits::default()
        };
        let mut many = vec![0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x56];
        many.extend(std::iter::repeat_n(0x0Cu8, 50));
        many.push(0x01);
        assert!(decode_with(&many, &limits).is_err());
        // An opaque length that claims far more than the data holds.
        let lie = [
            0x03, 0x01, 0x6A, 0x00, 0x00, 0x14, 0x4C, 0xC3, 0xFF, 0xFF, 0xFF, 0x7F, 0x01,
        ];
        assert!(decode(&lie).is_err());
        let small = Limits {
            max_opaque: 4,
            ..Limits::default()
        };
        let five = [
            0x03, 0x01, 0x6A, 0x00, 0x00, 0x14, 0x4C, 0xC3, 0x05, 1, 2, 3, 4, 5, 0x01,
        ];
        assert!(decode_with(&five, &small).is_err());
        // An unterminated string, and a length of six bytes.
        assert!(decode(&[0x03, 0x01, 0x6A, 0x00, 0x00, 0x07, 0x56, 0x03, b'a']).is_err());
        assert!(decode(&[0x03, 0x01, 0x6A, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80]).is_err());
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        // A cheap deterministic fuzz: pseudo-random bodies after a valid header.
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..2000 {
            let mut bytes = vec![0x03, 0x01, 0x6A, 0x00];
            for _ in 0..40 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                bytes.push((state & 0xFF) as u8);
            }
            let _ = decode(&bytes);
        }
    }

    #[test]
    fn text_with_a_nul_and_a_bad_tag_are_not_encoded() {
        assert!(encode(&Node::text("AirSync", "SyncKey", "a\0b")).is_err());
        let mut node = Node::el("AirSync", "Sync");
        node.tag = 0x02;
        assert!(encode(&node).is_err());
    }
}
