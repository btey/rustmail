//! The tasks part of the fake EAS server: `Sync` of task folders (types 7
//! and 15) with the same key, window and client-command rules as the contacts
//! folders (`eas_server_contacts.rs`, whose books hold the items), and
//! builders for task items. Everything is in memory.
//!
//! The shared server calls [`handle`] before its own dispatch; it answers only
//! for `Sync` of a task folder and returns `None` for anything else.

#![allow(dead_code)]

use super::{Reply, State};
use rustmail_core::activesync::wbxml::Node;

/// The `ApplicationData` of a task with a title.
pub fn task(subject: &str) -> Node {
    Node::el("AirSync", "ApplicationData").with(Node::text("Tasks", "Subject", subject))
}

/// `data` with one more `Tasks` field (or the same field replaced).
pub fn with_field(data: Node, name: &str, value: &str) -> Node {
    super::eas_server_contacts::with_field(data, "Tasks", name, value)
}

/// `data` with plain-text notes.
pub fn with_notes(mut data: Node, notes: &str) -> Node {
    data.push(
        Node::el("AirSyncBase", "Body")
            .with(Node::text("AirSyncBase", "Type", "1"))
            .with(Node::text("AirSyncBase", "Data", notes)),
    );
    data
}

/// Answer a tasks request, or `None` when it is not one.
pub(super) fn handle(state: &mut State, command: &str, document: Option<&Node>) -> Option<Reply> {
    if command != "Sync" {
        return None;
    }
    let collection = document?
        .child("AirSync", "Collections")?
        .child("AirSync", "Collection")?;
    let folder = collection.child_text("AirSync", "CollectionId")?.to_owned();
    let is_tasks = state
        .folders
        .iter()
        .any(|known| known.id == folder && matches!(known.kind, 7 | 15));
    is_tasks.then(|| super::eas_server_contacts::sync_folder(state, &folder, collection))
}
