//! The mail half of the fake ActiveSync server (a child module of
//! `eas_server`): `Sync` of mail folders (keys, paging, changes, deletions,
//! "key invalid", other statuses), `ItemOperations` (`Fetch` of an item or an
//! attachment, `EmptyFolderContents`), `MoveItems`, `SendMail`, `SmartReply`,
//! `SmartForward`, and what a test needs to set up and check.
//!
//! A mail folder's keys: `"0"` starts; `P<v>.<n>` is "snapshot version v,
//! n items sent"; `K<v>` is "everything up to version v". Anything else is an
//! unknown key (status 3).

use super::{Reply, Request, State};
use rustmail_core::activesync::rebuild;
use rustmail_core::activesync::wbxml::Node;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct Attachment {
    pub name: String,
    pub data: Vec<u8>,
    pub content_type: String,
}

#[derive(Debug, Clone)]
pub struct Mail {
    /// The part after the folder id in the server id.
    pub id: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub subject: String,
    /// RFC 3339.
    pub date: String,
    pub read: bool,
    pub flagged: bool,
    pub text: String,
    pub html: Option<String>,
    /// The original message; made from the fields when `None`.
    pub mime: Option<Vec<u8>>,
    pub attachments: Vec<Attachment>,
}

impl Mail {
    pub fn new(subject: &str) -> Self {
        Self {
            id: String::new(),
            from: "Bob <bob@example.org>".into(),
            to: "ann@example.org".into(),
            cc: String::new(),
            subject: subject.into(),
            date: "2026-11-20T10:00:00.000Z".into(),
            read: false,
            flagged: false,
            text: format!("Body of {subject}"),
            html: None,
            mime: None,
            attachments: Vec::new(),
        }
    }

    pub fn with_attachment(mut self, name: &str, data: &[u8]) -> Self {
        self.attachments.push(Attachment {
            name: name.into(),
            data: data.to_vec(),
            content_type: "application/octet-stream".into(),
        });
        self
    }

    /// The message as the server would hold it.
    pub fn raw(&self, folder: &str) -> Vec<u8> {
        if let Some(mime) = &self.mime {
            return mime.clone();
        }
        let parts: Vec<rebuild::Part> = self
            .attachments
            .iter()
            .map(|a| rebuild::Part {
                name: a.name.clone(),
                mime_type: a.content_type.clone(),
                bytes: a.data.clone(),
                content_id: None,
                inline: false,
            })
            .collect();
        rebuild::build(&rebuild::Fields {
            message_id: &format!("orig-{folder}-{}@fake.example", self.id),
            from: &self.from,
            to: &self.to,
            cc: &self.cc,
            subject: &self.subject,
            date_ms: chrono::DateTime::parse_from_rfc3339(&self.date)
                .ok()
                .map(|d| d.timestamp_millis()),
            text: Some(&self.text),
            html: self.html.as_deref(),
            parts: &parts,
            ..rebuild::Fields::default()
        })
    }
}

#[derive(Debug, Clone)]
enum Change {
    Added(String),
    Changed(String),
    Deleted(String),
}

#[derive(Debug, Default)]
pub struct MailFolderState {
    pub items: BTreeMap<String, Mail>,
    version: u32,
    /// The version the last `Sync` of this folder brought the client up to
    /// (what `Ping` compares against).
    synced: u32,
    log: Vec<(u32, Change)>,
}

/// What `SendMail` does.
#[derive(Debug, Clone)]
pub enum SendBehavior {
    /// Takes the message and files a copy in Sent Items.
    Accept,
    /// Takes the message and files the copy, then answers HTTP 500.
    LoseAnswerKeepCopy,
    /// Takes nothing and answers HTTP 500.
    LoseAnswerNoCopy,
    /// Answers with this `SendMail` status and keeps nothing.
    Refuse(String),
}

/// A message the server was asked to send.
#[derive(Debug, Clone)]
pub struct Sent {
    pub command: String,
    pub client_id: String,
    pub raw: Vec<u8>,
    /// `(folder id, item id)` of the answered message.
    pub source: Option<(String, String)>,
    pub save_in_sent: bool,
}

#[derive(Debug)]
pub struct MailState {
    pub folders: HashMap<String, MailFolderState>,
    /// Hand out `BodyPreference` type 4 (MIME) when asked for.
    pub supports_mime: bool,
    /// The folders whose next keyed `Sync` answers "key invalid" (status 3).
    pub invalid_key_once: HashSet<String>,
    /// A status the next `Sync` of a folder answers (for example `"12"`).
    pub status_once: HashMap<String, String>,
    /// Items sent per page, whatever the client asks for.
    pub page_size: Option<usize>,
    pub send_behavior: SendBehavior,
    pub sent: Vec<Sent>,
    /// `(source id, destination folder, new id)` of every `MoveItems`.
    pub moves: Vec<(String, String, String)>,
    /// Commands the client sent in `Sync`, as `(folder, kind, server id)`.
    pub client_commands: Vec<(String, String, String)>,
    /// `DeletesAsMoves` of each client delete.
    pub delete_modes: Vec<bool>,
    /// The `BodyPreference` types and `FilterType` of the latest read.
    pub last_options: Option<(Vec<String>, Option<String>)>,
    pub empty_trash_calls: usize,
    /// `ItemOperations Fetch` of an item answers a server error.
    pub fetch_fails: bool,
    next_id: u32,
}

impl Default for MailState {
    fn default() -> Self {
        Self {
            folders: HashMap::new(),
            supports_mime: true,
            invalid_key_once: HashSet::new(),
            status_once: HashMap::new(),
            page_size: None,
            send_behavior: SendBehavior::Accept,
            sent: Vec::new(),
            moves: Vec::new(),
            client_commands: Vec::new(),
            delete_modes: Vec::new(),
            last_options: None,
            empty_trash_calls: 0,
            fetch_fails: false,
            next_id: 100,
        }
    }
}

impl MailState {
    fn fresh_id(&mut self) -> String {
        self.next_id += 1;
        self.next_id.to_string()
    }

    pub fn folder(&mut self, id: &str) -> &mut MailFolderState {
        self.folders.entry(id.to_owned()).or_default()
    }

    /// Whether the folder has changes the client has not read yet.
    pub fn unsynced(&mut self, id: &str) -> bool {
        let folder = self.folder(id);
        folder.version > folder.synced
    }

    /// The server id of an item of a folder.
    pub fn server_id(folder: &str, id: &str) -> String {
        format!("{folder}:{id}")
    }
}

impl State {
    /// A message arrives in a folder; returns its server id.
    pub fn mail_add(&mut self, folder: &str, mut mail: Mail) -> String {
        if mail.id.is_empty() {
            mail.id = self.mail.fresh_id();
        }
        let id = mail.id.clone();
        let state = self.mail.folder(folder);
        state.version += 1;
        let version = state.version;
        state.items.insert(id.clone(), mail);
        state.log.push((version, Change::Added(id.clone())));
        MailState::server_id(folder, &id)
    }

    pub fn mail_set_read(&mut self, folder: &str, id: &str, read: bool) {
        let state = self.mail.folder(folder);
        if let Some(mail) = state.items.get_mut(id) {
            mail.read = read;
            state.version += 1;
            let version = state.version;
            state.log.push((version, Change::Changed(id.to_owned())));
        }
    }

    pub fn mail_delete(&mut self, folder: &str, id: &str) {
        let state = self.mail.folder(folder);
        if state.items.remove(id).is_some() {
            state.version += 1;
            let version = state.version;
            state.log.push((version, Change::Deleted(id.to_owned())));
        }
    }

    pub fn mail_items(&mut self, folder: &str) -> Vec<Mail> {
        self.mail.folder(folder).items.values().cloned().collect()
    }

    pub fn mail_count(&mut self, folder: &str) -> usize {
        self.mail.folder(folder).items.len()
    }

    /// The folder id of a well-known folder type (2 inbox, 3 drafts,
    /// 4 deleted items, 5 sent items).
    pub fn folder_of_kind(&self, kind: u32) -> Option<String> {
        self.folders
            .iter()
            .find(|folder| folder.kind == kind)
            .map(|folder| folder.id.clone())
    }
}

fn is_mail_folder(state: &State, id: &str) -> bool {
    state
        .folders
        .iter()
        .any(|folder| folder.id == id && matches!(folder.kind, 1..=6 | 12))
}

fn split_server_id(server_id: &str) -> Option<(String, String)> {
    let (folder, id) = server_id.split_once(':')?;
    Some((folder.to_owned(), id.to_owned()))
}

/// The commands of this module; `None` for anything else (or a collection
/// that is not mail).
pub(super) fn handle(
    state: &mut State,
    command: &str,
    document: Option<&Node>,
    request: &Request,
) -> Option<Reply> {
    match (command, document) {
        ("Sync", Some(document)) => sync(state, document),
        ("ItemOperations", Some(document)) => item_operations(state, document),
        ("MoveItems", Some(document)) => Some(move_items(state, document)),
        ("SendMail" | "SmartReply" | "SmartForward", Some(document)) => {
            Some(send(state, command, document, request))
        }
        _ => None,
    }
}

fn text<'a>(node: &'a Node, namespace: &str, name: &str) -> &'a str {
    node.child_text(namespace, name).unwrap_or("").trim()
}

fn mail_node(
    mail: &Mail,
    folder: &str,
    state: &MailState,
    preferences: &[(String, usize)],
) -> Node {
    let mut data = Node::el("AirSync", "ApplicationData")
        .with(Node::text("Email", "DateReceived", &mail.date))
        .with(Node::text("Email", "From", &mail.from))
        .with(Node::text("Email", "To", &mail.to));
    if !mail.cc.is_empty() {
        data.push(Node::text("Email", "Cc", &mail.cc));
    }
    data.push(Node::text("Email", "Subject", &mail.subject));
    data.push(Node::text(
        "Email",
        "Read",
        if mail.read { "1" } else { "0" },
    ));
    data.push(Node::el("Email", "Flag").with(Node::text(
        "Email",
        "FlagStatus",
        if mail.flagged { "2" } else { "0" },
    )));
    // The first kind of body the client asked for that this server gives.
    let chosen = preferences.iter().find(|(kind, _)| match kind.as_str() {
        "4" => state.supports_mime,
        "2" => mail.html.is_some() || !state.supports_mime,
        _ => true,
    });
    if let Some((kind, truncation)) = chosen {
        let content: Vec<u8> = match kind.as_str() {
            "4" => mail.raw(folder),
            "2" => mail
                .html
                .clone()
                .unwrap_or_else(|| format!("<p>{}</p>", mail.text))
                .into_bytes(),
            _ => mail.text.clone().into_bytes(),
        };
        let size = content.len();
        let truncated = *truncation > 0 && size > *truncation;
        let shown = if truncated {
            content[..*truncation].to_vec()
        } else {
            content
        };
        let mut body = Node::el("AirSyncBase", "Body")
            .with(Node::text("AirSyncBase", "Type", kind))
            .with(Node::text(
                "AirSyncBase",
                "EstimatedDataSize",
                size.to_string(),
            ))
            .with(Node::text(
                "AirSyncBase",
                "Truncated",
                if truncated { "1" } else { "0" },
            ));
        body.push(if kind == "4" {
            Node::opaque("AirSyncBase", "Data", shown)
        } else {
            Node::text(
                "AirSyncBase",
                "Data",
                String::from_utf8_lossy(&shown).into_owned(),
            )
        });
        data.push(body);
    }
    if !mail.attachments.is_empty() {
        let mut list = Node::el("AirSyncBase", "Attachments");
        for (index, attachment) in mail.attachments.iter().enumerate() {
            list.push(
                Node::el("AirSyncBase", "Attachment")
                    .with(Node::text("AirSyncBase", "DisplayName", &attachment.name))
                    .with(Node::text(
                        "AirSyncBase",
                        "FileReference",
                        format!("{folder}:{}/{index}", mail.id),
                    ))
                    .with(Node::text("AirSyncBase", "Method", "1"))
                    .with(Node::text(
                        "AirSyncBase",
                        "EstimatedDataSize",
                        attachment.data.len().to_string(),
                    )),
            );
        }
        data.push(list);
    }
    data
}

fn preferences(options: Option<&Node>) -> Vec<(String, usize)> {
    options
        .into_iter()
        .flat_map(|options| options.children_named("AirSyncBase", "BodyPreference"))
        .map(|preference| {
            (
                text(preference, "AirSyncBase", "Type").to_owned(),
                text(preference, "AirSyncBase", "TruncationSize")
                    .parse::<usize>()
                    .unwrap_or(0),
            )
        })
        .collect()
}

fn sync(state: &mut State, request: &Node) -> Option<Reply> {
    let collections = request.child("AirSync", "Collections")?;
    let mut answers = Node::el("AirSync", "Collections");
    for collection in collections.children_named("AirSync", "Collection") {
        let id = text(collection, "AirSync", "CollectionId").to_owned();
        if !is_mail_folder(state, &id) {
            // Not ours (calendar, contacts).
            return None;
        }
        answers.push(sync_collection(state, &id, collection));
    }
    Some(Reply::wbxml(&Node::el("AirSync", "Sync").with(answers)))
}

fn collection_status(id: &str, key: &str, status: &str) -> Node {
    Node::el("AirSync", "Collection")
        .with(Node::text("AirSync", "SyncKey", key))
        .with(Node::text("AirSync", "CollectionId", id))
        .with(Node::text("AirSync", "Status", status))
}

fn sync_collection(state: &mut State, id: &str, collection: &Node) -> Node {
    let key = text(collection, "AirSync", "SyncKey").to_owned();
    if key != "0" && state.mail.invalid_key_once.remove(id) {
        return collection_status(id, "0", "3");
    }
    if let Some(status) = state.mail.status_once.remove(id) {
        return collection_status(id, &key, &status);
    }
    let options = collection.child("AirSync", "Options");
    let get_changes = text(collection, "AirSync", "GetChanges") != "0";
    let window = text(collection, "AirSync", "WindowSize")
        .parse::<usize>()
        .unwrap_or(100);
    let window = state.mail.page_size.map_or(window, |cap| cap.min(window));
    let prefs = preferences(options);
    if options.is_some() {
        state.mail.last_options = Some((
            prefs.iter().map(|(kind, _)| kind.clone()).collect(),
            options
                .and_then(|o| o.child_text("AirSync", "FilterType"))
                .map(str::to_owned),
        ));
    }
    // What the client sent first.
    let mut responses = Node::el("AirSync", "Responses");
    let mut has_responses = false;
    if let Some(commands) = collection.child("AirSync", "Commands") {
        let moves = text(collection, "AirSync", "DeletesAsMoves") != "0";
        for command in &commands.children {
            if let Some(answer) = client_command(state, id, command, moves) {
                responses.push(answer);
                has_responses = true;
            }
        }
    }
    let folder_state = state.mail.folder(id);
    let current = folder_state.version;
    let mut answer;
    if key == "0" {
        // Starting: no items yet.
        answer = collection_status(id, &format!("P{current}.0"), "1");
    } else if let Some(rest) = key.strip_prefix('P') {
        let Some((version, offset)) = rest.split_once('.') else {
            return collection_status(id, "0", "3");
        };
        let (Ok(version), Ok(offset)) = (version.parse::<u32>(), offset.parse::<usize>()) else {
            return collection_status(id, "0", "3");
        };
        let ids: Vec<String> = folder_state.items.keys().cloned().collect();
        let end = (offset + window).min(ids.len());
        let more = end < ids.len();
        let batch: Vec<(String, Mail)> = ids
            .get(offset..end)
            .unwrap_or(&[])
            .iter()
            .map(|item_id| (item_id.clone(), folder_state.items[item_id].clone()))
            .collect();
        let new_key = if more {
            format!("P{version}.{end}")
        } else {
            format!("K{version}")
        };
        answer = collection_status(id, &new_key, "1");
        if !more {
            state.mail.folder(id).synced = version;
        }
        if get_changes {
            if more {
                answer.push(Node::el("AirSync", "MoreAvailable"));
            }
            let mut commands = Node::el("AirSync", "Commands");
            for (item_id, mail) in &batch {
                commands.push(
                    Node::el("AirSync", "Add")
                        .with(Node::text(
                            "AirSync",
                            "ServerId",
                            MailState::server_id(id, item_id),
                        ))
                        .with(mail_node(mail, id, &state.mail, &prefs)),
                );
            }
            if !commands.children.is_empty() {
                answer.push(commands);
            }
        }
    } else if let Some(version) = key.strip_prefix('K').and_then(|v| v.parse::<u32>().ok()) {
        let folder_state = state.mail.folder(id);
        let current = folder_state.version;
        let mut commands = Node::el("AirSync", "Commands");
        if get_changes && version < current {
            let mut seen = HashSet::new();
            let changes: Vec<(u32, Change)> = folder_state
                .log
                .iter()
                .filter(|(v, _)| *v > version)
                .cloned()
                .collect();
            // The latest change of each item decides.
            for (_, change) in changes.iter().rev() {
                let item = match change {
                    Change::Added(i) | Change::Changed(i) | Change::Deleted(i) => i.clone(),
                };
                if !seen.insert(item.clone()) {
                    continue;
                }
                let server_id = MailState::server_id(id, &item);
                match change {
                    Change::Deleted(_) => commands.push(
                        Node::el("AirSync", "Delete")
                            .with(Node::text("AirSync", "ServerId", server_id)),
                    ),
                    Change::Added(_) | Change::Changed(_) => {
                        let Some(mail) = state.mail.folder(id).items.get(&item).cloned() else {
                            continue;
                        };
                        let name = if matches!(change, Change::Added(_)) {
                            "Add"
                        } else {
                            "Change"
                        };
                        commands.push(
                            Node::el("AirSync", name)
                                .with(Node::text("AirSync", "ServerId", server_id))
                                .with(mail_node(&mail, id, &state.mail, &prefs)),
                        );
                    }
                }
            }
        }
        let current = state.mail.folder(id).version;
        state.mail.folder(id).synced = current;
        answer = collection_status(id, &format!("K{current}"), "1");
        if !commands.children.is_empty() {
            answer.push(commands);
        }
    } else {
        return collection_status(id, "0", "3");
    }
    if has_responses {
        answer.push(responses);
    }
    answer
}

/// One `Add`, `Change` or `Delete` the client sent; the answer for `Responses`.
fn client_command(
    state: &mut State,
    folder: &str,
    command: &Node,
    deletes_as_moves: bool,
) -> Option<Node> {
    let server_id = text(command, "AirSync", "ServerId").to_owned();
    let item = split_server_id(&server_id)
        .map(|(_, id)| id)
        .unwrap_or_default();
    if command.is("AirSync", "Change") {
        state
            .mail
            .client_commands
            .push((folder.to_owned(), "Change".into(), server_id.clone()));
        let exists = state.mail.folder(folder).items.contains_key(&item);
        let status = if exists { "1" } else { "8" };
        if let (true, Some(data)) = (exists, command.child("AirSync", "ApplicationData")) {
            let mail = state.mail.folder(folder).items.get_mut(&item).unwrap();
            if let Some(read) = data.child_text("Email", "Read") {
                mail.read = read.trim() == "1";
            }
            if let Some(flag) = data.child("Email", "Flag") {
                mail.flagged = flag.child_text("Email", "FlagStatus").map(str::trim) == Some("2");
            }
        }
        return Some(
            Node::el("AirSync", "Change")
                .with(Node::text("AirSync", "ServerId", server_id))
                .with(Node::text("AirSync", "Status", status)),
        );
    }
    if command.is("AirSync", "Delete") {
        state
            .mail
            .client_commands
            .push((folder.to_owned(), "Delete".into(), server_id.clone()));
        state.mail.delete_modes.push(deletes_as_moves);
        let existing = state.mail.folder(folder).items.get(&item).cloned();
        let status = if existing.is_some() { "1" } else { "8" };
        if let Some(mail) = existing {
            state.mail_delete(folder, &item);
            if deletes_as_moves
                && let Some(trash) = state.folder_of_kind(4)
                && trash != folder
            {
                let mut moved = mail;
                moved.id = String::new();
                state.mail_add(&trash, moved);
            }
        }
        return Some(
            Node::el("AirSync", "Delete")
                .with(Node::text("AirSync", "ServerId", server_id))
                .with(Node::text("AirSync", "Status", status)),
        );
    }
    if command.is("AirSync", "Add") {
        let client_id = text(command, "AirSync", "ClientId").to_owned();
        state
            .mail
            .client_commands
            .push((folder.to_owned(), "Add".into(), client_id.clone()));
        let mime = command
            .child("AirSync", "ApplicationData")
            .and_then(|data| data.child("AirSyncBase", "Body"))
            .and_then(|body| body.child("AirSyncBase", "Data"))
            .and_then(|data| data.opaque_value().map(<[u8]>::to_vec));
        let mut mail = Mail::new("(draft)");
        if let Some(mime) = &mime {
            let head = String::from_utf8_lossy(mime);
            for line in head.lines().take_while(|line| !line.is_empty()) {
                if let Some(value) = line.strip_prefix("Subject: ") {
                    mail.subject = value.trim().to_owned();
                }
            }
        }
        mail.mime = mime;
        mail.read = true;
        let server_id = state.mail_add(folder, mail);
        // The client's own addition is not reported back to it.
        return Some(
            Node::el("AirSync", "Add")
                .with(Node::text("AirSync", "ClientId", client_id))
                .with(Node::text("AirSync", "ServerId", server_id))
                .with(Node::text("AirSync", "Status", "1")),
        );
    }
    None
}

fn item_operations(state: &mut State, request: &Node) -> Option<Reply> {
    let mut response = Node::el("ItemOperations", "Response");
    for operation in &request.children {
        if operation.is("ItemOperations", "Fetch") {
            if let Some(reference) = operation.child_text("AirSyncBase", "FileReference") {
                response.push(fetch_attachment(state, reference.trim()));
                continue;
            }
            let folder = text(operation, "AirSync", "CollectionId").to_owned();
            if !is_mail_folder(state, &folder) {
                return None;
            }
            let server_id = text(operation, "AirSync", "ServerId").to_owned();
            let item = split_server_id(&server_id)
                .map(|(_, id)| id)
                .unwrap_or_default();
            let options = operation.child("ItemOperations", "Options");
            let prefs: Vec<(String, usize)> = preferences(options)
                .into_iter()
                .map(|(kind, _)| (kind, 0))
                .collect();
            let mail = state.mail.folder(&folder).items.get(&item).cloned();
            let mut fetch = Node::el("ItemOperations", "Fetch");
            if state.mail.fetch_fails {
                fetch.push(Node::text("ItemOperations", "Status", "3"));
                response.push(fetch);
                continue;
            }
            match mail {
                Some(mail) => {
                    fetch.push(Node::text("ItemOperations", "Status", "1"));
                    fetch.push(Node::text("AirSync", "CollectionId", &folder));
                    fetch.push(Node::text("AirSync", "ServerId", &server_id));
                    fetch.push(Node::text("AirSync", "Class", "Email"));
                    let data = mail_node(&mail, &folder, &state.mail, &prefs);
                    let mut properties = Node::el("ItemOperations", "Properties");
                    properties.children = data.children;
                    fetch.push(properties);
                }
                None => fetch.push(Node::text("ItemOperations", "Status", "6")),
            }
            response.push(fetch);
        } else if operation.is("ItemOperations", "EmptyFolderContents") {
            let folder = text(operation, "AirSync", "CollectionId").to_owned();
            if !is_mail_folder(state, &folder) {
                return None;
            }
            state.mail.empty_trash_calls += 1;
            let ids: Vec<String> = state.mail.folder(&folder).items.keys().cloned().collect();
            for id in ids {
                state.mail_delete(&folder, &id);
            }
            response.push(
                Node::el("ItemOperations", "EmptyFolderContents")
                    .with(Node::text("ItemOperations", "Status", "1"))
                    .with(Node::text("AirSync", "CollectionId", folder)),
            );
        }
    }
    Some(Reply::wbxml(
        &Node::el("ItemOperations", "ItemOperations")
            .with(Node::text("ItemOperations", "Status", "1"))
            .with(response),
    ))
}

fn fetch_attachment(state: &mut State, reference: &str) -> Node {
    let mut fetch = Node::el("ItemOperations", "Fetch");
    let found = reference.split_once('/').and_then(|(server_id, index)| {
        let (folder, item) = split_server_id(server_id)?;
        let mail = state.mail.folders.get(&folder)?.items.get(&item)?;
        mail.attachments.get(index.parse::<usize>().ok()?).cloned()
    });
    match found {
        Some(attachment) => {
            fetch.push(Node::text("ItemOperations", "Status", "1"));
            fetch.push(Node::text("AirSyncBase", "FileReference", reference));
            fetch.push(
                Node::el("ItemOperations", "Properties")
                    .with(Node::text(
                        "AirSyncBase",
                        "ContentType",
                        attachment.content_type,
                    ))
                    .with(Node::opaque("ItemOperations", "Data", attachment.data)),
            );
        }
        None => fetch.push(Node::text("ItemOperations", "Status", "6")),
    }
    fetch
}

fn move_items(state: &mut State, request: &Node) -> Reply {
    let mut answer = Node::el("Move", "MoveItems");
    for movement in request.children_named("Move", "Move") {
        let source_id = text(movement, "Move", "SrcMsgId").to_owned();
        let source = text(movement, "Move", "SrcFldId").to_owned();
        let destination = text(movement, "Move", "DstFldId").to_owned();
        let item = split_server_id(&source_id)
            .map(|(_, id)| id)
            .unwrap_or_default();
        let mut response = Node::el("Move", "Response");
        let mail = state.mail.folder(&source).items.get(&item).cloned();
        if !is_mail_folder(state, &source) {
            response.push(Node::text("Move", "Status", "1"));
        } else if !is_mail_folder(state, &destination) {
            response.push(Node::text("Move", "Status", "2"));
        } else if source == destination {
            response.push(Node::text("Move", "Status", "4"));
        } else if let Some(mut mail) = mail {
            state.mail_delete(&source, &item);
            mail.id = String::new();
            let new_id = state.mail_add(&destination, mail);
            state
                .mail
                .moves
                .push((source_id.clone(), destination.clone(), new_id.clone()));
            response.push(Node::text("Move", "Status", "3"));
            response.push(Node::text("Move", "SrcMsgId", &source_id));
            response.push(Node::text("Move", "DstMsgId", new_id));
        } else {
            response.push(Node::text("Move", "Status", "5"));
        }
        answer.push(response);
    }
    Reply::wbxml(&answer)
}

fn send(state: &mut State, command: &str, request: &Node, _http: &Request) -> Reply {
    let raw = request
        .child("ComposeMail", "Mime")
        .and_then(|mime| mime.opaque_value().map(<[u8]>::to_vec))
        .unwrap_or_default();
    let source = request.child("ComposeMail", "Source").map(|source| {
        (
            text(source, "ComposeMail", "FolderId").to_owned(),
            text(source, "ComposeMail", "ItemId").to_owned(),
        )
    });
    let sent = Sent {
        command: command.to_owned(),
        client_id: text(request, "ComposeMail", "ClientId").to_owned(),
        raw: raw.clone(),
        source,
        save_in_sent: request.child("ComposeMail", "SaveInSentItems").is_some(),
    };
    let file_copy = |state: &mut State, sent: &Sent| {
        if sent.save_in_sent
            && let Some(folder) = state.folder_of_kind(5)
        {
            let mut mail = Mail::new("(sent)");
            mail.read = true;
            mail.mime = Some(sent.raw.clone());
            state.mail_add(&folder, mail);
        }
    };
    match state.mail.send_behavior.clone() {
        SendBehavior::Accept => {
            file_copy(state, &sent);
            state.mail.sent.push(sent);
            Reply::status(200)
        }
        SendBehavior::LoseAnswerKeepCopy => {
            file_copy(state, &sent);
            state.mail.sent.push(sent);
            Reply::status(500)
        }
        SendBehavior::LoseAnswerNoCopy => Reply::status(500),
        SendBehavior::Refuse(status) => Reply::wbxml(
            &Node::el("ComposeMail", command).with(Node::text("ComposeMail", "Status", status)),
        ),
    }
}
