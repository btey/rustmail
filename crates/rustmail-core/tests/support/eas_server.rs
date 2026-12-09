//! A fake Exchange ActiveSync server for tests: HTTP on the loopback address
//! speaking WBXML. Nothing here talks to a real server.
//!
//! It answers `OPTIONS`, `Provision` (the two-step handshake, a configurable
//! policy, a remote-wipe request), `FolderSync` (SyncKey state, changes,
//! "key invalid"), Autodiscover and the HTTP failures a client must survive
//! (401, 449, 500). Later steps of Phase 13 extend `State` and `handle_command`
//! with `Sync`, `ItemOperations`, `SendMail`, `Ping` and so on.
//!
//! Extension points: add fields to [`State`], a branch to [`handle_command`],
//! and use [`Request::command`] / [`State::log`] to assert on what arrived.

#![allow(dead_code)]

use rustmail_core::activesync::wbxml::{self, Node};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[path = "eas_server_calendar.rs"]
pub mod eas_server_calendar;

#[path = "eas_server_contacts.rs"]
pub mod eas_server_contacts;

#[path = "eas_server_mail.rs"]
pub mod mail;

#[path = "eas_server_ping.rs"]
pub mod eas_server_ping;

#[path = "eas_server_tasks.rs"]
pub mod eas_server_tasks;

pub const FINAL_POLICY_KEY: &str = "1208614864";
pub const TEMP_POLICY_KEY: &str = "3342356";

#[derive(Debug, Clone)]
pub struct Folder {
    pub id: String,
    pub parent: String,
    pub name: String,
    pub kind: u32,
}

impl Folder {
    pub fn new(id: &str, parent: &str, name: &str, kind: u32) -> Self {
        Self {
            id: id.into(),
            parent: parent.into(),
            name: name.into(),
            kind,
        }
    }
}

/// One request the server saw.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub path: String,
    /// `Cmd=` of the query, empty for `OPTIONS` and Autodiscover.
    pub command: String,
    pub user: String,
    pub device_id: String,
    pub device_type: String,
    pub policy_key: Option<String>,
    pub protocol_version: Option<String>,
    pub authorization: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub struct State {
    pub user: String,
    pub password: String,
    pub versions: String,
    pub commands: String,
    /// Commands other than `Provision` need the granted policy key.
    pub require_provision: bool,
    /// The `EASProvisionDoc` fields the policy contains.
    pub policy: Vec<(String, String)>,
    /// Answer the first provisioning request with "no policy for this client".
    pub no_policy: bool,
    pub remote_wipe: bool,
    /// Refuse a first `Provision` without `DeviceInformation` (status 165).
    pub require_device_information: bool,
    pub folders: Vec<Folder>,
    /// The key the next `FolderSync` with the current key will hand out.
    pub folder_key: u32,
    /// Changes the next `FolderSync` reports: added or updated folders and
    /// deleted ids; filled by [`State::add_folder`] and friends.
    pub pending_add: Vec<Folder>,
    pub pending_update: Vec<Folder>,
    pub pending_delete: Vec<String>,
    /// Answer the next FolderSync with status 9 (key not known).
    pub invalid_key_once: bool,
    /// Answer the next N command requests with this HTTP status.
    pub fail_next: Vec<u16>,
    /// Devices that provisioned.
    pub devices: HashSet<String>,
    pub log: Vec<Seen>,
    /// Contact folders, the address list and `ResolveRecipients`
    /// (see `eas_server_contacts.rs`).
    pub contacts: eas_server_contacts::Contacts,
    /// The calendar folders' items and meeting answers (see
    /// `eas_server_calendar.rs`).
    pub calendars: eas_server_calendar::Calendars,
    /// What Autodiscover answers (None = 404).
    pub autodiscover: Option<String>,
    pub autodiscover_status: u16,
    pub autodiscover_location: Option<String>,
    /// Mail folders, sending, moving (`eas_server_mail.rs`).
    pub mail: mail::MailState,
    /// `Ping` held connections and throttling (`eas_server_ping.rs`).
    pub ping: eas_server_ping::PingState,
}

impl State {
    pub fn new() -> Self {
        Self {
            user: "ann".into(),
            password: "secret".into(),
            versions: "2.5,12.0,12.1,14.0,14.1,16.0,16.1".into(),
            commands:
                "Sync,SendMail,SmartForward,SmartReply,GetAttachment,FolderSync,FolderCreate,\
                       FolderDelete,FolderUpdate,MoveItems,GetItemEstimate,MeetingResponse,Search,\
                       Settings,Ping,ItemOperations,Provision,ResolveRecipients,ValidateCert"
                    .into(),
            require_provision: true,
            policy: vec![
                ("DevicePasswordEnabled".into(), "0".into()),
                ("AttachmentsEnabled".into(), "1".into()),
                ("MaxAttachmentSize".into(), "10485760".into()),
            ],
            no_policy: false,
            remote_wipe: false,
            require_device_information: false,
            folders: vec![
                Folder::new("5", "0", "Inbox", 2),
                Folder::new("6", "0", "Drafts", 3),
                Folder::new("7", "0", "Deleted Items", 4),
                Folder::new("8", "0", "Sent Items", 5),
                Folder::new("9", "0", "Calendar", 8),
                Folder::new("10", "0", "Contacts", 9),
                Folder::new("11", "5", "Projects", 12),
            ],
            folder_key: 1,
            pending_add: Vec::new(),
            pending_update: Vec::new(),
            pending_delete: Vec::new(),
            invalid_key_once: false,
            fail_next: Vec::new(),
            devices: HashSet::new(),
            log: Vec::new(),
            contacts: Default::default(),
            calendars: Default::default(),
            autodiscover: None,
            autodiscover_status: 200,
            autodiscover_location: None,
            mail: mail::MailState::default(),
            ping: eas_server_ping::PingState::default(),
        }
    }

    pub fn commands_seen(&self, command: &str) -> usize {
        self.log
            .iter()
            .filter(|seen| seen.command == command)
            .count()
    }

    /// A folder appears on the server (reported by the next FolderSync).
    pub fn add_folder(&mut self, folder: Folder) {
        self.folders.push(folder.clone());
        self.pending_add.push(folder);
        self.folder_key += 1;
    }

    pub fn rename_folder(&mut self, id: &str, name: &str) {
        if let Some(folder) = self.folders.iter_mut().find(|folder| folder.id == id) {
            folder.name = name.into();
            self.pending_update.push(folder.clone());
            self.folder_key += 1;
        }
    }

    pub fn delete_folder(&mut self, id: &str) {
        self.folders.retain(|folder| folder.id != id);
        self.pending_delete.push(id.into());
        self.folder_key += 1;
    }
}

pub struct EasServer {
    address: std::net::SocketAddr,
    pub state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for EasServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl EasServer {
    pub async fn start() -> Self {
        Self::start_with(State::new()).await
    }

    pub async fn start_with(state: State) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(state));
        let shared = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let state = shared.clone();
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    let mut reply = {
                        let mut state = state.lock().unwrap();
                        respond(&mut state, &request)
                    };
                    // A held `Ping`: wait here for its answer, and stop when
                    // the client goes away.
                    if let Some(hold) = reply.hold.take() {
                        loop {
                            let answer = {
                                let mut state = state.lock().unwrap();
                                eas_server_ping::poll(&mut state, &hold)
                            };
                            if let Some(answer) = answer {
                                reply = answer;
                                break;
                            }
                            let mut probe = [0u8; 1];
                            if matches!(stream.try_read(&mut probe), Ok(0)) {
                                let mut state = state.lock().unwrap();
                                eas_server_ping::released(&mut state);
                                return;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    }
                    let mut head = format!(
                        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                        reply.status,
                        reply.body.len()
                    );
                    for (name, value) in &reply.headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&reply.body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            address,
            state,
            task,
        }
    }

    /// The address a user would type: `http://127.0.0.1:port` (the client
    /// adds the service path).
    pub fn base(&self) -> String {
        format!("http://{}", self.address)
    }

    pub fn endpoint(&self) -> String {
        format!("http://{}/Microsoft-Server-ActiveSync", self.address)
    }

    pub fn autodiscover_url(&self) -> String {
        format!("http://{}/autodiscover/autodiscover.xml", self.address)
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn param(&self, name: &str) -> String {
        url::form_urlencoded::parse(self.query.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default()
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// A `Ping` the server holds open (see `eas_server_ping.rs`).
    hold: Option<eas_server_ping::Hold>,
}

impl Reply {
    fn status(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            hold: None,
        }
    }

    fn wbxml(node: &Node) -> Self {
        Self {
            status: 200,
            headers: vec![(
                "Content-Type".into(),
                "application/vnd.ms-sync.wbxml".into(),
            )],
            body: wbxml::encode(node).unwrap(),
            hold: None,
        }
    }
}

fn basic_ok(state: &State, request: &Request) -> bool {
    use base64::Engine;
    let expected = base64::engine::general_purpose::STANDARD
        .encode(format!("{}:{}", state.user, state.password));
    request
        .header("authorization")
        .and_then(|value| value.strip_prefix("Basic "))
        == Some(expected.as_str())
}

fn respond(state: &mut State, request: &Request) -> Reply {
    let authorization = request.header("authorization").map(str::to_owned);
    let seen = Seen {
        method: request.method.clone(),
        path: request.path.clone(),
        command: request.param("Cmd"),
        user: request.param("User"),
        device_id: request.param("DeviceId"),
        device_type: request.param("DeviceType"),
        policy_key: request.header("x-ms-policykey").map(str::to_owned),
        protocol_version: request.header("ms-asprotocolversion").map(str::to_owned),
        authorization,
        body: request.body.clone(),
    };
    state.log.push(seen);

    if request.path.starts_with("/autodiscover/") {
        return autodiscover(state, request);
    }
    if request.path != "/Microsoft-Server-ActiveSync" {
        return Reply::status(404);
    }
    if !basic_ok(state, request) {
        let mut reply = Reply::status(401);
        reply
            .headers
            .push(("WWW-Authenticate".into(), "Basic realm=\"eas\"".into()));
        return reply;
    }
    if request.method == "OPTIONS" {
        let mut reply = Reply::status(200);
        reply
            .headers
            .push(("MS-ASProtocolVersions".into(), state.versions.clone()));
        reply
            .headers
            .push(("MS-ASProtocolCommands".into(), state.commands.clone()));
        reply
            .headers
            .push(("MS-Server-ActiveSync".into(), "14.3".into()));
        return reply;
    }
    if request.method != "POST" {
        return Reply::status(405);
    }
    if !state.fail_next.is_empty() {
        return Reply::status(state.fail_next.remove(0));
    }
    handle_command(state, request)
}

fn autodiscover(state: &State, request: &Request) -> Reply {
    if state.autodiscover_status != 200 {
        let mut reply = Reply::status(state.autodiscover_status);
        if let Some(location) = &state.autodiscover_location {
            reply.headers.push(("Location".into(), location.clone()));
        }
        return reply;
    }
    if !basic_ok(state, request) {
        return Reply::status(401);
    }
    match &state.autodiscover {
        Some(xml) => Reply {
            status: 200,
            headers: vec![("Content-Type".into(), "text/xml".into())],
            body: xml.clone().into_bytes(),
            hold: None,
        },
        None => Reply::status(404),
    }
}

fn policy_doc(state: &State) -> Node {
    let mut doc = Node::el("Provision", "EASProvisionDoc");
    for (name, value) in &state.policy {
        doc.push(Node::text("Provision", name, value.clone()));
    }
    doc
}

fn handle_command(state: &mut State, request: &Request) -> Reply {
    let command = request.param("Cmd");
    let device = request.param("DeviceId");
    if command != "Provision" && state.require_provision {
        let granted = state.devices.contains(&device)
            && request.header("x-ms-policykey") == Some(FINAL_POLICY_KEY);
        if !granted {
            return Reply::status(449);
        }
    }
    let document = if request.body.is_empty() {
        None
    } else {
        match wbxml::decode(&request.body) {
            Ok(node) => Some(node),
            Err(_) => return Reply::status(400),
        }
    };
    if let Some(reply) = eas_server_ping::handle(state, &command, document.as_ref()) {
        return reply;
    }
    if let Some(reply) = eas_server_calendar::handle(state, &command, document.as_ref()) {
        return reply;
    }
    if let Some(reply) = eas_server_contacts::handle(state, &command, document.as_ref()) {
        return reply;
    }
    if let Some(reply) = eas_server_tasks::handle(state, &command, document.as_ref()) {
        return reply;
    }
    if let Some(reply) = mail::handle(state, &command, document.as_ref(), request) {
        return reply;
    }
    match (command.as_str(), document) {
        ("Provision", Some(document)) => provision(state, &device, &document),
        ("FolderSync", Some(document)) => folder_sync(state, &document),
        _ => Reply::status(501),
    }
}

fn provision(state: &mut State, device: &str, request: &Node) -> Reply {
    let policy = request
        .child("Provision", "Policies")
        .and_then(|policies| policies.child("Provision", "Policy"));
    let Some(policy) = policy else {
        return Reply::status(400);
    };
    if state.require_device_information
        && policy.child_text("Provision", "PolicyKey").is_none()
        && request.child("Settings", "DeviceInformation").is_none()
    {
        return Reply::wbxml(&Node::el("Provision", "Provision").with(Node::text(
            "Provision",
            "Status",
            "165",
        )));
    }
    let mut answer =
        Node::el("Provision", "Provision").with(Node::text("Provision", "Status", "1"));
    match policy.child_text("Provision", "PolicyKey") {
        None => {
            // Step one: hand out the policy and a temporary key.
            let mut entry = Node::el("Provision", "Policy").with(Node::text(
                "Provision",
                "PolicyType",
                "MS-EAS-Provisioning-WBXML",
            ));
            if state.no_policy {
                entry.push(Node::text("Provision", "Status", "2"));
            } else {
                entry.push(Node::text("Provision", "Status", "1"));
                entry.push(Node::text("Provision", "PolicyKey", TEMP_POLICY_KEY));
                entry.push(Node::el("Provision", "Data").with(policy_doc(state)));
            }
            answer.push(Node::el("Provision", "Policies").with(entry));
            if state.remote_wipe {
                answer.push(Node::el("Provision", "RemoteWipe"));
            }
        }
        Some(key) => {
            // Step two: the client acknowledges.
            if key != TEMP_POLICY_KEY || policy.child_text("Provision", "Status") != Some("1") {
                let entry = Node::el("Provision", "Policy")
                    .with(Node::text(
                        "Provision",
                        "PolicyType",
                        "MS-EAS-Provisioning-WBXML",
                    ))
                    .with(Node::text("Provision", "Status", "5"));
                answer.push(Node::el("Provision", "Policies").with(entry));
                return Reply::wbxml(&answer);
            }
            state.devices.insert(device.to_owned());
            let entry = Node::el("Provision", "Policy")
                .with(Node::text(
                    "Provision",
                    "PolicyType",
                    "MS-EAS-Provisioning-WBXML",
                ))
                .with(Node::text("Provision", "Status", "1"))
                .with(Node::text("Provision", "PolicyKey", FINAL_POLICY_KEY));
            answer.push(Node::el("Provision", "Policies").with(entry));
        }
    }
    Reply::wbxml(&answer)
}

fn folder_node(name: &str, folder: &Folder) -> Node {
    Node::el("FolderHierarchy", name)
        .with(Node::text("FolderHierarchy", "ServerId", folder.id.clone()))
        .with(Node::text(
            "FolderHierarchy",
            "ParentId",
            folder.parent.clone(),
        ))
        .with(Node::text(
            "FolderHierarchy",
            "DisplayName",
            folder.name.clone(),
        ))
        .with(Node::text(
            "FolderHierarchy",
            "Type",
            folder.kind.to_string(),
        ))
}

fn folder_sync(state: &mut State, request: &Node) -> Reply {
    let key = request
        .child_text("FolderHierarchy", "SyncKey")
        .unwrap_or("")
        .to_owned();
    let mut answer = Node::el("FolderHierarchy", "FolderSync");
    if state.invalid_key_once && key != "0" {
        state.invalid_key_once = false;
        answer.push(Node::text("FolderHierarchy", "Status", "9"));
        return Reply::wbxml(&answer);
    }
    let current = state.folder_key.to_string();
    answer.push(Node::text("FolderHierarchy", "Status", "1"));
    answer.push(Node::text("FolderHierarchy", "SyncKey", current.clone()));
    let mut changes = Node::el("FolderHierarchy", "Changes");
    let mut count = 0;
    if key == "0" {
        for folder in &state.folders {
            changes.push(folder_node("Add", folder));
            count += 1;
        }
    } else if key != current {
        for folder in &state.pending_add {
            changes.push(folder_node("Add", folder));
            count += 1;
        }
        for folder in &state.pending_update {
            changes.push(folder_node("Update", folder));
            count += 1;
        }
        for id in &state.pending_delete {
            changes.push(Node::el("FolderHierarchy", "Delete").with(Node::text(
                "FolderHierarchy",
                "ServerId",
                id.clone(),
            )));
            count += 1;
        }
    }
    if key == current || key == "0" {
        state.pending_add.clear();
        state.pending_update.clear();
        state.pending_delete.clear();
    }
    // `Count` goes first in a real answer.
    let mut with_count = Node::el("FolderHierarchy", "Changes").with(Node::text(
        "FolderHierarchy",
        "Count",
        count.to_string(),
    ));
    with_count.children.extend(changes.children);
    answer.push(with_count);
    Reply::wbxml(&answer)
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<Request> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 8192];
    let head_end = loop {
        let read = stream.read(&mut buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..read]);
        if let Some(position) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        if data.len() > 1 << 20 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_owned();
    let target = first.next()?.to_owned();
    let (path, query) = target
        .split_once('?')
        .map_or((target.clone(), String::new()), |(p, q)| {
            (p.to_owned(), q.to_owned())
        });
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = data[head_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut buffer).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    body.truncate(length);
    Some(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

/// An Autodiscover answer naming `server`.
pub fn autodiscover_xml(server: &str, display_name: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><Autodiscover \
         xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006\">\
         <Response><Culture>en:us</Culture><User><DisplayName>{display_name}</DisplayName>\
         <EMailAddress>ann@example.org</EMailAddress></User><Action><Settings><Server>\
         <Type>MobileSync</Type><Url>{server}</Url><Name>{server}</Name></Server></Settings>\
         </Action></Response></Autodiscover>"
    )
}
