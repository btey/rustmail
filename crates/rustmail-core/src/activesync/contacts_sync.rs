//! Contacts of an ActiveSync account: every contact folder of the server is an
//! address book (`eas:<folder id>`), each contact an object whose vCard is
//! made from the server's fields, and the first e-mail address keys the
//! unified contact, exactly like the Microsoft 365 and CardDAV contacts (the
//! same tables, the same revision rule for edits made while a push is on the
//! way).
//!
//! One pass per folder: pull (`Sync` with `GetChanges`, windows of 100 until
//! `MoreAvailable` ends), then push what was changed here (`Sync` with
//! `Add`, `Change` and `Delete` commands). ActiveSync has no per-item ETag,
//! so a conflict is found while pulling: when the server sends a contact that
//! was also edited here and not yet sent, the server's version wins and the
//! local edit is saved on the server as a second contact named
//! "<name> (your edit)" (without an address; the address goes into its
//! notes), and a notice tells the user. A contact changed here but deleted on
//! the server is created again; one deleted here is removed from the server.

use super::contacts::{Changed, EasContact, application_data};
use super::session::Session;
use super::store::{self, FolderRow};
use super::wbxml::Node;
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::events::CoreEvent;
use crate::models::{AccountConfig, ContactRecord, now_ms};
use crate::sync::engine::SyncCtx;
use std::collections::HashSet;

/// Items asked for in one window.
const WINDOW: usize = 100;
/// Most windows one pull may read (a bound against a server that never ends).
const MAX_PAGES: usize = 2_000;
/// Most commands sent in one push.
const MAX_COMMANDS: usize = 100;
const MAX_FOLDERS: usize = 200;

/// The folder types that hold contacts: the default folder and the others.
fn is_contact_folder(folder: &FolderRow) -> bool {
    matches!(folder.folder_type, 9 | 14)
}

/// Protocol versions that still want `Class` in a collection.
fn wants_class(version: &str) -> bool {
    matches!(version, "2.5" | "12.0")
}

fn book_url(folder_id: &str) -> String {
    format!("eas:{folder_id}")
}

/// Sync every contact folder of the account. A failure that is not about the
/// sign-in or the connection is logged and leaves mail and the other folders
/// alone.
pub(crate) async fn run(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
) -> Result<()> {
    match sync_all(ctx, config, session).await {
        Err(error @ (CoreError::NeedsReauth | CoreError::Auth(_) | CoreError::Offline)) => {
            Err(error)
        }
        Err(error) => {
            tracing::warn!(account_id = config.id, %error, "activesync contacts not synced");
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

async fn sync_all(ctx: &SyncCtx, config: &AccountConfig, session: &mut Session) -> Result<()> {
    let account_id = config.id;
    let folders: Vec<FolderRow> = session
        .folders()
        .await?
        .into_iter()
        .filter(is_contact_folder)
        .collect();
    if folders.len() > MAX_FOLDERS {
        return Err(CoreError::Network(
            "the server lists too many contact folders".into(),
        ));
    }
    let books = register_books(ctx, account_id, &folders).await?;
    let mut changed = false;
    for (book_id, folder) in books {
        match sync_folder(ctx, session, account_id, book_id, &folder).await {
            Ok(did) => changed |= did,
            Err(error @ (CoreError::NeedsReauth | CoreError::Auth(_) | CoreError::Offline)) => {
                return Err(error);
            }
            Err(error) => {
                tracing::warn!(account_id, folder = %folder.display_name, %error,
                    "activesync contact folder not synced");
            }
        }
    }
    if changed {
        ctx.bus.emit(CoreEvent::ContactsUpdated { account_id });
    }
    Ok(())
}

/// One address book per contact folder; books of folders that are gone are
/// removed (their contacts stay as local ones).
async fn register_books(
    ctx: &SyncCtx,
    account_id: i64,
    folders: &[FolderRow],
) -> Result<Vec<(i64, FolderRow)>> {
    let listed = folders.to_vec();
    ctx.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let mut out = Vec::new();
            let mut urls = HashSet::new();
            // The default contacts folder (type 9) is the default book.
            let mut ordered = listed;
            ordered.sort_by_key(|folder| (folder.folder_type != 9, folder.display_name.clone()));
            let mut first = None;
            for folder in ordered {
                let url = book_url(&folder.server_id);
                // A folder the server refused writes to stays read only.
                let refused: bool = tx
                    .query_row(
                        "SELECT read_only FROM carddav_addressbooks WHERE account_id=?1 AND url=?2",
                        rusqlite::params![account_id, url],
                        |row| row.get(0),
                    )
                    .unwrap_or(false);
                let name = if folder.display_name.is_empty() {
                    "Contacts"
                } else {
                    folder.display_name.as_str()
                };
                let id =
                    repo::carddav::upsert_addressbook(&tx, account_id, &url, Some(name), refused)?;
                first.get_or_insert(id);
                urls.insert(url);
                out.push((id, folder));
            }
            repo::carddav::retain_addressbooks(&tx, account_id, &urls)?;
            if let Some(id) = first {
                repo::carddav::ensure_default(&tx, account_id, id)?;
            }
            tx.commit()?;
            Ok(out)
        })
        .await
}

// ------------------------------------------------------------------ requests

fn sync_request(
    version: &str,
    folder_id: &str,
    key: &str,
    get_changes: Option<bool>,
    commands: Option<Node>,
) -> Node {
    let mut collection = Node::el("AirSync", "Collection");
    if wants_class(version) {
        collection.push(Node::text("AirSync", "Class", "Contacts"));
    }
    collection.push(Node::text("AirSync", "SyncKey", key));
    collection.push(Node::text("AirSync", "CollectionId", folder_id));
    if let Some(get) = get_changes {
        collection.push(Node::text(
            "AirSync",
            "GetChanges",
            if get { "1" } else { "0" },
        ));
        if get {
            collection.push(Node::text("AirSync", "WindowSize", WINDOW.to_string()));
            // Notes come as plain text in `AirSyncBase:Body` (12.0 and later).
            if !matches!(version, "2.5") {
                collection.push(
                    Node::el("AirSync", "Options").with(
                        Node::el("AirSyncBase", "BodyPreference")
                            .with(Node::text("AirSyncBase", "Type", "1"))
                            .with(Node::text("AirSyncBase", "TruncationSize", "65536")),
                    ),
                );
            }
        }
    }
    if let Some(commands) = commands {
        collection.push(commands);
    }
    Node::el("AirSync", "Sync").with(Node::el("AirSync", "Collections").with(collection))
}

/// What the answer to a `Sync` says about the one collection.
struct Answer<'a> {
    status: String,
    key: Option<String>,
    more: bool,
    commands: Option<&'a Node>,
    responses: Option<&'a Node>,
}

fn read_answer(answer: &Node) -> Result<Answer<'_>> {
    if !answer.is("AirSync", "Sync") {
        return Err(CoreError::Network(
            "The Sync answer is not a Sync document.".into(),
        ));
    }
    if let Some(status) = answer.child_text("AirSync", "Status")
        && status != "1"
    {
        return Err(CoreError::Network(format!(
            "The server refused the contact sync (Sync status {status})."
        )));
    }
    let collection = answer
        .child("AirSync", "Collections")
        .and_then(|collections| collections.child("AirSync", "Collection"))
        .ok_or_else(|| CoreError::Network("The Sync answer names no collection.".into()))?;
    Ok(Answer {
        status: collection
            .child_text("AirSync", "Status")
            .unwrap_or("")
            .to_owned(),
        key: collection
            .child_text("AirSync", "SyncKey")
            .filter(|key| !key.is_empty())
            .map(str::to_owned),
        more: collection.child("AirSync", "MoreAvailable").is_some(),
        commands: collection.child("AirSync", "Commands"),
        responses: collection.child("AirSync", "Responses"),
    })
}

fn status_error(status: &str) -> CoreError {
    CoreError::Network(match status {
        "12" => "The server changed its folder list; the folders are read again next time.".into(),
        "5" | "16" => "The server could not sync the contacts now; it will try again.".into(),
        other => format!(
            "The server could not sync the contacts (collection status {}).",
            if other.is_empty() { "?" } else { other }
        ),
    })
}

// ----------------------------------------------------------------------- pull

struct Conflict {
    href: String,
    server: ContactRecord,
    local: ContactRecord,
}

enum Item {
    Upsert {
        href: String,
        contact: Box<EasContact>,
    },
    Remove {
        href: String,
    },
}

fn items_of(commands: &Node) -> Vec<Item> {
    let mut items = Vec::new();
    for command in &commands.children {
        let add = command.is("AirSync", "Add");
        let change = command.is("AirSync", "Change");
        let remove = command.is("AirSync", "Delete") || command.is("AirSync", "SoftDelete");
        if !(add || change || remove) {
            continue;
        }
        let Some(href) = command
            .child_text("AirSync", "ServerId")
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.len() <= 256)
        else {
            continue;
        };
        if remove {
            items.push(Item::Remove {
                href: href.to_owned(),
            });
        } else if let Some(data) = command.child("AirSync", "ApplicationData") {
            items.push(Item::Upsert {
                href: href.to_owned(),
                contact: Box::new(EasContact::from_node(data)),
            });
        }
    }
    items
}

struct ObjectState {
    contact_id: Option<i64>,
    dirty: bool,
    deleted: bool,
}

fn object_state(
    conn: &rusqlite::Connection,
    book_id: i64,
    href: &str,
) -> Result<Option<ObjectState>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row(
            "SELECT contact_id,dirty,deleted FROM carddav_objects WHERE addressbook_id=?1 AND href=?2",
            rusqlite::params![book_id, href],
            |row| {
                Ok(ObjectState {
                    contact_id: row.get(0)?,
                    dirty: row.get::<_, i64>(1)? != 0,
                    deleted: row.get::<_, i64>(2)? != 0,
                })
            },
        )
        .optional()?)
}

/// The contact record behind a DAV object.
fn object_contact(conn: &rusqlite::Connection, object_id: i64) -> Result<Option<ContactRecord>> {
    use rusqlite::OptionalExtension;
    let contact_id: Option<i64> = conn
        .query_row(
            "SELECT contact_id FROM carddav_objects WHERE id=?1",
            [object_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    match contact_id {
        Some(id) => repo::carddav::contact(conn, id),
        None => Ok(None),
    }
}

fn uid_of(href: &str) -> String {
    format!("eas-{href}")
}

/// Store a server contact: mapped when it has an address, else remembered.
fn apply_contact(
    conn: &rusqlite::Connection,
    account_id: i64,
    book_id: i64,
    href: &str,
    record: Option<&ContactRecord>,
) -> Result<()> {
    match record {
        Some(record) => {
            let vcard = crate::carddav::vcard::serialize(record, &uid_of(href));
            repo::carddav::upsert_remote(conn, account_id, book_id, href, None, &vcard, record)
        }
        None => repo::carddav::upsert_unmapped_remote(conn, book_id, href, None, ""),
    }
}

/// Everything a pull read from the server in one folder.
struct Pulled {
    changed: bool,
    conflicts: Vec<Conflict>,
}

async fn pull(
    ctx: &SyncCtx,
    session: &mut Session,
    account_id: i64,
    book_id: i64,
    folder: &FolderRow,
    key: &mut String,
) -> Result<Pulled> {
    let mut pulled = Pulled {
        changed: false,
        conflicts: Vec::new(),
    };
    // After the server lost our key everything is listed again; whatever it
    // no longer lists is gone.
    let mut reload: Option<HashSet<String>> = None;
    let mut resets = 0;
    for _ in 0..MAX_PAGES {
        let version = session.client.version().to_owned();
        let request = sync_request(
            &version,
            &folder.server_id,
            key,
            (key != "0").then_some(true),
            None,
        );
        let Some(answer) = session.run("Sync", Some(&request)).await? else {
            break;
        };
        let read = read_answer(&answer)?;
        match read.status.as_str() {
            "1" => {}
            // The key is not known: start again from "0".
            "3" if resets == 0 => {
                resets += 1;
                *key = "0".into();
                reload = Some(HashSet::new());
                let (acc, id) = (account_id, folder.server_id.clone());
                ctx.db
                    .write(move |conn| store::save_folder_key(conn, acc, &id, "0"))
                    .await?;
                continue;
            }
            other => return Err(status_error(other)),
        }
        let new_key = read
            .key
            .clone()
            .ok_or_else(|| CoreError::Network("The Sync answer has no sync key.".into()))?;
        let items = read.commands.map(items_of).unwrap_or_default();
        let more = read.more;
        let count = items.len();
        let folder_id = folder.server_id.clone();
        let stored_key = new_key.clone();
        let mut seen = reload.take();
        let (conflicts, seen) = ctx
            .db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let mut conflicts = Vec::new();
                for item in &items {
                    match item {
                        Item::Remove { href } => {
                            repo::carddav::remove_pulled_remote(&tx, book_id, href)?;
                        }
                        Item::Upsert { href, contact } => {
                            if let Some(seen) = seen.as_mut() {
                                seen.insert(href.clone());
                            }
                            let record = (**contact).clone().into_record();
                            match object_state(&tx, book_id, href)? {
                                // A delete pending here wins over a server change.
                                Some(state) if state.dirty && state.deleted => {}
                                // Edited here and on the server: the server's
                                // version wins, the local one is kept as a copy.
                                Some(state) if state.dirty && state.contact_id.is_some() => {
                                    let local = state
                                        .contact_id
                                        .map(|id| repo::carddav::contact(&tx, id))
                                        .transpose()?
                                        .flatten();
                                    match (record, local) {
                                        (Some(server), Some(local)) => {
                                            conflicts.push(Conflict {
                                                href: href.clone(),
                                                server,
                                                local,
                                            });
                                        }
                                        (record, _) => {
                                            apply_contact(
                                                &tx,
                                                account_id,
                                                book_id,
                                                href,
                                                record.as_ref(),
                                            )?;
                                        }
                                    }
                                }
                                _ => {
                                    apply_contact(&tx, account_id, book_id, href, record.as_ref())?
                                }
                            }
                        }
                    }
                }
                store::save_folder_key(&tx, account_id, &folder_id, &stored_key)?;
                repo::carddav::set_sync_state(&tx, book_id, None, None, now_ms())?;
                tx.commit()?;
                Ok((conflicts, seen))
            })
            .await?;
        pulled.changed |= count > 0;
        pulled.conflicts.extend(conflicts);
        // The first answer to key "0" only hands out a key; the items follow.
        let initial = key == "0";
        *key = new_key;
        reload = seen;
        if !initial && !more {
            break;
        }
    }
    if let Some(seen) = reload {
        let removed = forget_unlisted(ctx, book_id, seen).await?;
        pulled.changed |= removed;
    }
    Ok(pulled)
}

/// After a full re-listing: drop the objects the server no longer has (those
/// with an edit pending here stay and are sent again).
async fn forget_unlisted(ctx: &SyncCtx, book_id: i64, seen: HashSet<String>) -> Result<bool> {
    ctx.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let mut removed = false;
            for (href, _) in repo::carddav::object_etags(&tx, book_id)? {
                if !seen.contains(&href) {
                    removed |= repo::carddav::remove_pulled_remote(&tx, book_id, &href)?;
                }
            }
            tx.commit()?;
            Ok(removed)
        })
        .await
}

// ----------------------------------------------------------------------- push

enum Command {
    Add {
        client_id: String,
        object: Option<(i64, i64)>,
        data: Node,
    },
    Change {
        href: String,
        id: i64,
        revision: i64,
        data: Node,
    },
    Delete {
        href: String,
        id: i64,
    },
}

/// An `Add` without the empty elements (a server may refuse them).
fn strip_empty(mut data: Node) -> Node {
    data.children
        .retain(|child| child.value != super::wbxml::Value::None || !child.children.is_empty());
    data
}

/// What a push achieved.
struct Pushed {
    changed: bool,
    /// Whether the extra copies (conflicts) reached the server.
    copies_sent: bool,
}

async fn push(
    ctx: &SyncCtx,
    session: &mut Session,
    account_id: i64,
    book_id: i64,
    folder: &FolderRow,
    key: &mut String,
    copies: &[ContactRecord],
) -> Result<Pushed> {
    let mut pushed = Pushed {
        changed: false,
        copies_sent: copies.is_empty(),
    };
    if key == "0" {
        return Ok(pushed);
    }
    let (objects, records) = ctx
        .db
        .read(move |conn| {
            let objects: Vec<_> = repo::carddav::dirty_objects(conn, account_id)?
                .into_iter()
                .filter(|object| object.addressbook_id == book_id)
                .take(MAX_COMMANDS)
                .collect();
            let mut records = Vec::new();
            for object in &objects {
                let record = match object.contact_id {
                    Some(id) => repo::carddav::contact(conn, id)?,
                    None => None,
                };
                records.push(record);
            }
            Ok((objects, records))
        })
        .await?;
    let mut commands: Vec<Command> = Vec::new();
    let mut local_only = Vec::new();
    for (object, record) in objects.into_iter().zip(records) {
        if object.deleted {
            if object.remote_exists {
                commands.push(Command::Delete {
                    href: object.href,
                    id: object.id,
                });
            } else {
                local_only.push(object.id);
            }
            continue;
        }
        let Some(record) = record else { continue };
        if !object.remote_exists {
            commands.push(Command::Add {
                client_id: format!("rm{}", object.id),
                object: Some((object.id, object.revision)),
                data: strip_empty(application_data(&record, Changed::ALL)),
            });
            continue;
        }
        let base = crate::carddav::vcard::parse(&object.vcard_raw).ok();
        let changed = Changed::between(base.as_ref(), &record);
        if !changed.any() {
            // Nothing the server shows differs: only the bookkeeping.
            let (id, revision) = (object.id, object.revision);
            let vcard = crate::carddav::vcard::serialize(&record, &uid_of(&object.href));
            ctx.db
                .write(move |conn| repo::carddav::clear_dirty(conn, id, None, &vcard, revision))
                .await?;
            continue;
        }
        commands.push(Command::Change {
            href: object.href,
            id: object.id,
            revision: object.revision,
            data: application_data(&record, changed),
        });
    }
    if !local_only.is_empty() {
        ctx.db
            .write(move |conn| {
                for id in local_only {
                    repo::carddav::delete_object(conn, id)?;
                }
                Ok(())
            })
            .await?;
    }
    for (index, copy) in copies.iter().enumerate() {
        commands.push(Command::Add {
            client_id: format!("cp{index}"),
            object: None,
            data: strip_empty(application_data(copy, Changed::ALL)),
        });
    }
    if commands.is_empty() {
        pushed.copies_sent = true;
        return Ok(pushed);
    }
    commands.truncate(MAX_COMMANDS + copies.len());
    let mut node = Node::el("AirSync", "Commands");
    for command in &commands {
        node.push(match command {
            Command::Add {
                client_id, data, ..
            } => Node::el("AirSync", "Add")
                .with(Node::text("AirSync", "ClientId", client_id.clone()))
                .with(data.clone()),
            Command::Change { href, data, .. } => Node::el("AirSync", "Change")
                .with(Node::text("AirSync", "ServerId", href.clone()))
                .with(data.clone()),
            Command::Delete { href, .. } => {
                Node::el("AirSync", "Delete").with(Node::text("AirSync", "ServerId", href.clone()))
            }
        });
    }
    let version = session.client.version().to_owned();
    let request = sync_request(&version, &folder.server_id, key, Some(false), Some(node));
    let answer = session.run("Sync", Some(&request)).await?.ok_or_else(|| {
        CoreError::Network("The server sent an empty answer to the contact changes.".into())
    })?;
    let read = read_answer(&answer)?;
    if read.status == "3" {
        // The server lost the key: read everything again next time.
        let (acc, id) = (account_id, folder.server_id.clone());
        ctx.db
            .write(move |conn| store::save_folder_key(conn, acc, &id, "0"))
            .await?;
        *key = "0".into();
    }
    if read.status != "1" {
        return Err(status_error(&read.status));
    }
    let new_key = read
        .key
        .clone()
        .ok_or_else(|| CoreError::Network("The Sync answer has no sync key.".into()))?;
    // Statuses of each command, by client id or server id.
    let mut added: std::collections::HashMap<String, (String, String)> = Default::default();
    let mut status_of: std::collections::HashMap<String, String> = Default::default();
    if let Some(responses) = read.responses {
        for response in &responses.children {
            let status = response
                .child_text("AirSync", "Status")
                .unwrap_or("1")
                .to_owned();
            if response.is("AirSync", "Add") {
                if let Some(client_id) = response.child_text("AirSync", "ClientId") {
                    added.insert(
                        client_id.to_owned(),
                        (
                            response
                                .child_text("AirSync", "ServerId")
                                .unwrap_or("")
                                .to_owned(),
                            status,
                        ),
                    );
                }
            } else if let Some(server_id) = response.child_text("AirSync", "ServerId") {
                status_of.insert(server_id.to_owned(), status);
            }
        }
    }
    let copies_ok = commands
        .iter()
        .filter_map(|command| match command {
            Command::Add {
                client_id,
                object: None,
                ..
            } => Some(client_id.clone()),
            _ => None,
        })
        .all(|client_id| {
            added
                .get(&client_id)
                .is_some_and(|(_, status)| status == "1")
        });
    let folder_id = folder.server_id.clone();
    let stored_key = new_key.clone();
    let sent = commands.len();
    let failures = ctx
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let mut failures = 0usize;
            for command in &commands {
                match command {
                    Command::Add { client_id, object: Some((id, revision)), .. } => {
                        match added.get(client_id) {
                            Some((server_id, status)) if status == "1" && !server_id.is_empty() => {
                                let record = object_contact(&tx, *id)?;
                                let vcard = record
                                    .as_ref()
                                    .map(|record| {
                                        crate::carddav::vcard::serialize(record, &uid_of(server_id))
                                    })
                                    .unwrap_or_default();
                                tx.execute(
                                    "UPDATE carddav_objects SET href=?2,etag=NULL,vcard_raw=?3,
                                       remote_exists=1,
                                       dirty=CASE WHEN revision=?4 THEN 0 ELSE dirty END WHERE id=?1",
                                    rusqlite::params![id, server_id, vcard, revision],
                                )?;
                            }
                            _ => failures += 1,
                        }
                    }
                    Command::Add { .. } => {}
                    Command::Change { href, id, revision, .. } => {
                        match status_of.get(href).map(String::as_str).unwrap_or("1") {
                            "1" => {
                                if let Some(record) = object_contact(&tx, *id)? {
                                    let vcard = crate::carddav::vcard::serialize(&record, &uid_of(href));
                                    repo::carddav::clear_dirty(&tx, *id, None, &vcard, *revision)?;
                                }
                            }
                            // Gone on the server: create it again next time.
                            "8" => {
                                tx.execute(
                                    "UPDATE carddav_objects SET remote_exists=0,etag=NULL WHERE id=?1",
                                    [id],
                                )?;
                            }
                            // Changed there meanwhile: the pull handles it.
                            _ => failures += 1,
                        }
                    }
                    Command::Delete { href, id } => {
                        match status_of.get(href).map(String::as_str).unwrap_or("1") {
                            "1" | "8" => repo::carddav::delete_object(&tx, *id)?,
                            _ => failures += 1,
                        }
                    }
                }
            }
            store::save_folder_key(&tx, account_id, &folder_id, &stored_key)?;
            tx.commit()?;
            Ok(failures)
        })
        .await?;
    if failures > 0 {
        tracing::warn!(
            account_id,
            failures,
            sent,
            "activesync: some contact changes were refused"
        );
    }
    *key = new_key;
    pushed.changed = sent > 0;
    pushed.copies_sent = copies_ok;
    Ok(pushed)
}

// ---------------------------------------------------------------- one folder

async fn sync_folder(
    ctx: &SyncCtx,
    session: &mut Session,
    account_id: i64,
    book_id: i64,
    folder: &FolderRow,
) -> Result<bool> {
    let mut key = folder.sync_key.clone();
    let mut pulled = pull(ctx, session, account_id, book_id, folder, &mut key).await?;
    let conflicts = std::mem::take(&mut pulled.conflicts);
    let copies: Vec<ContactRecord> = conflicts.iter().map(|c| edit_copy(&c.local)).collect();
    let pushed = push(ctx, session, account_id, book_id, folder, &mut key, &copies).await?;
    let mut changed = pulled.changed || pushed.changed;
    if !conflicts.is_empty() && pushed.copies_sent {
        // The edits are safe on the server: take the server's versions.
        let names: Vec<String> = conflicts.iter().map(|c| c.local.name.clone()).collect();
        ctx.db
            .write(move |conn| {
                let tx = conn.transaction()?;
                for conflict in &conflicts {
                    apply_contact(
                        &tx,
                        account_id,
                        book_id,
                        &conflict.href,
                        Some(&conflict.server),
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        for name in names {
            ctx.bus.emit(CoreEvent::Notice {
                account_id,
                message: format!(
                    "{name} was changed here and on the server. The server's version was kept and your edit was saved as \"{name} (your edit)\"."
                ),
            });
        }
        changed = true;
    }
    Ok(changed)
}

/// The local edit of a contact the server changed too, as a contact of its
/// own: no address (which keys the first contact), the address in the notes.
fn edit_copy(local: &ContactRecord) -> ContactRecord {
    let mut copy = local.clone();
    copy.id = 0;
    copy.name = format!("{} (your edit)", local.name);
    copy.notes = format!(
        "{}\nThis is your edit of {}: the contact was also changed on the server, whose version was kept.",
        local.notes, local.email
    )
    .trim()
    .to_owned();
    copy.email.clear();
    copy.extras.emails.clear();
    copy.extras.photo = None;
    copy.has_photo = false;
    copy
}
