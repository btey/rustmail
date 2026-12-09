//! The `Sync` command for one calendar folder: building the request and
//! reading the answer (MS-ASCMD 2.2.2.19).

use super::super::wbxml::Node;
use crate::error::{CoreError, Result};

/// Most items one answer may carry; a server that sends more is refused.
const MAX_ITEMS: usize = 5_000;

/// How many items one answer carries at most (`WindowSize`).
pub(crate) const WINDOW_SIZE: u32 = 100;

/// The `FilterType` that keeps at least `past_ms` of history: 4 two weeks,
/// 5 one month, 6 three months, 7 six months, 0 everything.
pub(crate) fn filter_type(past_ms: i64) -> &'static str {
    let days = past_ms / 86_400_000;
    match days {
        ..=14 => "4",
        15..=31 => "5",
        32..=93 => "6",
        94..=186 => "7",
        _ => "0",
    }
}

/// Which changes a push carries.
#[derive(Debug)]
pub(crate) struct Commands {
    pub node: Node,
    pub count: usize,
}

impl Commands {
    pub fn new() -> Self {
        Self {
            node: Node::el("AirSync", "Commands"),
            count: 0,
        }
    }

    pub fn add(&mut self, client_id: &str, data: Node) {
        self.node.push(
            Node::el("AirSync", "Add")
                .with(Node::text("AirSync", "ClientId", client_id))
                .with(data),
        );
        self.count += 1;
    }

    pub fn change(&mut self, server_id: &str, data: Node) {
        self.node.push(
            Node::el("AirSync", "Change")
                .with(Node::text("AirSync", "ServerId", server_id))
                .with(data),
        );
        self.count += 1;
    }

    pub fn delete(&mut self, server_id: &str) {
        self.node
            .push(Node::el("AirSync", "Delete").with(Node::text("AirSync", "ServerId", server_id)));
        self.count += 1;
    }
}

/// A `Sync` request for one folder. With key `"0"` it is the initial request
/// (key and folder only); later ones say whether changes are wanted, how many
/// at a time and which window of history, and may carry commands.
pub(crate) fn request(
    folder: &str,
    key: &str,
    get_changes: bool,
    filter: &str,
    commands: Option<Commands>,
) -> Node {
    let mut collection = Node::el("AirSync", "Collection")
        .with(Node::text("AirSync", "SyncKey", key))
        .with(Node::text("AirSync", "CollectionId", folder));
    if key != "0" {
        collection.push(Node::text("AirSync", "DeletesAsMoves", "0"));
        collection.push(Node::text(
            "AirSync",
            "GetChanges",
            if get_changes { "1" } else { "0" },
        ));
        collection.push(Node::text("AirSync", "WindowSize", WINDOW_SIZE.to_string()));
        collection.push(
            Node::el("AirSync", "Options")
                .with(Node::text("AirSync", "FilterType", filter))
                .with(
                    Node::el("AirSyncBase", "BodyPreference")
                        .with(Node::text("AirSyncBase", "Type", "1"))
                        .with(Node::text("AirSyncBase", "TruncationSize", "51200")),
                ),
        );
        if let Some(commands) = commands.filter(|c| c.count > 0) {
            collection.push(commands.node);
        }
    }
    Node::el("AirSync", "Sync").with(Node::el("AirSync", "Collections").with(collection))
}

/// What the server said to one `Add`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddResult {
    pub client_id: String,
    pub server_id: String,
    pub status: String,
}

/// The answer to a `Sync` for one folder.
#[derive(Debug, Default)]
pub(crate) struct Reply {
    /// The status of the folder (or of the whole command when it failed
    /// as a whole): `"1"` is success.
    pub status: String,
    pub key: Option<String>,
    pub more: bool,
    pub adds: Vec<(String, Node)>,
    pub changes: Vec<(String, Node)>,
    pub deletes: Vec<String>,
    pub add_results: Vec<AddResult>,
    /// `(server id, status)` of changes and deletions the server answered.
    pub change_results: Vec<(String, String)>,
    pub delete_results: Vec<(String, String)>,
}

fn air<'a>(node: &'a Node, name: &str) -> Option<&'a str> {
    node.child_text("AirSync", name)
}

/// Read the answer. An empty answer (`None`) means nothing changed.
pub(crate) fn parse_reply(root: Option<&Node>) -> Result<Reply> {
    let Some(root) = root else {
        return Ok(Reply {
            status: "1".into(),
            ..Reply::default()
        });
    };
    if !root.is("AirSync", "Sync") {
        return Err(CoreError::Network(
            "The Sync answer is not a Sync document.".into(),
        ));
    }
    if let Some(status) = air(root, "Status").filter(|status| status.trim() != "1") {
        return Ok(Reply {
            status: status.trim().to_owned(),
            ..Reply::default()
        });
    }
    let Some(collection) = root
        .child("AirSync", "Collections")
        .and_then(|list| list.child("AirSync", "Collection"))
    else {
        return Ok(Reply {
            status: "1".into(),
            ..Reply::default()
        });
    };
    let mut reply = Reply {
        status: air(collection, "Status").unwrap_or("1").trim().to_owned(),
        key: air(collection, "SyncKey")
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty()),
        more: collection.child("AirSync", "MoreAvailable").is_some(),
        ..Reply::default()
    };
    let mut items = 0usize;
    if let Some(commands) = collection.child("AirSync", "Commands") {
        for command in &commands.children {
            items += 1;
            if items > MAX_ITEMS {
                return Err(CoreError::Network(
                    "The server sent too many calendar items at once.".into(),
                ));
            }
            let server_id = air(command, "ServerId").map(str::trim).unwrap_or("");
            if server_id.is_empty() || server_id.len() > 256 {
                continue;
            }
            let data = command.child("AirSync", "ApplicationData");
            if command.is("AirSync", "Add") {
                if let Some(data) = data {
                    reply.adds.push((server_id.to_owned(), data.clone()));
                }
            } else if command.is("AirSync", "Change") {
                if let Some(data) = data {
                    reply.changes.push((server_id.to_owned(), data.clone()));
                }
            } else if command.is("AirSync", "Delete") || command.is("AirSync", "SoftDelete") {
                reply.deletes.push(server_id.to_owned());
            }
        }
    }
    if let Some(responses) = collection.child("AirSync", "Responses") {
        for response in responses.children.iter().take(MAX_ITEMS) {
            let status = air(response, "Status").unwrap_or("1").trim().to_owned();
            let server_id = air(response, "ServerId").unwrap_or("").trim().to_owned();
            if response.is("AirSync", "Add") {
                reply.add_results.push(AddResult {
                    client_id: air(response, "ClientId").unwrap_or("").trim().to_owned(),
                    server_id,
                    status,
                });
            } else if response.is("AirSync", "Change") {
                reply.change_results.push((server_id, status));
            } else if response.is("AirSync", "Delete") {
                reply.delete_results.push((server_id, status));
            }
        }
    }
    Ok(reply)
}

/// A status the person can read.
pub(crate) fn status_text(status: &str) -> String {
    match status {
        "3" => "The server did not know the synchronization key.".into(),
        "4" => "The server could not read the request (protocol error).".into(),
        "5" => "The server had an error; try again later.".into(),
        "6" => "The server could not convert the item.".into(),
        "7" => "The item was changed on the server as well.".into(),
        "8" => "The item is no longer on the server.".into(),
        "12" => "The folder list changed on the server.".into(),
        "14" => "The server did not accept the request parameters.".into(),
        "15" => "The server asked for a shorter wait.".into(),
        "16" => "The server could not finish the request.".into(),
        other => format!("The server answered with status {other}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filter_covers_the_history_that_was_asked_for() {
        assert_eq!(filter_type(7 * 86_400_000), "4");
        assert_eq!(filter_type(30 * 86_400_000), "5");
        assert_eq!(filter_type(90 * 86_400_000), "6");
        assert_eq!(filter_type(180 * 86_400_000), "7");
        assert_eq!(filter_type(400 * 86_400_000), "0");
    }

    #[test]
    fn the_initial_request_is_only_the_key_and_the_folder() {
        let node = request("9", "0", true, "6", None);
        let collection = node
            .child("AirSync", "Collections")
            .unwrap()
            .child("AirSync", "Collection")
            .unwrap();
        assert_eq!(collection.child_text("AirSync", "SyncKey"), Some("0"));
        assert!(collection.child("AirSync", "GetChanges").is_none());
        assert!(collection.child("AirSync", "Options").is_none());
    }

    #[test]
    fn a_later_request_carries_the_window_and_the_commands() {
        let mut commands = Commands::new();
        commands.delete("9:4");
        let node = request("9", "7", false, "6", Some(commands));
        let collection = node
            .child("AirSync", "Collections")
            .unwrap()
            .child("AirSync", "Collection")
            .unwrap();
        assert_eq!(collection.child_text("AirSync", "GetChanges"), Some("0"));
        assert_eq!(collection.child_text("AirSync", "WindowSize"), Some("100"));
        let options = collection.child("AirSync", "Options").unwrap();
        assert_eq!(options.child_text("AirSync", "FilterType"), Some("6"));
        assert!(
            collection
                .child("AirSync", "Commands")
                .unwrap()
                .child("AirSync", "Delete")
                .is_some()
        );
    }

    #[test]
    fn an_answer_is_split_into_items_and_results() {
        let data = Node::el("AirSync", "ApplicationData");
        let root = Node::el("AirSync", "Sync").with(
            Node::el("AirSync", "Collections").with(
                Node::el("AirSync", "Collection")
                    .with(Node::text("AirSync", "SyncKey", "5"))
                    .with(Node::text("AirSync", "CollectionId", "9"))
                    .with(Node::text("AirSync", "Status", "1"))
                    .with(Node::el("AirSync", "MoreAvailable"))
                    .with(
                        Node::el("AirSync", "Commands")
                            .with(
                                Node::el("AirSync", "Add")
                                    .with(Node::text("AirSync", "ServerId", "9:1"))
                                    .with(data.clone()),
                            )
                            .with(
                                Node::el("AirSync", "Change")
                                    .with(Node::text("AirSync", "ServerId", "9:2"))
                                    .with(data),
                            )
                            .with(
                                Node::el("AirSync", "Delete")
                                    .with(Node::text("AirSync", "ServerId", "9:3")),
                            ),
                    )
                    .with(
                        Node::el("AirSync", "Responses")
                            .with(
                                Node::el("AirSync", "Add")
                                    .with(Node::text("AirSync", "ClientId", "c1"))
                                    .with(Node::text("AirSync", "ServerId", "9:8"))
                                    .with(Node::text("AirSync", "Status", "1")),
                            )
                            .with(
                                Node::el("AirSync", "Change")
                                    .with(Node::text("AirSync", "ServerId", "9:2"))
                                    .with(Node::text("AirSync", "Status", "7")),
                            ),
                    ),
            ),
        );
        let reply = parse_reply(Some(&root)).unwrap();
        assert_eq!(reply.status, "1");
        assert_eq!(reply.key.as_deref(), Some("5"));
        assert!(reply.more);
        assert_eq!(reply.adds.len(), 1);
        assert_eq!(reply.changes[0].0, "9:2");
        assert_eq!(reply.deletes, vec!["9:3"]);
        assert_eq!(reply.add_results[0].server_id, "9:8");
        assert_eq!(reply.change_results, vec![("9:2".into(), "7".into())]);
    }

    #[test]
    fn an_empty_answer_means_no_change_and_a_failed_command_names_its_status() {
        let reply = parse_reply(None).unwrap();
        assert_eq!(reply.status, "1");
        assert!(reply.key.is_none());
        let failed = Node::el("AirSync", "Sync").with(Node::text("AirSync", "Status", "12"));
        assert_eq!(parse_reply(Some(&failed)).unwrap().status, "12");
        assert!(parse_reply(Some(&Node::el("FolderHierarchy", "FolderSync"))).is_err());
    }
}
