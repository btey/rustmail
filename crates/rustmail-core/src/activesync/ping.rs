//! Push for an ActiveSync account: the `Ping` command (MS-ASCMD 2.2.2.12).
//!
//! `Ping` is a long poll: the client names the folders it cares about and a
//! heartbeat, and the server holds the request until something changes in one
//! of them or the heartbeat is over. It is not a change feed: an answer only
//! says *which* folders changed, and the folders are then read with `Sync` as
//! usual. This module builds the request, reads the answer and keeps the
//! heartbeat adaptive; `sync.rs` decides when a ping runs and falls back to
//! polling when the server does not support it or keeps failing.
//!
//! Status values of the answer (from the protocol document): `1` the
//! heartbeat expired with no change, `2` changes in the listed folders, `3`
//! and `4` the request is incomplete or malformed, `5` the heartbeat is out
//! of range (the answer carries the limit), `6` too many folders (the answer
//! carries the most the server allows), `7` the folder hierarchy changed and
//! must be read again, `8` the server failed.

use super::client::CommandOptions;
use super::session::Session;
use super::store::FolderRow;
use super::wbxml::Node;
use crate::error::{CoreError, Result};
use std::time::Duration;

/// The heartbeat a new account starts with, in seconds.
pub(crate) const START_HEARTBEAT: u64 = 480;
/// The shortest and longest heartbeat tried before the server says otherwise.
/// The protocol allows 60 to 3540 seconds; many servers cap lower, and a
/// firewall in between may drop a connection that stays quiet for long.
pub(crate) const MIN_HEARTBEAT: u64 = 60;
pub(crate) const MAX_HEARTBEAT: u64 = 1800;
/// Folders watched until the server names its own limit.
pub(crate) const DEFAULT_MAX_FOLDERS: usize = 50;
/// Extra time the HTTP request may take beyond the heartbeat.
const SLACK: Duration = Duration::from_secs(30);
const MAX_PING_RESPONSE: usize = 1024 * 1024;

/// The adaptive heartbeat, in seconds. It grows while the connection stays
/// quiet and shrinks when a connection was dropped before the heartbeat was
/// over (a sign that something on the way times idle connections out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Heartbeat {
    current: u64,
    min: u64,
    max: u64,
}

impl Default for Heartbeat {
    fn default() -> Self {
        Self {
            current: START_HEARTBEAT,
            min: MIN_HEARTBEAT,
            max: MAX_HEARTBEAT,
        }
    }
}

impl Heartbeat {
    pub(crate) fn current(&self) -> u64 {
        self.current
    }

    /// A ping ended with no change: try a longer one next time.
    pub(crate) fn expired(&mut self) {
        self.current = (self.current + self.current / 2).min(self.max);
    }

    /// A connection died early: try a shorter one.
    pub(crate) fn dropped_early(&mut self) {
        self.current = (self.current * 7 / 10).max(self.min);
    }

    /// The server said (status 5) that the heartbeat must be `limit`: when ours
    /// was longer, that is the most it takes; when shorter, the least.
    pub(crate) fn limit(&mut self, limit: u64) {
        let limit = limit.clamp(1, 3540);
        if self.current > limit {
            self.max = limit;
            self.min = self.min.min(limit);
        } else {
            self.min = limit;
            self.max = self.max.max(limit);
        }
        self.current = limit;
    }
}

/// A folder the ping watches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Watch {
    pub id: String,
    pub class: &'static str,
}

/// What a ping answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Status 1: nothing changed.
    Expired,
    /// Status 2: these folders changed.
    Changed(Vec<String>),
    /// Status 7: read the folder hierarchy again.
    HierarchyChanged,
    /// Status 5: the heartbeat must be this many seconds.
    OutOfRange(u64),
    /// Status 6: the server watches at most this many folders.
    TooManyFolders(usize),
    /// Status 3 or 4: the server does not accept our request.
    Refused(String),
}

/// The class a folder type is watched as, or `None` when the folder is not
/// worth a ping (drafts, sent items, outbox, notes, journal and so on change
/// only because of this very client).
fn class_of(folder_type: i64) -> Option<&'static str> {
    match folder_type {
        // Inbox, user-created mail folder, generic mail folder.
        1 | 2 | 12 => Some("Email"),
        8 | 13 => Some("Calendar"),
        9 | 14 => Some("Contacts"),
        _ => None,
    }
}

/// The folders to watch: the Inbox first, then the other mail folders, then
/// calendars and contacts, at most `limit`.
pub(crate) fn watch_list(folders: &[FolderRow], limit: usize) -> Vec<Watch> {
    let mut watched: Vec<(u8, &FolderRow, &'static str)> = folders
        .iter()
        .filter_map(|folder| {
            let class = class_of(folder.folder_type)?;
            let rank = match (folder.folder_type, class) {
                (2, _) => 0,
                (_, "Email") => 1,
                (_, "Calendar") => 2,
                _ => 3,
            };
            Some((rank, folder, class))
        })
        .collect();
    watched.sort_by(|a, b| (a.0, &a.1.server_id).cmp(&(b.0, &b.1.server_id)));
    watched
        .into_iter()
        .take(limit.max(1))
        .map(|(_, folder, class)| Watch {
            id: folder.server_id.clone(),
            class,
        })
        .collect()
}

fn request(watch: &[Watch], heartbeat: u64) -> Node {
    let mut folders = Node::el("Ping", "Folders");
    for folder in watch {
        folders.push(
            Node::el("Ping", "Folder")
                .with(Node::text("Ping", "Id", &folder.id))
                .with(Node::text("Ping", "Class", folder.class)),
        );
    }
    Node::el("Ping", "Ping")
        .with(Node::text(
            "Ping",
            "HeartbeatInterval",
            heartbeat.to_string(),
        ))
        .with(folders)
}

/// Read an answer; an empty one means the heartbeat ended quietly.
fn parse(answer: Option<&Node>) -> Result<Outcome> {
    let Some(answer) = answer else {
        return Ok(Outcome::Expired);
    };
    if !answer.is("Ping", "Ping") {
        return Err(CoreError::Network(
            "The Ping answer is not a Ping document.".into(),
        ));
    }
    let status = answer.child_text("Ping", "Status").unwrap_or("1").trim();
    match status {
        "1" => Ok(Outcome::Expired),
        "2" => {
            let changed: Vec<String> = answer
                .child("Ping", "Folders")
                .map(|folders| {
                    folders
                        .children_named("Ping", "Folder")
                        .filter_map(|folder| {
                            // The folder id is the element's text; some
                            // servers wrap it in an `Id` child.
                            folder
                                .text_value()
                                .or_else(|| folder.child_text("Ping", "Id"))
                                .map(|id| id.trim().to_owned())
                        })
                        .filter(|id| !id.is_empty())
                        .take(1000)
                        .collect()
                })
                .unwrap_or_default();
            // "Changed" with no folder named: read everything.
            Ok(Outcome::Changed(changed))
        }
        "3" | "4" => Ok(Outcome::Refused(status.to_owned())),
        "5" => Ok(Outcome::OutOfRange(
            answer
                .child_text("Ping", "HeartbeatInterval")
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(MIN_HEARTBEAT),
        )),
        "6" => Ok(Outcome::TooManyFolders(
            answer
                .child_text("Ping", "MaxFolders")
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(1),
        )),
        "7" => Ok(Outcome::HierarchyChanged),
        other => Err(CoreError::Network(format!(
            "The server could not hold the Ping (status {other})."
        ))),
    }
}

/// One `Ping`: waits for the server's answer, up to the heartbeat.
pub(crate) async fn ping(
    session: &mut Session,
    watch: &[Watch],
    heartbeat: u64,
) -> Result<Outcome> {
    let options = CommandOptions {
        timeout: Duration::from_secs(heartbeat) + SLACK,
        max_response: MAX_PING_RESPONSE,
        uncertain: false,
    };
    let answer = session
        .run_with("Ping", Some(&request(watch, heartbeat)), &options)
        .await?;
    parse(answer.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(id: &str, kind: i64) -> FolderRow {
        FolderRow {
            server_id: id.into(),
            parent_id: "0".into(),
            display_name: id.into(),
            folder_type: kind,
            sync_key: "0".into(),
        }
    }

    #[test]
    fn the_heartbeat_grows_while_quiet_and_shrinks_after_an_early_drop() {
        let mut heartbeat = Heartbeat::default();
        assert_eq!(heartbeat.current(), 480);
        heartbeat.expired();
        assert_eq!(heartbeat.current(), 720);
        for _ in 0..10 {
            heartbeat.expired();
        }
        assert_eq!(heartbeat.current(), MAX_HEARTBEAT);
        heartbeat.dropped_early();
        assert_eq!(heartbeat.current(), 1260);
        for _ in 0..20 {
            heartbeat.dropped_early();
        }
        assert_eq!(heartbeat.current(), MIN_HEARTBEAT);
    }

    #[test]
    fn a_limit_from_the_server_becomes_the_new_ceiling_or_floor() {
        let mut heartbeat = Heartbeat::default();
        heartbeat.limit(300);
        assert_eq!(heartbeat.current(), 300);
        for _ in 0..10 {
            heartbeat.expired();
        }
        assert_eq!(
            heartbeat.current(),
            300,
            "never beyond what the server said"
        );
        // A floor: our 60 s was too short.
        let mut heartbeat = Heartbeat {
            current: 60,
            min: 60,
            max: 1800,
        };
        heartbeat.limit(120);
        assert_eq!(heartbeat.current(), 120);
        heartbeat.dropped_early();
        assert_eq!(heartbeat.current(), 120, "never below the server's floor");
        // Silly values are kept inside the protocol's range.
        heartbeat.limit(1_000_000);
        assert_eq!(heartbeat.current(), 3540);
    }

    #[test]
    fn the_inbox_is_watched_first_and_drafts_and_sent_items_never() {
        let folders = vec![
            folder("9", 8),
            folder("10", 9),
            folder("6", 3),
            folder("8", 5),
            folder("11", 12),
            folder("5", 2),
            folder("7", 4),
            folder("20", 13),
        ];
        let watch = watch_list(&folders, 50);
        let ids: Vec<&str> = watch.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, ["5", "11", "20", "9", "10"]);
        assert_eq!(watch[0].class, "Email");
        assert_eq!(watch[2].class, "Calendar");
        assert_eq!(watch[4].class, "Contacts");
        // A limit keeps the Inbox.
        let limited = watch_list(&folders, 1);
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].id, "5");
        assert_eq!(watch_list(&folders, 0).len(), 1, "never an empty request");
    }

    #[test]
    fn the_request_names_the_heartbeat_and_every_folder_with_its_class() {
        let node = request(
            &[Watch {
                id: "5".into(),
                class: "Email",
            }],
            480,
        );
        assert_eq!(node.child_text("Ping", "HeartbeatInterval"), Some("480"));
        let folder = node
            .child("Ping", "Folders")
            .and_then(|folders| folders.child("Ping", "Folder"))
            .unwrap();
        assert_eq!(folder.child_text("Ping", "Id"), Some("5"));
        assert_eq!(folder.child_text("Ping", "Class"), Some("Email"));
    }

    #[test]
    fn every_status_of_an_answer_is_understood() {
        let answer =
            |status: &str| Node::el("Ping", "Ping").with(Node::text("Ping", "Status", status));
        assert_eq!(parse(None).unwrap(), Outcome::Expired);
        assert_eq!(parse(Some(&answer("1"))).unwrap(), Outcome::Expired);
        assert_eq!(
            parse(Some(&answer("7"))).unwrap(),
            Outcome::HierarchyChanged
        );
        assert_eq!(
            parse(Some(&answer("3"))).unwrap(),
            Outcome::Refused("3".into())
        );
        assert_eq!(
            parse(Some(&answer("4"))).unwrap(),
            Outcome::Refused("4".into())
        );
        let out_of_range = answer("5").with(Node::text("Ping", "HeartbeatInterval", "120"));
        assert_eq!(
            parse(Some(&out_of_range)).unwrap(),
            Outcome::OutOfRange(120)
        );
        let too_many = answer("6").with(Node::text("Ping", "MaxFolders", "3"));
        assert_eq!(parse(Some(&too_many)).unwrap(), Outcome::TooManyFolders(3));
        let changed = answer("2").with(
            Node::el("Ping", "Folders")
                .with(Node::text("Ping", "Folder", "5"))
                .with(Node::text("Ping", "Folder", " 11 ")),
        );
        assert_eq!(
            parse(Some(&changed)).unwrap(),
            Outcome::Changed(vec!["5".into(), "11".into()])
        );
        assert!(parse(Some(&answer("8"))).is_err());
        assert!(parse(Some(&Node::el("AirSync", "Sync"))).is_err());
    }
}
