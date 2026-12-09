//! The calendar part of the fake EAS server: `Sync` of calendar folders (key
//! state, windows, deletions, client `Add`/`Change`/`Delete` commands, "key not
//! known", a refused change) and `MeetingResponse`. Everything is in memory;
//! nothing talks to a real server.
//!
//! The shared server calls [`handle`] before its own dispatch; it answers only
//! for calendar folders (types 8 and 13) and `MeetingResponse`, and returns
//! `None` for anything else.
//!
//! Sync keys: `0` is the start; the answer to it is the key `i` and no items;
//! `i` returns every item; `s<n>` returns what changed after version `n`;
//! `p<base>.<m>` continues a window after `m` items. A key the server does not
//! know is answered with status 3. What a client itself sent is never reported
//! back to it. Like a real server, only an `Add` and a failed command have an
//! answer of their own.

#![allow(dead_code)]

use super::{Reply, State};
use rustmail_core::activesync::wbxml::Node;
use std::collections::HashMap;

/// One event on the server: its id and its `ApplicationData`.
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

/// One change of the folder: its version, what happened, to which item, and
/// whether a client did it (and so already knows).
#[derive(Debug, Clone)]
struct Change {
    version: u32,
    kind: Kind,
    id: String,
    by_client: bool,
}

#[derive(Debug, Default)]
pub struct Folder {
    pub items: Vec<Item>,
    version: u32,
    changes: Vec<Change>,
    next_id: u32,
    /// What clients sent, in order.
    pub received: Vec<Received>,
    /// Answer the next `Sync` with status 3 (key not known).
    pub invalid_key_once: bool,
    /// Refuse the next client `Change` with this status (7 conflict).
    pub refuse_change: Option<String>,
    /// Refuse the next client `Add` with this status.
    pub refuse_add: Option<String>,
    /// Every request key seen, for assertions.
    pub keys_seen: Vec<String>,
    /// Most items the server hands out per window, whatever the client asks.
    pub max_window: Option<usize>,
    /// The `FilterType` of the last request that carried one.
    pub last_filter: Option<String>,
}

#[derive(Debug, Default)]
pub struct Calendars {
    pub folders: HashMap<String, Folder>,
    /// `(folder, request id, user response)` of every `MeetingResponse`.
    pub meeting_responses: Vec<(String, String, String)>,
    /// The status `MeetingResponse` answers with (default `1`).
    pub meeting_status: Option<String>,
}

/// The `ApplicationData` of a plain event (UTC times like `20261201T090000Z`).
pub fn event(uid: &str, subject: &str, start: &str, end: &str) -> Node {
    Node::el("AirSync", "ApplicationData")
        .with(Node::text("Calendar", "UID", uid))
        .with(Node::text("Calendar", "Subject", subject))
        .with(Node::text("Calendar", "StartTime", start))
        .with(Node::text("Calendar", "EndTime", end))
        .with(Node::text("Calendar", "AllDayEvent", "0"))
        .with(Node::text("Calendar", "BusyStatus", "2"))
        .with(Node::text("Calendar", "Sensitivity", "0"))
        .with(Node::text("Calendar", "MeetingStatus", "0"))
}

/// `data` with one more field (or the same field replaced).
pub fn with_field(mut data: Node, namespace: &str, name: &str, value: &str) -> Node {
    let probe = Node::el(namespace, name);
    data.children
        .retain(|child| !(child.page == probe.page && child.tag == probe.tag));
    data.push(Node::text(namespace, name, value));
    data
}

/// `data` with one more child element (a recurrence, the attendees).
pub fn with_node(mut data: Node, node: Node) -> Node {
    data.children
        .retain(|child| !(child.page == node.page && child.tag == node.tag));
    data.push(node);
    data
}

impl Calendars {
    fn folder(&mut self, folder: &str) -> &mut Folder {
        self.folders.entry(folder.to_owned()).or_default()
    }

    /// An event appears on the server (the next pull reports an `Add`).
    pub fn add(&mut self, folder: &str, id: &str, data: Node) {
        let folder = self.folder(folder);
        folder.version += 1;
        let version = folder.version;
        folder.items.push(Item {
            id: id.into(),
            data,
        });
        folder.changes.push(Change {
            version,
            kind: Kind::Add,
            id: id.into(),
            by_client: false,
        });
    }

    /// An event changes on the server (the next pull reports a `Change`).
    pub fn change(&mut self, folder: &str, id: &str, data: Node) {
        let folder = self.folder(folder);
        folder.version += 1;
        let version = folder.version;
        if let Some(item) = folder.items.iter_mut().find(|item| item.id == id) {
            item.data = data;
        }
        folder.changes.push(Change {
            version,
            kind: Kind::Change,
            id: id.into(),
            by_client: false,
        });
    }

    pub fn delete(&mut self, folder: &str, id: &str) {
        let folder = self.folder(folder);
        folder.version += 1;
        let version = folder.version;
        folder.items.retain(|item| item.id != id);
        folder.changes.push(Change {
            version,
            kind: Kind::Delete,
            id: id.into(),
            by_client: false,
        });
    }

    pub fn items(&self, folder: &str) -> Vec<Item> {
        self.folders
            .get(folder)
            .map(|folder| folder.items.clone())
            .unwrap_or_default()
    }

    pub fn received(&self, folder: &str) -> Vec<Received> {
        self.folders
            .get(folder)
            .map(|folder| folder.received.clone())
            .unwrap_or_default()
    }

    /// The item with this id, when the server has it.
    pub fn item(&self, folder: &str, id: &str) -> Option<Item> {
        self.items(folder).into_iter().find(|item| item.id == id)
    }
}

/// Answer a calendar request, or `None` when it is not one.
pub(super) fn handle(state: &mut State, command: &str, document: Option<&Node>) -> Option<Reply> {
    let document = document?;
    match command {
        "Sync" => {
            let collection = document
                .child("AirSync", "Collections")?
                .child("AirSync", "Collection")?;
            let folder = collection.child_text("AirSync", "CollectionId")?.to_owned();
            let is_calendar = state
                .folders
                .iter()
                .any(|known| known.id == folder && matches!(known.kind, 8 | 13));
            is_calendar.then(|| sync(state, &folder, collection))
        }
        "MeetingResponse" => Some(meeting_response(state, document)),
        _ => None,
    }
}

fn meeting_response(state: &mut State, document: &Node) -> Reply {
    let mut answer = Node::el("MeetingResponse", "MeetingResponse");
    let status = state
        .calendars
        .meeting_status
        .clone()
        .unwrap_or_else(|| "1".into());
    for request in document.children_named("MeetingResponse", "Request") {
        let folder = request
            .child_text("MeetingResponse", "CollectionId")
            .unwrap_or("")
            .to_owned();
        let id = request
            .child_text("MeetingResponse", "RequestId")
            .unwrap_or("")
            .to_owned();
        let response = request
            .child_text("MeetingResponse", "UserResponse")
            .unwrap_or("")
            .to_owned();
        state
            .calendars
            .meeting_responses
            .push((folder, id.clone(), response));
        answer.push(
            Node::el("MeetingResponse", "Result")
                .with(Node::text("MeetingResponse", "RequestId", id.clone()))
                .with(Node::text("MeetingResponse", "Status", status.clone()))
                .with(Node::text("MeetingResponse", "CalendarId", id)),
        );
    }
    Reply::wbxml(&answer)
}

fn pending(folder: &Folder, base: Option<u32>) -> Vec<(Kind, String)> {
    match base {
        // Everything, as adds.
        None => folder
            .items
            .iter()
            .map(|item| (Kind::Add, item.id.clone()))
            .collect(),
        Some(version) => {
            let mut out: Vec<(Kind, String)> = Vec::new();
            for change in &folder.changes {
                if change.version <= version {
                    continue;
                }
                out.retain(|(_, known)| *known != change.id);
                if !change.by_client {
                    out.push((change.kind, change.id.clone()));
                }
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

fn record(folder: &mut Folder, kind: Kind, id: &str) {
    folder.version += 1;
    let version = folder.version;
    folder.changes.push(Change {
        version,
        kind,
        id: id.into(),
        by_client: true,
    });
}

fn sync(state: &mut State, folder_id: &str, collection: &Node) -> Reply {
    let key = collection
        .child_text("AirSync", "SyncKey")
        .unwrap_or("")
        .to_owned();
    let window: usize = collection
        .child_text("AirSync", "WindowSize")
        .and_then(|value| value.parse().ok())
        .unwrap_or(100);
    let folder = state.calendars.folder(folder_id);
    folder.keys_seen.push(key.clone());
    if let Some(filter) = collection
        .child("AirSync", "Options")
        .and_then(|options| options.child_text("AirSync", "FilterType"))
    {
        folder.last_filter = Some(filter.to_owned());
    }
    let wrap = |collection: Node| {
        Reply::wbxml(
            &Node::el("AirSync", "Sync").with(Node::el("AirSync", "Collections").with(collection)),
        )
    };
    let failure = |status: &str, key: &str| {
        let mut node = Node::el("AirSync", "Collection");
        node.push(Node::text("AirSync", "SyncKey", key));
        node.push(Node::text("AirSync", "CollectionId", folder_id));
        node.push(Node::text("AirSync", "Status", status));
        wrap(node)
    };
    if folder.invalid_key_once && key != "0" {
        folder.invalid_key_once = false;
        return failure("3", &key);
    }
    if key == "0" {
        return {
            let mut node = Node::el("AirSync", "Collection");
            node.push(Node::text("AirSync", "SyncKey", "i"));
            node.push(Node::text("AirSync", "CollectionId", folder_id));
            node.push(Node::text("AirSync", "Status", "1"));
            wrap(node)
        };
    }
    let Some((base, done)) = parse_key(&key) else {
        return failure("3", &key);
    };

    // Client commands first.
    let mut responses = Node::el("AirSync", "Responses");
    if let Some(commands) = collection.child("AirSync", "Commands") {
        for command in &commands.children {
            if command.is("AirSync", "Add") {
                let client_id = command
                    .child_text("AirSync", "ClientId")
                    .unwrap_or("")
                    .to_owned();
                let data = command.child("AirSync", "ApplicationData").cloned();
                folder.received.push(Received {
                    kind: "Add".into(),
                    id: client_id.clone(),
                    data: data.clone(),
                });
                if let Some(status) = folder.refuse_add.take() {
                    responses.push(
                        Node::el("AirSync", "Add")
                            .with(Node::text("AirSync", "ClientId", client_id))
                            .with(Node::text("AirSync", "Status", status)),
                    );
                    continue;
                }
                folder.next_id += 1;
                let id = format!("{folder_id}:c{}", folder.next_id);
                folder.items.push(Item {
                    id: id.clone(),
                    data: data.unwrap_or_else(|| Node::el("AirSync", "ApplicationData")),
                });
                record(folder, Kind::Add, &id);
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
                folder.received.push(Received {
                    kind: "Change".into(),
                    id: id.clone(),
                    data: data.clone(),
                });
                let status = if let Some(status) = folder.refuse_change.take() {
                    status
                } else if let Some(item) = folder.items.iter_mut().find(|item| item.id == id) {
                    // The sent item replaces the stored one: an element that
                    // is left out is removed, as on a real server.
                    if let Some(data) = data {
                        item.data = data;
                    }
                    record(folder, Kind::Change, &id);
                    "1".to_owned()
                } else {
                    "8".to_owned()
                };
                if status != "1" {
                    responses.push(
                        Node::el("AirSync", "Change")
                            .with(Node::text("AirSync", "ServerId", id))
                            .with(Node::text("AirSync", "Status", status)),
                    );
                }
            } else if command.is("AirSync", "Delete") {
                let id = command
                    .child_text("AirSync", "ServerId")
                    .unwrap_or("")
                    .to_owned();
                folder.received.push(Received {
                    kind: "Delete".into(),
                    id: id.clone(),
                    data: None,
                });
                if folder.items.iter().any(|item| item.id == id) {
                    folder.items.retain(|item| item.id != id);
                    record(folder, Kind::Delete, &id);
                } else {
                    responses.push(
                        Node::el("AirSync", "Delete")
                            .with(Node::text("AirSync", "ServerId", id))
                            .with(Node::text("AirSync", "Status", "8")),
                    );
                }
            }
        }
    }

    let mut node = Node::el("AirSync", "Collection");
    if collection.child_text("AirSync", "GetChanges") == Some("0") {
        // The client only sent changes: the key stays where it was, so what
        // the server has meanwhile is still to come.
        node.push(Node::text("AirSync", "SyncKey", key));
        node.push(Node::text("AirSync", "CollectionId", folder_id));
        node.push(Node::text("AirSync", "Status", "1"));
        if !responses.children.is_empty() {
            node.push(responses);
        }
        return wrap(node);
    }

    let window = window.min(folder.max_window.unwrap_or(usize::MAX)).max(1);
    let list = pending(folder, base);
    let page: Vec<&(Kind, String)> = list.iter().skip(done).take(window).collect();
    let more = done + page.len() < list.len();
    let next_key = if more {
        let base_text = base.map_or("a".to_owned(), |version| version.to_string());
        format!("p{base_text}.{}", done + page.len())
    } else {
        format!("s{}", folder.version)
    };
    node.push(Node::text("AirSync", "SyncKey", next_key));
    node.push(Node::text("AirSync", "CollectionId", folder_id));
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
                    let Some(item) = folder.items.iter().find(|item| &item.id == id) else {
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
