//! Mail of an ActiveSync account: reading each folder with `Sync` (headers,
//! flags, bodies, deletions) and storing it like any cached mail.
//!
//! Each folder has its own `SyncKey`. A page of changes is stored together
//! with its new key in one transaction, so a crash never leaves a key without
//! its changes (the server repeats the last answer for the old key). A message
//! with a change still waiting in the action queue keeps its local state until
//! the change has been sent (the server wins afterwards).
//!
//! Bodies are asked for as MIME (`BodyPreference` type 4) cut at
//! [`BODY_TRUNCATION`] bytes. A message that is longer is read whole with
//! `ItemOperations Fetch` (up to [`MAX_FULL_FETCHES`] per cycle); when that is
//! not possible the cut text is kept, `body_state` stays `none`, and opening
//! the message asks for the rest (see `mail_actions::fetch_full_body`). A
//! server without MIME gets HTML or plain text and its attachments fetched one
//! by one and the message is rebuilt (`rebuild`).

use super::folders::{self, MailFolder};
use super::rebuild;
use super::session::Session;
use super::store;
use super::wbxml::Node;
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::events::CoreEvent;
use crate::local::scan::{FlagSet, ParsedMessage, insert_parsed};
use crate::models::{AccountConfig, MailHistory, now_ms, roles};
use crate::sync::engine::SyncCtx;
use rusqlite::{OptionalExtension, params};
use std::collections::HashSet;

/// Items asked for per `Sync` page (the protocol allows up to 512).
pub const WINDOW_SIZE: u32 = 100;
/// Pages read per folder in one cycle; a longer folder goes on next time.
const MAX_PAGES: usize = 40;
/// The longest body part asked for in a `Sync` answer; longer messages are
/// fetched whole.
pub const BODY_TRUNCATION: u32 = 256 * 1024;
/// Whole-message fetches (`ItemOperations`) in one cycle.
const MAX_FULL_FETCHES: usize = 100;
/// Attachments fetched for one message on a server without MIME, and the
/// largest one fetched.
const MAX_REBUILT_ATTACHMENTS: usize = 20;
const MAX_REBUILT_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;
const MONTH_MS: i64 = 30 * 86_400_000;
const DAY_MS: i64 = 86_400_000;

/// The note at the end of a message that was cut and could not be read whole.
pub const CUT_NOTE: &str =
    "\n\n[This message is longer than Rustmail reads at first; the rest stays on the server.]";

#[derive(Debug, Clone, Default)]
pub(crate) struct Body {
    /// 1 plain text, 2 HTML, 3 RTF, 4 MIME.
    pub kind: u8,
    pub data: Vec<u8>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AttachmentRef {
    pub name: String,
    pub file_reference: String,
    pub size: u64,
    pub inline: bool,
    pub content_id: Option<String>,
}

/// What `Sync` says about one item. A `Change` carries only what changed.
#[derive(Debug, Clone, Default)]
pub(crate) struct Item {
    pub server_id: String,
    pub read: Option<bool>,
    pub flagged: Option<bool>,
    pub received_ms: Option<i64>,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub reply_to: String,
    pub subject: String,
    /// `Email:Importance`: 0 low, 1 normal, 2 high.
    pub importance: crate::mime::MailImportance,
    pub body: Option<Body>,
    pub attachments: Vec<AttachmentRef>,
}

fn parse_date(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|date| date.timestamp_millis())
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(
                text.trim().trim_end_matches('Z'),
                "%Y%m%dT%H%M%S",
            )
            .ok()
            .map(|date| date.and_utc().timestamp_millis())
        })
}

/// Read the item fields out of an `ApplicationData` (or `Properties`) element.
/// The body is moved out of `data`, not copied: during a first sync each page
/// carries up to 100 bodies, and a copy kept them twice until the tree was
/// dropped.
pub(crate) fn parse_item(server_id: &str, data: &mut Node) -> Item {
    let text = |name: &str| {
        data.child_text("Email", name)
            .map(str::trim)
            .unwrap_or("")
            .chars()
            .take(8192)
            .collect::<String>()
    };
    let mut item = Item {
        server_id: server_id.to_owned(),
        read: data
            .child_text("Email", "Read")
            .map(|value| value.trim() == "1"),
        received_ms: data
            .child_text("Email", "DateReceived")
            .and_then(parse_date),
        from: text("From"),
        to: text("To"),
        cc: text("Cc"),
        reply_to: text("ReplyTo"),
        importance: match data.child_text("Email", "Importance").map(str::trim) {
            Some("2") => crate::mime::MailImportance::High,
            Some("0") => crate::mime::MailImportance::Low,
            _ => crate::mime::MailImportance::Normal,
        },
        subject: data
            .child_text("Email", "Subject")
            .unwrap_or("")
            .chars()
            .take(2048)
            .collect(),
        ..Item::default()
    };
    if let Some(flag) = data.child("Email", "Flag") {
        item.flagged = Some(flag.child_text("Email", "FlagStatus").map(str::trim) == Some("2"));
    }
    if let Some(body) = data.child_mut("AirSyncBase", "Body") {
        let kind = body
            .child_text("AirSyncBase", "Type")
            .and_then(|value| value.trim().parse::<u8>().ok())
            .unwrap_or(0);
        let truncated = body.child_text("AirSyncBase", "Truncated").map(str::trim) == Some("1");
        item.body = Some(Body {
            kind,
            data: body
                .child_mut("AirSyncBase", "Data")
                .map(Node::take_bytes)
                .unwrap_or_default(),
            truncated,
        });
    }
    if let Some(list) = data.child("AirSyncBase", "Attachments") {
        for attachment in list.children_named("AirSyncBase", "Attachment").take(200) {
            let reference = attachment
                .child_text("AirSyncBase", "FileReference")
                .unwrap_or("")
                .to_owned();
            if reference.is_empty() {
                continue;
            }
            item.attachments.push(AttachmentRef {
                name: attachment
                    .child_text("AirSyncBase", "DisplayName")
                    .unwrap_or("attachment")
                    .chars()
                    .take(255)
                    .collect(),
                file_reference: reference,
                size: attachment
                    .child_text("AirSyncBase", "EstimatedDataSize")
                    .and_then(|value| value.trim().parse().ok())
                    .unwrap_or(0),
                inline: attachment
                    .child_text("AirSyncBase", "IsInline")
                    .map(str::trim)
                    == Some("1"),
                content_id: attachment
                    .child_text("AirSyncBase", "ContentId")
                    .map(str::to_owned),
            });
        }
    }
    item
}

/// One answer of `Sync` for one folder.
#[derive(Debug, Default)]
pub(crate) struct Page {
    pub status: String,
    pub key: Option<String>,
    pub more: bool,
    pub adds: Vec<Item>,
    pub changes: Vec<Item>,
    pub deletes: Vec<String>,
    pub soft_deletes: Vec<String>,
    /// The status of each command the client sent: `(server id or client id,
    /// status)`.
    pub responses: Vec<(String, String)>,
    /// Server ids given to the items the client added: `(client id, server id)`.
    pub added: Vec<(String, String)>,
}

/// Read the `Sync` answer for `collection_id`. An empty answer means nothing
/// changed. The answer is consumed so the item bodies move into the page.
pub(crate) fn parse_page(answer: Option<Node>, collection_id: &str) -> Result<Page> {
    let Some(mut root) = answer else {
        return Ok(Page {
            status: "1".into(),
            ..Page::default()
        });
    };
    if !root.is("AirSync", "Sync") {
        return Err(CoreError::Network(
            "The Sync answer is not a Sync document.".into(),
        ));
    }
    let mut page = Page {
        status: root
            .child_text("AirSync", "Status")
            .unwrap_or("1")
            .trim()
            .to_owned(),
        ..Page::default()
    };
    let collection = root
        .child_mut("AirSync", "Collections")
        .into_iter()
        .flat_map(|collections| collections.children.iter_mut())
        .filter(|child| child.is("AirSync", "Collection"))
        .find(|collection| {
            collection
                .child_text("AirSync", "CollectionId")
                .is_none_or(|id| id.trim() == collection_id)
        });
    let Some(collection) = collection else {
        return Ok(page);
    };
    if let Some(status) = collection.child_text("AirSync", "Status") {
        page.status = status.trim().to_owned();
    }
    page.key = collection
        .child_text("AirSync", "SyncKey")
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty());
    page.more = collection.child("AirSync", "MoreAvailable").is_some();
    if let Some(commands) = collection.child_mut("AirSync", "Commands") {
        for command in &mut commands.children {
            let server_id = command
                .child_text("AirSync", "ServerId")
                .unwrap_or("")
                .trim()
                .to_owned();
            if server_id.is_empty() || server_id.len() > 256 {
                continue;
            }
            if command.is("AirSync", "Add") || command.is("AirSync", "Change") {
                let is_add = command.is("AirSync", "Add");
                if let Some(data) = command.child_mut("AirSync", "ApplicationData") {
                    let item = parse_item(&server_id, data);
                    if is_add {
                        page.adds.push(item);
                    } else {
                        page.changes.push(item);
                    }
                }
            } else if command.is("AirSync", "Delete") {
                page.deletes.push(server_id);
            } else if command.is("AirSync", "SoftDelete") {
                page.soft_deletes.push(server_id);
            }
        }
    }
    if let Some(responses) = collection.child("AirSync", "Responses") {
        for response in &responses.children {
            let status = response
                .child_text("AirSync", "Status")
                .unwrap_or("1")
                .trim()
                .to_owned();
            if response.is("AirSync", "Add") {
                let client_id = response
                    .child_text("AirSync", "ClientId")
                    .unwrap_or("")
                    .to_owned();
                if let Some(server_id) = response.child_text("AirSync", "ServerId") {
                    page.added
                        .push((client_id.clone(), server_id.trim().to_owned()));
                }
                page.responses.push((client_id, status));
            } else if let Some(server_id) = response.child_text("AirSync", "ServerId") {
                page.responses.push((server_id.trim().to_owned(), status));
            }
        }
    }
    Ok(page)
}

/// The window the account's mail history asks for: the `FilterType` to send
/// and the date before which mail is not kept (the protocol's own filters
/// stop at one month).
pub(crate) fn filter_for(history: MailHistory) -> (u32, Option<i64>) {
    match history {
        MailHistory::OneMonth => (5, Some(MONTH_MS)),
        MailHistory::ThreeMonths => (0, Some(3 * MONTH_MS)),
        MailHistory::SixMonths => (0, Some(6 * MONTH_MS)),
        MailHistory::OneYear => (0, Some(12 * MONTH_MS)),
        MailHistory::All => (0, None),
    }
}

/// Build the `Sync` request for one folder.
pub(crate) fn sync_request(
    version: &str,
    folder_id: &str,
    key: &str,
    options: Option<(u32, u32)>,
    commands: Option<Node>,
    get_changes: bool,
    deletes_as_moves: Option<bool>,
) -> Node {
    let mut collection = Node::el("AirSync", "Collection");
    // Versions before 14.0 name the class of the folder.
    if version.starts_with("12.") {
        collection.push(Node::text("AirSync", "Class", "Email"));
    }
    collection.push(Node::text("AirSync", "SyncKey", key));
    collection.push(Node::text("AirSync", "CollectionId", folder_id));
    if key != "0" {
        if let Some(moves) = deletes_as_moves {
            collection.push(Node::text(
                "AirSync",
                "DeletesAsMoves",
                if moves { "1" } else { "0" },
            ));
        }
        collection.push(Node::text(
            "AirSync",
            "GetChanges",
            if get_changes { "1" } else { "0" },
        ));
        if get_changes {
            collection.push(Node::text("AirSync", "WindowSize", WINDOW_SIZE.to_string()));
            if let Some((filter, truncation)) = options {
                let mut options = Node::el("AirSync", "Options");
                if filter != 0 {
                    options.push(Node::text("AirSync", "FilterType", filter.to_string()));
                }
                for kind in ["4", "2", "1"] {
                    options.push(
                        Node::el("AirSyncBase", "BodyPreference")
                            .with(Node::text("AirSyncBase", "Type", kind))
                            .with(Node::text(
                                "AirSyncBase",
                                "TruncationSize",
                                truncation.to_string(),
                            )),
                    );
                }
                options.push(Node::text("AirSync", "MIMESupport", "2"));
                collection.push(options);
            }
        }
        if let Some(commands) = commands {
            collection.push(commands);
        }
    }
    Node::el("AirSync", "Sync").with(Node::el("AirSync", "Collections").with(collection))
}

/// What happened to a folder's key.
enum KeyState {
    Ok,
    /// The server did not know the key.
    Invalid,
    /// The folder hierarchy changed on the server: read it again.
    HierarchyChanged,
}

fn key_state(status: &str) -> Result<KeyState> {
    match status {
        "" | "1" => Ok(KeyState::Ok),
        "3" => Ok(KeyState::Invalid),
        "12" => Ok(KeyState::HierarchyChanged),
        "4" => Err(CoreError::Network(
            "The server did not understand the Sync request (status 4).".into(),
        )),
        "5" => Err(CoreError::Network(
            "The server failed to read the folder (Sync status 5).".into(),
        )),
        "8" => Err(CoreError::NotFound("folder on the server".into())),
        "16" => Err(CoreError::Network(
            "The server asks to try again later (Sync status 16).".into(),
        )),
        other => Err(CoreError::Network(format!(
            "Sync failed with status {other}."
        ))),
    }
}

/// Per-cycle limits shared by every folder.
pub(crate) struct Budget {
    pub full_fetches: usize,
}

impl Budget {
    pub fn new() -> Self {
        Self {
            full_fetches: MAX_FULL_FETCHES,
        }
    }
}

pub(crate) struct NewMessage {
    pub item: Item,
    pub raw: Vec<u8>,
    pub parsed: crate::mime::ParsedBody,
    /// Only the first part of the message was read.
    pub partial: bool,
}

pub(crate) enum Plan {
    New(Box<NewMessage>),
    Update(Box<Item>, i64, i64),
    Remove(String),
}

/// Read every mail folder once: queued changes go out first, then each
/// folder's changes come in.
pub(crate) async fn run_cycle(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
) -> Result<()> {
    run_cycle_for(ctx, config, session, None).await
}

/// [`run_cycle`], reading only the folders whose server ids are in `only`
/// (all of them when `None`): what a `Ping` answer asks for.
pub(crate) async fn run_cycle_for(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    only: Option<&HashSet<String>>,
) -> Result<()> {
    let account_id = config.id;
    let mut restarted = false;
    'restart: loop {
        if folders::map_folders(ctx, account_id).await?.is_empty() {
            return Ok(());
        }
        super::mail_actions::run_due_actions(ctx, config, session).await?;
        // Read the folders (and their sync keys) only now: sending a changed
        // draft may have reset a folder's key to read it again from the
        // start, and a list loaded before would write its old key back.
        let mut mail = folders::map_folders(ctx, account_id).await?;
        let mut budget = Budget::new();
        for folder in &mut mail {
            // Outbox (type 6) cannot be synchronized.
            if folder.folder_type == 6 {
                continue;
            }
            if only.is_some_and(|only| !only.contains(&folder.server_id)) {
                continue;
            }
            match sync_folder(ctx, config, session, folder, &mut budget).await? {
                FolderOutcome::Done => {}
                FolderOutcome::HierarchyChanged if !restarted => {
                    restarted = true;
                    session.folder_sync().await?;
                    continue 'restart;
                }
                FolderOutcome::HierarchyChanged => {
                    return Err(CoreError::Network(
                        "The server keeps changing its folder list.".into(),
                    ));
                }
            }
        }
        return Ok(());
    }
}

pub(crate) enum FolderOutcome {
    Done,
    HierarchyChanged,
}

async fn local_message_count(ctx: &SyncCtx, folder_id: i64) -> Result<bool> {
    ctx.db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE folder_id = ?1)",
                params![folder_id],
                |row| row.get::<_, bool>(0),
            )?)
        })
        .await
}

/// Bring one folder up to date.
pub(crate) async fn sync_folder(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    folder: &mut MailFolder,
    budget: &mut Budget,
) -> Result<FolderOutcome> {
    let account_id = config.id;
    // New mail raises a notification only in a folder that already held mail
    // when this read began: the first read of a folder is a catch-up.
    let notify = local_message_count(ctx, folder.folder_id).await?;
    let (filter, cutoff_age) = filter_for(config.settings.mail_history);
    let mut changed: HashSet<i64> = HashSet::new();
    let mut fresh: Vec<i64> = Vec::new();
    let mut resets = 0;
    let mut seen: Option<HashSet<String>> = None;
    let mut pages = 0;
    let mut complete = false;
    loop {
        if folder.sync_key == "0" {
            // The first request only hands out a key; the items follow.
            let request = sync_request(
                session.client.version(),
                &folder.server_id,
                "0",
                None,
                None,
                false,
                None,
            );
            let answer = session.run("Sync", Some(&request)).await?;
            let page = parse_page(answer, &folder.server_id)?;
            match key_state(&page.status)? {
                KeyState::Ok => {}
                KeyState::Invalid => {
                    return Err(CoreError::Network(
                        "The server refused to start a synchronization.".into(),
                    ));
                }
                KeyState::HierarchyChanged => return Ok(FolderOutcome::HierarchyChanged),
            }
            let key = page
                .key
                .ok_or_else(|| CoreError::Network("The Sync answer has no sync key.".into()))?;
            save_key(ctx, account_id, &folder.server_id, &key).await?;
            folder.sync_key = key;
            // A folder read from the start again must not keep what the
            // server no longer lists.
            if folder_has_server_items(ctx, account_id, folder.folder_id).await? {
                seen = Some(HashSet::new());
            }
        }
        if pages >= MAX_PAGES {
            break;
        }
        pages += 1;
        let request = sync_request(
            session.client.version(),
            &folder.server_id,
            &folder.sync_key,
            Some((filter, BODY_TRUNCATION)),
            None,
            true,
            None,
        );
        let answer = session.run("Sync", Some(&request)).await?;
        let page = parse_page(answer, &folder.server_id)?;
        match key_state(&page.status)? {
            KeyState::Ok => {}
            KeyState::Invalid => {
                // The key is unknown: start again from the beginning. The
                // messages already stored are matched by their server id.
                resets += 1;
                if resets > 1 {
                    return Err(CoreError::Network(
                        "The server keeps rejecting the sync key of a folder.".into(),
                    ));
                }
                save_key(ctx, account_id, &folder.server_id, "0").await?;
                folder.sync_key = "0".into();
                pages -= 1;
                continue;
            }
            KeyState::HierarchyChanged => return Ok(FolderOutcome::HierarchyChanged),
        }
        let new_key = page.key.clone().unwrap_or_else(|| folder.sync_key.clone());
        if let Some(seen) = seen.as_mut() {
            seen.extend(page.adds.iter().map(|item| item.server_id.clone()));
            seen.extend(page.changes.iter().map(|item| item.server_id.clone()));
        }
        // The protocol's own filter does the work up to one month; for longer
        // windows items older than the account's history are not kept.
        let cutoff = cutoff_age.filter(|_| filter == 0).map(|age| now_ms() - age);
        let more = page.more;
        let empty = page.adds.is_empty()
            && page.changes.is_empty()
            && page.deletes.is_empty()
            && page.soft_deletes.is_empty();
        let plans = prepare(ctx, config, session, folder, page, budget, cutoff).await?;
        let (threads, arrivals) = apply(ctx, config, folder, plans, &new_key, notify).await?;
        changed.extend(threads);
        fresh.extend(arrivals);
        folder.sync_key = new_key;
        if !more {
            complete = true;
            break;
        }
        if empty {
            // "More" with nothing in it would loop for ever.
            break;
        }
    }
    // A folder read again from the start: what the server no longer lists and
    // lies inside the window is gone from the server too. This includes a
    // folder the server now lists as empty (the last message was deleted
    // there). Only a read that ended cleanly counts, messages with a queued
    // change of their own are kept, and so is mail older than the window.
    if let Some(seen) = seen
        && complete
    {
        let cutoff = cutoff_age.map(|age| now_ms() - age + 2 * DAY_MS);
        let removed = remove_unlisted(ctx, account_id, folder.folder_id, &seen, cutoff).await?;
        changed.extend(removed);
    }
    if !fresh.is_empty() {
        ctx.bus.emit(CoreEvent::MailNew {
            account_id,
            thread_ids: fresh,
        });
    }
    if !changed.is_empty() {
        ctx.bus.emit(CoreEvent::MailUpdated {
            thread_ids: changed.into_iter().collect(),
        });
    }
    Ok(FolderOutcome::Done)
}

async fn save_key(ctx: &SyncCtx, account_id: i64, server_id: &str, key: &str) -> Result<()> {
    let (server_id, key) = (server_id.to_owned(), key.to_owned());
    ctx.db
        .write(move |conn| store::save_folder_key(conn, account_id, &server_id, &key))
        .await
}

async fn folder_has_server_items(ctx: &SyncCtx, account_id: i64, folder_id: i64) -> Result<bool> {
    ctx.db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM activesync_messages WHERE account_id = ?1 AND folder_id = ?2)",
                params![account_id, folder_id],
                |row| row.get::<_, bool>(0),
            )?)
        })
        .await
}

/// Messages of this folder the server did not list in a complete re-read.
async fn remove_unlisted(
    ctx: &SyncCtx,
    account_id: i64,
    folder_id: i64,
    seen: &HashSet<String>,
    cutoff: Option<i64>,
) -> Result<HashSet<i64>> {
    let seen = seen.clone();
    ctx.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let rows = {
                let mut stmt = tx.prepare(
                    "SELECT am.server_id, am.message_id, m.date FROM activesync_messages am
                     JOIN messages m ON m.id = am.message_id
                     WHERE am.account_id = ?1 AND am.folder_id = ?2 AND m.server_missing = 0",
                )?;
                stmt.query_map(params![account_id, folder_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut threads = HashSet::new();
            for (server_id, message_id, date) in rows {
                if seen.contains(&server_id)
                    || cutoff.is_some_and(|cutoff| date < cutoff)
                    || has_pending_action(&tx, message_id)?
                {
                    continue;
                }
                if let Some(row) = repo::messages::get_row(&tx, message_id)? {
                    // Gone from the server: removed, or kept with a note.
                    let keep = repo::accounts::keeps_missing(&tx, account_id)?;
                    repo::messages::server_removed(&tx, message_id, keep)?;
                    if let Some(thread_id) = row.thread_id {
                        repo::threads::recompute(&tx, thread_id)?;
                        threads.insert(thread_id);
                    }
                }
            }
            tx.commit()?;
            Ok(threads)
        })
        .await
}

pub(crate) fn has_pending_action(conn: &rusqlite::Connection, message_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_actions
         WHERE message_id = ?1 AND state IN ('pending','inflight'))",
        params![message_id],
        |row| row.get(0),
    )?)
}

/// The synthetic Message-ID of a message rebuilt from `Sync` fields.
fn synthetic_message_id(account_id: i64, server_id: &str) -> String {
    let safe: String = server_id
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    format!("eas.{account_id}.{safe}@activesync.invalid")
}

/// Decide what each item of a page needs, fetching what is missing (no
/// database lock is held while the network is used).
async fn prepare(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    folder: &MailFolder,
    page: Page,
    budget: &mut Budget,
    cutoff: Option<i64>,
) -> Result<Vec<Plan>> {
    let account_id = config.id;
    let ids: Vec<String> = page
        .adds
        .iter()
        .chain(page.changes.iter())
        .map(|item| item.server_id.clone())
        .collect();
    let known: std::collections::HashMap<String, (i64, i64)> = ctx
        .db
        .read(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT message_id, folder_id FROM activesync_messages WHERE account_id = ?1 AND server_id = ?2",
            )?;
            let mut out = std::collections::HashMap::new();
            for id in ids {
                if let Some(found) = stmt
                    .query_row(params![account_id, id], |row| Ok((row.get(0)?, row.get(1)?)))
                    .optional()?
                {
                    out.insert(id, found);
                }
            }
            Ok(out)
        })
        .await?;
    // Items move into their plans: a body is megabytes at most, but a page
    // holds up to 100 of them and a copy here doubled them.
    let Page {
        adds,
        changes,
        deletes,
        soft_deletes,
        ..
    } = page;
    let added: HashSet<String> = adds.iter().map(|add| add.server_id.clone()).collect();
    let mut plans = Vec::new();
    for item in adds.into_iter().chain(changes) {
        if let Some(&(local_id, local_folder)) = known.get(&item.server_id) {
            plans.push(Plan::Update(Box::new(item), local_id, local_folder));
            continue;
        }
        // A change to an item never seen carries too little to store.
        if !added.contains(&item.server_id) {
            continue;
        }
        if let (Some(cutoff), Some(received)) = (cutoff, item.received_ms)
            && received < cutoff
        {
            continue;
        }
        if let Some(new) = build_message(config, session, folder, item, budget).await? {
            plans.push(Plan::New(Box::new(new)));
        }
    }
    for id in deletes.into_iter().chain(soft_deletes) {
        plans.push(Plan::Remove(id));
    }
    Ok(plans)
}

/// The whole message of a new item: its MIME, read whole when the first
/// answer was cut, or rebuilt from the fields on a server without MIME.
async fn build_message(
    config: &AccountConfig,
    session: &mut Session,
    folder: &MailFolder,
    mut item: Item,
    budget: &mut Budget,
) -> Result<Option<NewMessage>> {
    let account_id = config.id;
    let mut partial = false;
    let mut raw: Option<Vec<u8>> = None;
    // A MIME body moves into `raw`; any other kind stays on the item, where
    // `rebuild_from_fields` reads it.
    let mime = match item.body.take() {
        Some(body) if body.kind == 4 => Some(body),
        other => {
            item.body = other;
            None
        }
    };
    if let Some(body) = mime {
        if body.truncated {
            let mut whole = None;
            if budget.full_fetches > 0 {
                budget.full_fetches -= 1;
                // A failed fetch leaves the cut text; it is tried again when
                // the message is opened.
                whole =
                    super::mail_actions::fetch_item(session, &folder.server_id, &item.server_id)
                        .await
                        .ok()
                        .flatten();
            }
            match whole.and_then(|full| full.body) {
                Some(full) if full.kind == 4 && !full.truncated => raw = Some(full.data),
                _ => {
                    partial = true;
                    let mut cut = body.data;
                    cut.extend_from_slice(CUT_NOTE.as_bytes());
                    raw = Some(cut);
                }
            }
        } else if !body.data.is_empty() {
            raw = Some(body.data);
        }
    }
    let raw = match raw {
        Some(raw) => raw,
        None => rebuild_from_fields(session, account_id, &mut item, &mut partial).await,
    };
    let parsed = match crate::mime::parse_message(&raw) {
        Ok(parsed) => parsed,
        Err(_) => {
            // The server's MIME could not be read: say what is known instead.
            let rebuilt = rebuild::build(&rebuild::Fields {
                message_id: &synthetic_message_id(account_id, &item.server_id),
                from: &item.from,
                to: &item.to,
                cc: &item.cc,
                subject: &item.subject,
                date_ms: item.received_ms,
                text: Some("[This message could not be read.]"),
                ..rebuild::Fields::default()
            });
            match crate::mime::parse_message(&rebuilt) {
                Ok(parsed) => {
                    return Ok(Some(NewMessage {
                        item,
                        raw: rebuilt,
                        parsed,
                        partial: false,
                    }));
                }
                Err(_) => return Ok(None),
            }
        }
    };
    Ok(Some(NewMessage {
        item,
        raw,
        parsed,
        partial,
    }))
}

/// Make the MIME of an item from its fields (a server that gives no MIME).
pub(crate) async fn rebuild_from_fields(
    session: &mut Session,
    account_id: i64,
    item: &mut Item,
    partial: &mut bool,
) -> Vec<u8> {
    let (mut text, mut html) = (None, None);
    if let Some(body) = &item.body {
        let content = String::from_utf8_lossy(&body.data).into_owned();
        match body.kind {
            2 => html = Some(content),
            1 => text = Some(content),
            _ => {}
        }
        if body.truncated {
            *partial = true;
        }
    }
    let mut parts = Vec::new();
    for attachment in item.attachments.iter().take(MAX_REBUILT_ATTACHMENTS) {
        if attachment.size > MAX_REBUILT_ATTACHMENT_BYTES {
            continue;
        }
        if let Ok(Some((bytes, content_type))) =
            super::mail_actions::fetch_attachment(session, &attachment.file_reference).await
        {
            parts.push(rebuild::Part {
                name: attachment.name.clone(),
                mime_type: content_type
                    .unwrap_or_else(|| crate::queue::mime_guess_from_name(&attachment.name)),
                bytes,
                content_id: attachment.content_id.clone(),
                inline: attachment.inline,
            });
        }
    }
    if *partial {
        let note = CUT_NOTE.trim();
        match (&mut text, &mut html) {
            (_, Some(html)) => html.push_str(&format!("<p><i>{note}</i></p>")),
            (Some(text), None) => text.push_str(CUT_NOTE),
            (None, None) => text = Some(note.to_owned()),
        }
    }
    rebuild::build(&rebuild::Fields {
        message_id: &synthetic_message_id(account_id, &item.server_id),
        from: &item.from,
        to: &item.to,
        cc: &item.cc,
        reply_to: &item.reply_to,
        subject: &item.subject,
        importance: item.importance,
        date_ms: item.received_ms,
        text: text.as_deref(),
        html: html.as_deref(),
        parts: &parts,
    })
}

/// Store what a page brought, with its new key, in one transaction. Returns
/// the threads that changed and those with a new, unread, human message in
/// the Inbox.
async fn apply(
    ctx: &SyncCtx,
    config: &AccountConfig,
    folder: &MailFolder,
    plans: Vec<Plan>,
    new_key: &str,
    notify: bool,
) -> Result<(HashSet<i64>, Vec<i64>)> {
    let account_id = config.id;
    let folder_id = folder.folder_id;
    let server_folder = folder.server_id.clone();
    let role = folder.role;
    let cache_dir = ctx.paths.mail_dir(account_id);
    let key = new_key.to_owned();
    ctx.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            if !plans.is_empty() {
                std::fs::create_dir_all(&cache_dir)?;
            }
            let mut threads: HashSet<i64> = HashSet::new();
            let mut fresh: Vec<i64> = Vec::new();
            let mut enqueued: HashSet<i64> = HashSet::new();
            let now = now_ms();
            for plan in &plans {
                match plan {
                    Plan::Remove(server_id) => {
                        let mapped: Option<(i64, i64)> = tx
                            .query_row(
                                "SELECT message_id, folder_id FROM activesync_messages
                                 WHERE account_id = ?1 AND server_id = ?2",
                                params![account_id, server_id],
                                |row| Ok((row.get(0)?, row.get(1)?)),
                            )
                            .optional()?;
                        // A move shows up as a removal here and an addition in
                        // the new folder; only delete what still lives here.
                        let Some((message_id, mapped_folder)) = mapped else {
                            continue;
                        };
                        if mapped_folder != folder_id || has_pending_action(&tx, message_id)? {
                            continue;
                        }
                        if let Some(row) = repo::messages::get_row(&tx, message_id)? {
                            // Gone from the server: removed, or kept with a note.
                            let keep = repo::accounts::keeps_missing(&tx, account_id)?;
                            repo::messages::server_removed(&tx, message_id, keep)?;
                            if let Some(thread_id) = row.thread_id {
                                repo::threads::recompute(&tx, thread_id)?;
                                threads.insert(thread_id);
                            }
                        }
                    }
                    Plan::Update(item, local_id, local_folder) => {
                        if has_pending_action(&tx, *local_id)? {
                            // A draft that was edited here (its save is still
                            // waiting) and changed on the server too: the
                            // save will keep both copies.
                            tx.execute(
                                "UPDATE pending_actions
                                 SET payload = json_set(payload, '$.serverEdited', json('true'))
                                 WHERE message_id = ?1 AND kind = 'save_draft'
                                   AND state IN ('pending','inflight')",
                                params![local_id],
                            )?;
                            continue;
                        }
                        if let Some(row) = repo::messages::get_row(&tx, *local_id)? {
                            let read = item.read.unwrap_or(row.is_read);
                            let flagged = item.flagged.unwrap_or(row.is_starred);
                            repo::messages::set_flags(&tx, *local_id, read, flagged)?;
                            if *local_folder != folder_id {
                                repo::messages::set_uid_and_folder(&tx, *local_id, folder_id, None)?;
                                tx.execute(
                                    "UPDATE activesync_messages SET folder_id = ?3
                                     WHERE account_id = ?1 AND server_id = ?2",
                                    params![account_id, item.server_id, folder_id],
                                )?;
                            }
                            if let Some(thread_id) = row.thread_id {
                                repo::threads::recompute(&tx, thread_id)?;
                                threads.insert(thread_id);
                            }
                        }
                    }
                    Plan::New(new) => {
                        let NewMessage {
                            item,
                            raw,
                            parsed,
                            partial,
                        } = &**new;
                        let flags = FlagSet {
                            seen: item.read.unwrap_or(false),
                            flagged: item.flagged.unwrap_or(false),
                            draft: role == Some(roles::DRAFTS),
                            trashed: false,
                        };
                        // A message we sent ourselves is already stored (by
                        // Message-ID) without a server link: adopt it.
                        let adoptable = match parsed.headers.message_id.as_deref() {
                            Some(mid) => repo::messages::by_message_id(&tx, account_id, mid)?
                                .filter(|row| {
                                    tx.query_row(
                                        "SELECT NOT EXISTS(SELECT 1 FROM activesync_messages WHERE message_id = ?1)",
                                        params![row.id],
                                        |r| r.get::<_, bool>(0),
                                    )
                                    .unwrap_or(false)
                                }),
                            None => None,
                        };
                        let arrival = adoptable.is_none();
                        let (local_id, thread_id) = if let Some(existing) = adoptable {
                            repo::messages::set_uid_and_folder(&tx, existing.id, folder_id, None)?;
                            repo::messages::set_flags(
                                &tx,
                                existing.id,
                                flags.seen,
                                flags.flagged,
                            )?;
                            (existing.id, existing.thread_id.unwrap_or(0))
                        } else {
                            insert_parsed(
                                &tx,
                                &ParsedMessage {
                                    account_id,
                                    folder_id,
                                    role,
                                    cache_dir: &cache_dir,
                                    parsed,
                                    raw,
                                    flags,
                                    fallback_ms: item.received_ms.unwrap_or(now),
                                },
                            )?
                        };
                        tx.execute(
                            "INSERT OR REPLACE INTO activesync_messages (account_id, server_id, message_id, folder_id)
                             VALUES (?1, ?2, ?3, ?4)",
                            params![account_id, item.server_id, local_id, folder_id],
                        )?;
                        if *partial {
                            // Opening the message reads the rest.
                            repo::messages::set_body_state(&tx, local_id, "none")?;
                        }
                        if thread_id != 0 {
                            repo::threads::recompute(&tx, thread_id)?;
                            threads.insert(thread_id);
                            if notify
                                && role == Some(roles::INBOX)
                                && arrival
                                && crate::sync::engine::arrival_eligible(
                                    Some(0),
                                    0,
                                    flags.seen,
                                    false,
                                    item.received_ms.unwrap_or(0),
                                    now,
                                )
                                && enqueued.insert(thread_id)
                            {
                                repo::notifications::enqueue(&tx, local_id)?;
                                let from_email = parsed
                                    .headers
                                    .from
                                    .as_ref()
                                    .map_or("", |from| from.email.as_str());
                                if crate::sync::engine::chime_worthy(
                                    parsed.headers.is_automated,
                                    from_email,
                                ) {
                                    fresh.push(thread_id);
                                }
                            }
                        }
                    }
                }
            }
            store::save_folder_key(&tx, account_id, &server_folder, &key)?;
            tx.commit()?;
            Ok((threads, fresh))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activesync::wbxml::Value;

    fn body(kind: &str, data: &str, truncated: bool) -> Node {
        Node::el("AirSyncBase", "Body")
            .with(Node::text("AirSyncBase", "Type", kind))
            .with(Node::text(
                "AirSyncBase",
                "Truncated",
                if truncated { "1" } else { "0" },
            ))
            .with(Node::text("AirSyncBase", "Data", data))
    }

    #[test]
    fn an_item_is_read_from_its_application_data() {
        let mut data = Node::el("AirSync", "ApplicationData")
            .with(Node::text("Email", "From", "Ann <ann@example.org>"))
            .with(Node::text("Email", "Subject", "Hi"))
            .with(Node::text(
                "Email",
                "DateReceived",
                "2026-01-02T03:04:05.000Z",
            ))
            .with(Node::text("Email", "Read", "0"))
            .with(Node::el("Email", "Flag").with(Node::text("Email", "FlagStatus", "2")))
            .with(body("4", "Subject: Hi\r\n\r\nx", false));
        let item = parse_item("5:1", &mut data);
        assert_eq!(item.server_id, "5:1");
        assert_eq!(item.read, Some(false));
        assert_eq!(item.flagged, Some(true));
        assert_eq!(item.subject, "Hi");
        assert_eq!(item.received_ms, Some(1_767_323_045_000));
        assert_eq!(item.importance, crate::mime::MailImportance::Normal);
        let body = item.body.unwrap();
        assert_eq!((body.kind, body.truncated), (4, false));
        assert_eq!(body.data, b"Subject: Hi\r\n\r\nx");
        // The body moved out of the tree instead of being copied.
        let left = data.child("AirSyncBase", "Body").unwrap();
        assert_eq!(
            left.child("AirSyncBase", "Data").unwrap().value,
            Value::None
        );
        // Email:Importance is 0 low, 1 normal, 2 high.
        let marked = |value: &str| {
            parse_item(
                "5:1",
                &mut Node::el("AirSync", "ApplicationData").with(Node::text(
                    "Email",
                    "Importance",
                    value,
                )),
            )
            .importance
        };
        assert_eq!(marked("2"), crate::mime::MailImportance::High);
        assert_eq!(marked("0"), crate::mime::MailImportance::Low);
        assert_eq!(marked("1"), crate::mime::MailImportance::Normal);
        // A change with only the read state leaves the rest unset.
        let mut change =
            Node::el("AirSync", "ApplicationData").with(Node::text("Email", "Read", "1"));
        let item = parse_item("5:1", &mut change);
        assert_eq!(
            (item.read, item.flagged, item.body.is_none()),
            (Some(true), None, true)
        );
        // An empty flag clears it.
        let mut cleared = Node::el("AirSync", "ApplicationData").with(Node::el("Email", "Flag"));
        assert_eq!(parse_item("5:1", &mut cleared).flagged, Some(false));
    }

    #[test]
    fn a_page_lists_commands_responses_and_whether_more_follows() {
        let answer = Node::el("AirSync", "Sync").with(
            Node::el("AirSync", "Collections").with(
                Node::el("AirSync", "Collection")
                    .with(Node::text("AirSync", "SyncKey", "7"))
                    .with(Node::text("AirSync", "CollectionId", "5"))
                    .with(Node::text("AirSync", "Status", "1"))
                    .with(Node::el("AirSync", "MoreAvailable"))
                    .with(
                        Node::el("AirSync", "Commands")
                            .with(
                                Node::el("AirSync", "Add")
                                    .with(Node::text("AirSync", "ServerId", "5:1"))
                                    .with(Node::el("AirSync", "ApplicationData")),
                            )
                            .with(
                                Node::el("AirSync", "Delete")
                                    .with(Node::text("AirSync", "ServerId", "5:2")),
                            )
                            .with(
                                Node::el("AirSync", "SoftDelete")
                                    .with(Node::text("AirSync", "ServerId", "5:3")),
                            ),
                    )
                    .with(
                        Node::el("AirSync", "Responses").with(
                            Node::el("AirSync", "Change")
                                .with(Node::text("AirSync", "ServerId", "5:9"))
                                .with(Node::text("AirSync", "Status", "8")),
                        ),
                    ),
            ),
        );
        let page = parse_page(Some(answer.clone()), "5").unwrap();
        assert_eq!(page.key.as_deref(), Some("7"));
        assert!(page.more);
        assert_eq!(
            (page.adds.len(), page.deletes.len(), page.soft_deletes.len()),
            (1, 1, 1)
        );
        assert_eq!(page.responses, vec![("5:9".to_owned(), "8".to_owned())]);
        // Another folder's collection is not this folder's answer.
        let other = parse_page(Some(answer), "6").unwrap();
        assert!(other.adds.is_empty() && other.key.is_none());
        // An empty answer means nothing changed.
        assert_eq!(parse_page(None, "5").unwrap().status, "1");
    }

    #[test]
    fn the_request_names_the_options_only_for_a_read_and_the_class_only_before_14() {
        let read = sync_request("14.1", "5", "3", Some((5, 1024)), None, true, None);
        let collection = read
            .child("AirSync", "Collections")
            .and_then(|c| c.child("AirSync", "Collection"))
            .unwrap();
        assert_eq!(collection.child_text("AirSync", "GetChanges"), Some("1"));
        assert!(collection.child("AirSync", "Class").is_none());
        let options = collection.child("AirSync", "Options").unwrap();
        assert_eq!(options.child_text("AirSync", "FilterType"), Some("5"));
        assert_eq!(
            options
                .children_named("AirSyncBase", "BodyPreference")
                .count(),
            3
        );
        let old = sync_request("12.1", "5", "3", None, None, false, Some(false));
        let collection = old
            .child("AirSync", "Collections")
            .and_then(|c| c.child("AirSync", "Collection"))
            .unwrap();
        assert_eq!(collection.child_text("AirSync", "Class"), Some("Email"));
        assert_eq!(
            collection.child_text("AirSync", "DeletesAsMoves"),
            Some("0")
        );
        assert!(collection.child("AirSync", "Options").is_none());
        // The first request carries nothing but the zero key.
        let start = sync_request("14.1", "5", "0", Some((5, 1024)), None, true, None);
        let collection = start
            .child("AirSync", "Collections")
            .and_then(|c| c.child("AirSync", "Collection"))
            .unwrap();
        assert!(collection.child("AirSync", "GetChanges").is_none());
    }

    #[test]
    fn the_mail_history_maps_to_a_filter_and_a_cut_off() {
        assert_eq!(filter_for(MailHistory::OneMonth).0, 5);
        assert_eq!(
            filter_for(MailHistory::ThreeMonths),
            (0, Some(3 * MONTH_MS))
        );
        assert_eq!(filter_for(MailHistory::All), (0, None));
    }

    #[test]
    fn status_values_map_to_the_recoveries_the_cycle_knows() {
        assert!(matches!(key_state("1"), Ok(KeyState::Ok)));
        assert!(matches!(key_state("3"), Ok(KeyState::Invalid)));
        assert!(matches!(key_state("12"), Ok(KeyState::HierarchyChanged)));
        assert!(key_state("5").is_err());
        assert!(key_state("99").is_err());
    }
}
