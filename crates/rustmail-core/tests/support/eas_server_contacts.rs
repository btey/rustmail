//! The contacts part of the fake EAS server: `Sync` of contact folders (key
//! state, windows, deletions, client `Add`/`Change`/`Delete` commands,
//! "key not known"), `Search` in the global address list and
//! `ResolveRecipients`. Everything is in memory; nothing talks to a real
//! server.
//!
//! The shared server calls [`handle`] before its own dispatch; it answers only
//! for contact folders (types 9 and 14), `Search` with store `GAL` and
//! `ResolveRecipients`, and returns `None` for anything else.
//!
//! Sync keys: `0` is the start; the answer to it is the key `i` and no items;
//! `i` returns every item; `s<n>` returns what changed after version `n`;
//! `p<base>.<m>` continues a window after `m` items. A key the server does not
//! know is answered with status 3.

#![allow(dead_code)]

use super::{Reply, State};
use rustmail_core::activesync::wbxml::Node;
use std::collections::HashMap;

/// One contact on the server: its id and its `ApplicationData`.
#[derive(Debug, Clone)]
pub struct Item {
    pub id: String,
    pub data: Node,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Add,
    Change,
    Delete,
}

/// A command a client sent, kept for assertions.
#[derive(Debug, Clone)]
pub struct Received {
    pub kind: String,
    /// The server id (`Change`, `Delete`) or the client id (`Add`).
    pub id: String,
    pub data: Option<Node>,
}

#[derive(Debug, Default)]
pub struct Book {
    pub items: Vec<Item>,
    version: u32,
    changes: Vec<(u32, Kind, String)>,
    next_id: u32,
    /// What clients sent, in order.
    pub received: Vec<Received>,
    /// Answer the next `Sync` with status 3 (key not known).
    pub invalid_key_once: bool,
    /// Refuse the next client `Change` with this status (7 conflict).
    pub refuse_change: Option<String>,
    /// Every request key seen, for assertions.
    pub keys_seen: Vec<String>,
    /// Most items the server hands out per window, whatever the client asks.
    pub max_window: Option<usize>,
}

#[derive(Debug, Default)]
pub struct Contacts {
    pub books: HashMap<String, Book>,
    /// The global address list: (display name, address).
    pub gal: Vec<(String, String)>,
    /// Answer `Search` with this store status (for example `8`).
    pub search_status: Option<String>,
    pub resolve_calls: usize,
}

/// The `ApplicationData` of a contact with a name and one address.
pub fn contact(first: &str, last: &str, email: &str) -> Node {
    Node::el("AirSync", "ApplicationData")
        .with(Node::text("Contacts", "FirstName", first))
        .with(Node::text("Contacts", "LastName", last))
        .with(Node::text("Contacts", "Email1Address", email))
}

/// `data` with one more field (or the same field replaced).
pub fn with_field(mut data: Node, namespace: &str, name: &str, value: &str) -> Node {
    let probe = Node::el(namespace, name);
    data.children
        .retain(|child| !(child.page == probe.page && child.tag == probe.tag));
    data.push(Node::text(namespace, name, value));
    data
}

impl Contacts {
    fn book(&mut self, folder: &str) -> &mut Book {
        self.books.entry(folder.to_owned()).or_default()
    }

    /// A contact appears on the server (the next pull reports an `Add`).
    pub fn add(&mut self, folder: &str, id: &str, data: Node) {
        let book = self.book(folder);
        book.version += 1;
        let version = book.version;
        book.items.push(Item {
            id: id.into(),
            data,
        });
        book.changes.push((version, Kind::Add, id.into()));
    }

    /// A contact changes on the server (the next pull reports a `Change`).
    pub fn change(&mut self, folder: &str, id: &str, data: Node) {
        let book = self.book(folder);
        book.version += 1;
        let version = book.version;
        if let Some(item) = book.items.iter_mut().find(|item| item.id == id) {
            item.data = data;
        }
        book.changes.push((version, Kind::Change, id.into()));
    }

    pub fn delete(&mut self, folder: &str, id: &str) {
        let book = self.book(folder);
        book.version += 1;
        let version = book.version;
        book.items.retain(|item| item.id != id);
        book.changes.push((version, Kind::Delete, id.into()));
    }

    pub fn items(&self, folder: &str) -> Vec<Item> {
        self.books
            .get(folder)
            .map(|book| book.items.clone())
            .unwrap_or_default()
    }

    pub fn received(&self, folder: &str) -> Vec<Received> {
        self.books
            .get(folder)
            .map(|book| book.received.clone())
            .unwrap_or_default()
    }
}

/// Answer a contacts request, or `None` when it is not one.
pub(super) fn handle(state: &mut State, command: &str, document: Option<&Node>) -> Option<Reply> {
    let document = document?;
    match command {
        "Sync" => {
            let collection = document
                .child("AirSync", "Collections")?
                .child("AirSync", "Collection")?;
            let folder = collection.child_text("AirSync", "CollectionId")?.to_owned();
            let is_contacts = state
                .folders
                .iter()
                .any(|known| known.id == folder && matches!(known.kind, 9 | 14));
            is_contacts.then(|| sync(state, &folder, collection))
        }
        "Search" => {
            let store = document.child("Search", "Store")?;
            (store.child_text("Search", "Name") == Some("GAL")).then(|| search(state, store))
        }
        "ResolveRecipients" => Some(resolve(state, document)),
        _ => None,
    }
}

/// The `Sync` of any item folder with the book logic above (the tasks server
/// uses it for task folders).
pub(super) fn sync_folder(state: &mut State, folder: &str, collection: &Node) -> Reply {
    sync(state, folder, collection)
}

fn pending(book: &Book, base: Option<u32>) -> Vec<(Kind, String)> {
    match base {
        // Everything, as adds.
        None => book
            .items
            .iter()
            .map(|item| (Kind::Add, item.id.clone()))
            .collect(),
        Some(version) => {
            let mut out: Vec<(Kind, String)> = Vec::new();
            for (at, kind, id) in &book.changes {
                if *at <= version {
                    continue;
                }
                out.retain(|(_, known)| known != id);
                out.push((*kind, id.clone()));
            }
            out
        }
    }
}

fn parse_key(key: &str) -> Option<(Option<u32>, usize)> {
    if key == "i" {
        return Some((None, 0));
    }
    if let Some(version) = key.strip_prefix('s') {
        return Some((Some(version.parse().ok()?), 0));
    }
    let rest = key.strip_prefix('p')?;
    let (base, done) = rest.split_once('.')?;
    let base = if base == "a" {
        None
    } else {
        Some(base.parse().ok()?)
    };
    Some((base, done.parse().ok()?))
}

fn sync(state: &mut State, folder: &str, collection: &Node) -> Reply {
    let key = collection
        .child_text("AirSync", "SyncKey")
        .unwrap_or("")
        .to_owned();
    let window: usize = collection
        .child_text("AirSync", "WindowSize")
        .and_then(|value| value.parse().ok())
        .unwrap_or(100);
    let book = state.contacts.book(folder);
    book.keys_seen.push(key.clone());
    let mut answer_collection = Node::el("AirSync", "Collection");
    let wrap = |collection: Node| {
        Reply::wbxml(
            &Node::el("AirSync", "Sync").with(Node::el("AirSync", "Collections").with(collection)),
        )
    };
    let failure = |mut collection: Node, status: &str| {
        collection.push(Node::text("AirSync", "Status", status));
        wrap(collection)
    };
    answer_collection.push(Node::text("AirSync", "SyncKey", key.clone()));
    answer_collection.push(Node::text("AirSync", "CollectionId", folder));
    if book.invalid_key_once && key != "0" {
        book.invalid_key_once = false;
        return failure(answer_collection, "3");
    }
    if key == "0" {
        let mut node = Node::el("AirSync", "Collection");
        node.push(Node::text("AirSync", "SyncKey", "i"));
        node.push(Node::text("AirSync", "CollectionId", folder));
        node.push(Node::text("AirSync", "Status", "1"));
        return wrap(node);
    }
    let Some((base, done)) = parse_key(&key) else {
        return failure(answer_collection, "3");
    };

    // Client commands first; their results are answered in `Responses`.
    let mut responses = Node::el("AirSync", "Responses");
    if let Some(commands) = collection.child("AirSync", "Commands") {
        for command in &commands.children {
            if command.is("AirSync", "Add") {
                let client_id = command
                    .child_text("AirSync", "ClientId")
                    .unwrap_or("")
                    .to_owned();
                let data = command.child("AirSync", "ApplicationData").cloned();
                book.received.push(Received {
                    kind: "Add".into(),
                    id: client_id.clone(),
                    data: data.clone(),
                });
                book.next_id += 1;
                let id = format!("c{}", book.next_id);
                book.version += 1;
                let version = book.version;
                book.items.push(Item {
                    id: id.clone(),
                    data: data.unwrap_or_else(|| Node::el("AirSync", "ApplicationData")),
                });
                book.changes.push((version, Kind::Add, id.clone()));
                responses.push(
                    Node::el("AirSync", "Add")
                        .with(Node::text("AirSync", "ClientId", client_id))
                        .with(Node::text("AirSync", "ServerId", id))
                        .with(Node::text("AirSync", "Status", "1")),
                );
            } else if command.is("AirSync", "Change") {
                let id = command
                    .child_text("AirSync", "ServerId")
                    .unwrap_or("")
                    .to_owned();
                let data = command.child("AirSync", "ApplicationData").cloned();
                book.received.push(Received {
                    kind: "Change".into(),
                    id: id.clone(),
                    data: data.clone(),
                });
                let status = if let Some(status) = book.refuse_change.take() {
                    status
                } else if let Some(item) = book.items.iter_mut().find(|item| item.id == id) {
                    // Elements sent replace the stored ones; an empty element
                    // clears the field.
                    if let Some(data) = &data {
                        for field in &data.children {
                            item.data
                                .children
                                .retain(|old| !(old.page == field.page && old.tag == field.tag));
                            let empty = field.value
                                == rustmail_core::activesync::wbxml::Value::None
                                && field.children.is_empty();
                            if !empty {
                                item.data.push(field.clone());
                            }
                        }
                    }
                    book.version += 1;
                    let version = book.version;
                    book.changes.push((version, Kind::Change, id.clone()));
                    "1".to_owned()
                } else {
                    "8".to_owned()
                };
                responses.push(
                    Node::el("AirSync", "Change")
                        .with(Node::text("AirSync", "ServerId", id))
                        .with(Node::text("AirSync", "Status", status)),
                );
            } else if command.is("AirSync", "Delete") {
                let id = command
                    .child_text("AirSync", "ServerId")
                    .unwrap_or("")
                    .to_owned();
                book.received.push(Received {
                    kind: "Delete".into(),
                    id: id.clone(),
                    data: None,
                });
                let found = book.items.iter().any(|item| item.id == id);
                if found {
                    book.items.retain(|item| item.id != id);
                    book.version += 1;
                    let version = book.version;
                    book.changes.push((version, Kind::Delete, id.clone()));
                }
                responses.push(
                    Node::el("AirSync", "Delete")
                        .with(Node::text("AirSync", "ServerId", id))
                        .with(Node::text(
                            "AirSync",
                            "Status",
                            if found { "1" } else { "8" },
                        )),
                );
            }
        }
    }

    let mut node = Node::el("AirSync", "Collection");
    if collection.child_text("AirSync", "GetChanges") == Some("0") {
        // The client only sent changes: it has everything up to now.
        node.push(Node::text(
            "AirSync",
            "SyncKey",
            format!("s{}", book.version),
        ));
        node.push(Node::text("AirSync", "CollectionId", folder));
        node.push(Node::text("AirSync", "Status", "1"));
        if !responses.children.is_empty() {
            node.push(responses);
        }
        return wrap(node);
    }

    let window = window.min(book.max_window.unwrap_or(usize::MAX)).max(1);
    let list = pending(book, base);
    let page: Vec<&(Kind, String)> = list.iter().skip(done).take(window).collect();
    let more = done + page.len() < list.len();
    let next_key = if more {
        let base_text = base.map_or("a".to_owned(), |version| version.to_string());
        format!("p{base_text}.{}", done + page.len())
    } else {
        format!("s{}", book.version)
    };
    node.push(Node::text("AirSync", "SyncKey", next_key));
    node.push(Node::text("AirSync", "CollectionId", folder));
    node.push(Node::text("AirSync", "Status", "1"));
    if more {
        node.push(Node::el("AirSync", "MoreAvailable"));
    }
    if !page.is_empty() {
        let mut commands = Node::el("AirSync", "Commands");
        for (kind, id) in page {
            match kind {
                Kind::Delete => commands.push(Node::el("AirSync", "Delete").with(Node::text(
                    "AirSync",
                    "ServerId",
                    id.clone(),
                ))),
                Kind::Add | Kind::Change => {
                    let Some(item) = book.items.iter().find(|item| &item.id == id) else {
                        continue;
                    };
                    let name = if *kind == Kind::Add { "Add" } else { "Change" };
                    commands.push(
                        Node::el("AirSync", name)
                            .with(Node::text("AirSync", "ServerId", id.clone()))
                            .with(item.data.clone()),
                    );
                }
            }
        }
        node.push(commands);
    }
    if !responses.children.is_empty() {
        node.push(responses);
    }
    wrap(node)
}

fn matches_query(name: &str, email: &str, query: &str) -> bool {
    let query = query.to_lowercase();
    name.to_lowercase().contains(&query) || email.to_lowercase().contains(&query)
}

fn search(state: &mut State, store: &Node) -> Reply {
    let query = store.child_text("Search", "Query").unwrap_or("").to_owned();
    // `Range` is "0-<last>".
    let wanted: usize = store
        .child("Search", "Options")
        .and_then(|options| options.child_text("Search", "Range"))
        .and_then(|range| range.split_once('-'))
        .and_then(|(_, last)| last.parse::<usize>().ok())
        .map_or(100, |last| last + 1);
    let mut inner = Node::el("Search", "Store");
    if let Some(status) = &state.contacts.search_status {
        inner.push(Node::text("Search", "Status", status.clone()));
        return Reply::wbxml(
            &Node::el("Search", "Search")
                .with(Node::text("Search", "Status", "1"))
                .with(Node::el("Search", "Response").with(inner)),
        );
    }
    let found: Vec<&(String, String)> = state
        .contacts
        .gal
        .iter()
        .filter(|(name, email)| matches_query(name, email, &query))
        .collect();
    inner.push(Node::text("Search", "Status", "1"));
    for (name, email) in found.iter().take(wanted) {
        inner.push(
            Node::el("Search", "Result").with(
                Node::el("Search", "Properties")
                    .with(Node::text("GAL", "DisplayName", name.clone()))
                    .with(Node::text("GAL", "EmailAddress", email.clone())),
            ),
        );
    }
    inner.push(Node::text(
        "Search",
        "Range",
        format!("0-{}", found.len().min(wanted).saturating_sub(1)),
    ));
    inner.push(Node::text("Search", "Total", found.len().to_string()));
    Reply::wbxml(
        &Node::el("Search", "Search")
            .with(Node::text("Search", "Status", "1"))
            .with(Node::el("Search", "Response").with(inner)),
    )
}

fn resolve(state: &mut State, request: &Node) -> Reply {
    state.contacts.resolve_calls += 1;
    let mut answer = Node::el("ResolveRecipients", "ResolveRecipients").with(Node::text(
        "ResolveRecipients",
        "Status",
        "1",
    ));
    for to in request.children_named("ResolveRecipients", "To") {
        let asked = to.text_value().unwrap_or("").to_owned();
        let found: Vec<&(String, String)> = state
            .contacts
            .gal
            .iter()
            .filter(|(name, email)| matches_query(name, email, &asked))
            .collect();
        let status = match found.len() {
            0 => "4",
            1 => "1",
            _ => "2",
        };
        let mut response = Node::el("ResolveRecipients", "Response")
            .with(Node::text("ResolveRecipients", "To", asked))
            .with(Node::text("ResolveRecipients", "Status", status))
            .with(Node::text(
                "ResolveRecipients",
                "RecipientCount",
                found.len().to_string(),
            ));
        for (name, email) in found.iter().take(9) {
            response.push(
                Node::el("ResolveRecipients", "Recipient")
                    .with(Node::text("ResolveRecipients", "Type", "1"))
                    .with(Node::text("ResolveRecipients", "DisplayName", name.clone()))
                    .with(Node::text(
                        "ResolveRecipients",
                        "EmailAddress",
                        email.clone(),
                    )),
            );
        }
        answer.push(response);
    }
    Reply::wbxml(&answer)
}
