//! The push half of the fake ActiveSync server (a child module of
//! `eas_server`): `Ping` held on an open connection until a watched folder has
//! changes the client has not read, the heartbeat is over, or the folder
//! hierarchy changed; the statuses a client must survive (out of range, too
//! many folders, malformed, server failure) and HTTP throttling (`429`/`503`
//! with `Retry-After`).
//!
//! A heartbeat of `n` seconds lasts `n * unit_ms` milliseconds here
//! (`PingState::unit_ms`, 1000 by default), so a test can use the protocol's
//! own numbers and still finish quickly.
//!
//! A mail folder "has changes" when its server version is ahead of the one the
//! last `Sync` of it handed out (`MailState::unsynced`); for other folders
//! (calendar, contacts) a test calls [`PingState::notify`].

use super::{Reply, State};
use rustmail_core::activesync::wbxml::Node;
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// One `Ping` the server saw.
#[derive(Debug, Clone)]
pub struct PingSeen {
    pub heartbeat: u64,
    pub folders: Vec<String>,
    pub classes: Vec<String>,
}

#[derive(Debug)]
pub struct PingState {
    /// Milliseconds one heartbeat "second" lasts.
    pub unit_ms: u64,
    /// Heartbeats outside `min_heartbeat..=max_heartbeat` get status 5.
    pub min_heartbeat: u64,
    pub max_heartbeat: u64,
    /// More folders than this get status 6 (`None` = no limit).
    pub max_folders: Option<usize>,
    /// Every `Ping` that arrived.
    pub seen: Vec<PingSeen>,
    /// Pings held right now.
    pub held: usize,
    /// Most pings held at the same time.
    pub max_held: usize,
    /// Answer the next `Ping` with this status at once (3, 4, 8 ...).
    pub status_once: Option<String>,
    /// Answer the next `Ping` with status 7.
    pub hierarchy_changed: bool,
    /// Answer the next N `Ping`s with this HTTP status.
    pub fail_next: Vec<u16>,
    /// Answer the next commands (any) with `(status, Retry-After)`.
    pub throttle: Vec<(u16, Option<u64>)>,
    /// Folders a test says changed (calendar, contacts).
    notified: HashSet<String>,
    /// Do not hold: answer "heartbeat expired" at once (a server that
    /// ignores the heartbeat) — used to check the client does not spin.
    pub answer_at_once: bool,
}

impl Default for PingState {
    fn default() -> Self {
        Self {
            unit_ms: 1000,
            min_heartbeat: 60,
            max_heartbeat: 3540,
            max_folders: None,
            seen: Vec::new(),
            held: 0,
            max_held: 0,
            status_once: None,
            hierarchy_changed: false,
            fail_next: Vec::new(),
            throttle: Vec::new(),
            notified: HashSet::new(),
            answer_at_once: false,
        }
    }
}

impl PingState {
    /// A folder that is not a mail folder has changes for the next ping.
    pub fn notify(&mut self, folder: &str) {
        self.notified.insert(folder.to_owned());
    }

    /// How many pings arrived.
    pub fn pings(&self) -> usize {
        self.seen.len()
    }
}

/// What a held ping waits for.
#[derive(Debug, Clone)]
pub struct Hold {
    folders: Vec<String>,
    deadline: Instant,
}

fn ping_answer(status: &str) -> Node {
    Node::el("Ping", "Ping").with(Node::text("Ping", "Status", status))
}

fn status_reply(status: &str) -> Reply {
    Reply::wbxml(&ping_answer(status))
}

/// The folders of `watched` with changes the client has not read.
fn changed(state: &mut State, watched: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for id in watched {
        let mail = state.mail.unsynced(id);
        let notified = state.ping.notified.remove(id);
        if mail || notified {
            out.push(id.clone());
        }
    }
    out
}

fn changed_reply(ids: &[String]) -> Reply {
    let mut folders = Node::el("Ping", "Folders");
    for id in ids {
        folders.push(Node::text("Ping", "Folder", id.clone()));
    }
    Reply::wbxml(&ping_answer("2").with(folders))
}

/// Called for every command before the others; answers throttling and `Ping`.
pub(super) fn handle(state: &mut State, command: &str, request: Option<&Node>) -> Option<Reply> {
    if !state.ping.throttle.is_empty() {
        let (status, retry_after) = state.ping.throttle.remove(0);
        let mut reply = Reply::status(status);
        if let Some(seconds) = retry_after {
            reply
                .headers
                .push(("Retry-After".into(), seconds.to_string()));
        }
        return Some(reply);
    }
    if command != "Ping" {
        return None;
    }
    if !state.ping.fail_next.is_empty() {
        return Some(Reply::status(state.ping.fail_next.remove(0)));
    }
    let request = request?;
    let heartbeat: u64 = request
        .child_text("Ping", "HeartbeatInterval")
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    let mut folders = Vec::new();
    let mut classes = Vec::new();
    if let Some(list) = request.child("Ping", "Folders") {
        for folder in list.children_named("Ping", "Folder") {
            if let Some(id) = folder.child_text("Ping", "Id") {
                folders.push(id.trim().to_owned());
                classes.push(folder.child_text("Ping", "Class").unwrap_or("").to_owned());
            }
        }
    }
    state.ping.seen.push(PingSeen {
        heartbeat,
        folders: folders.clone(),
        classes,
    });
    if let Some(status) = state.ping.status_once.take() {
        return Some(status_reply(&status));
    }
    if heartbeat == 0 || folders.is_empty() {
        return Some(status_reply("3"));
    }
    if heartbeat < state.ping.min_heartbeat || heartbeat > state.ping.max_heartbeat {
        let limit = if heartbeat < state.ping.min_heartbeat {
            state.ping.min_heartbeat
        } else {
            state.ping.max_heartbeat
        };
        return Some(Reply::wbxml(&ping_answer("5").with(Node::text(
            "Ping",
            "HeartbeatInterval",
            limit.to_string(),
        ))));
    }
    if let Some(max) = state.ping.max_folders
        && folders.len() > max
    {
        return Some(Reply::wbxml(&ping_answer("6").with(Node::text(
            "Ping",
            "MaxFolders",
            max.to_string(),
        ))));
    }
    if state.ping.hierarchy_changed {
        state.ping.hierarchy_changed = false;
        return Some(status_reply("7"));
    }
    let now_changed = changed(state, &folders);
    if !now_changed.is_empty() {
        return Some(changed_reply(&now_changed));
    }
    if state.ping.answer_at_once {
        return Some(status_reply("1"));
    }
    state.ping.held += 1;
    state.ping.max_held = state.ping.max_held.max(state.ping.held);
    let mut reply = Reply::status(200);
    reply.hold = Some(Hold {
        folders,
        deadline: Instant::now() + Duration::from_millis(heartbeat * state.ping.unit_ms),
    });
    Some(reply)
}

/// Polled (while the connection stays open) for a held ping: its answer once
/// there is one.
pub(super) fn poll(state: &mut State, hold: &Hold) -> Option<Reply> {
    if state.ping.hierarchy_changed {
        state.ping.hierarchy_changed = false;
        state.ping.held = state.ping.held.saturating_sub(1);
        return Some(status_reply("7"));
    }
    let now_changed = changed(state, &hold.folders);
    if !now_changed.is_empty() {
        state.ping.held = state.ping.held.saturating_sub(1);
        return Some(changed_reply(&now_changed));
    }
    if Instant::now() >= hold.deadline {
        state.ping.held = state.ping.held.saturating_sub(1);
        return Some(status_reply("1"));
    }
    None
}

/// The client went away while the ping was held.
pub(super) fn released(state: &mut State) {
    state.ping.held = state.ping.held.saturating_sub(1);
}
