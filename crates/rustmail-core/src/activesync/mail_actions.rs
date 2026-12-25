//! Changes made in Rustmail, sent to an ActiveSync server: read state, flag,
//! move, delete, empty the trash, drafts. They wait in the shared action
//! queue (`pending_actions`) and are replayed at the start of every cycle, so
//! they survive a restart and a lost connection.
//!
//! Also here: reading one item or one attachment (`ItemOperations Fetch`) and
//! the body fetcher that completes a message that was cut at first.

use super::client::CommandOptions;
use super::mail::{self, Item};
use super::session::Session;
use super::store;
use super::wbxml::Node;
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::events::CoreEvent;
use crate::models::{AccountConfig, now_ms, roles};
use crate::sync::engine::{PriorityFetchCmd, SyncCtx};
use base64::Engine as _;
use rusqlite::{OptionalExtension, params};
use std::time::Duration;
use tokio::sync::mpsc;

const MAX_ACTION_ATTEMPTS: i64 = 8;
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_FETCH_BYTES: usize = 64 * 1024 * 1024;

/// A connected session for one account (the sync cycle has its own).
pub(crate) async fn open_session(ctx: &SyncCtx, config: &AccountConfig) -> Result<Session> {
    let params = super::sync::client_params(&ctx.credentials, config).await?;
    let mut session = Session::open(ctx.db.clone(), config.id, params).await?;
    session.connect().await?;
    Ok(session)
}

fn fetch_options() -> CommandOptions {
    CommandOptions {
        timeout: FETCH_TIMEOUT,
        max_response: MAX_FETCH_BYTES,
        uncertain: false,
    }
}

/// Read one item whole (`ItemOperations Fetch`, no truncation). `None` when
/// the server no longer has it.
pub(crate) async fn fetch_item(
    session: &mut Session,
    folder_server_id: &str,
    server_id: &str,
) -> Result<Option<Item>> {
    let mut options = Node::el("ItemOperations", "Options");
    for kind in ["4", "2", "1"] {
        options.push(Node::el("AirSyncBase", "BodyPreference").with(Node::text(
            "AirSyncBase",
            "Type",
            kind,
        )));
    }
    options.push(Node::text("AirSync", "MIMESupport", "2"));
    let request = Node::el("ItemOperations", "ItemOperations").with(
        Node::el("ItemOperations", "Fetch")
            .with(Node::text("ItemOperations", "Store", "Mailbox"))
            .with(Node::text("AirSync", "CollectionId", folder_server_id))
            .with(Node::text("AirSync", "ServerId", server_id))
            .with(options),
    );
    let answer = session
        .run_with("ItemOperations", Some(&request), &fetch_options())
        .await?;
    let Some(mut answer) = answer else {
        return Ok(None);
    };
    check_item_operations(&answer)?;
    let Some(fetch) = answer
        .child_mut("ItemOperations", "Response")
        .and_then(|response| response.child_mut("ItemOperations", "Fetch"))
    else {
        return Ok(None);
    };
    match fetch.child_text("ItemOperations", "Status").map(str::trim) {
        Some("1") | None => {}
        // The item is gone.
        Some("6") => return Ok(None),
        Some(other) => {
            return Err(CoreError::Network(format!(
                "The server could not fetch the message (status {other})."
            )));
        }
    }
    Ok(fetch
        .child_mut("ItemOperations", "Properties")
        .map(|properties| mail::parse_item(server_id, properties)))
}

fn check_item_operations(answer: &Node) -> Result<()> {
    match answer.child_text("ItemOperations", "Status").map(str::trim) {
        Some("1") | None => Ok(()),
        Some(other) => Err(CoreError::Network(format!(
            "The server refused the fetch (ItemOperations status {other})."
        ))),
    }
}

/// Read an attachment by its file reference: its bytes and content type.
pub(crate) async fn fetch_attachment(
    session: &mut Session,
    file_reference: &str,
) -> Result<Option<(Vec<u8>, Option<String>)>> {
    let request = Node::el("ItemOperations", "ItemOperations").with(
        Node::el("ItemOperations", "Fetch")
            .with(Node::text("ItemOperations", "Store", "Mailbox"))
            .with(Node::text("AirSyncBase", "FileReference", file_reference)),
    );
    let answer = session
        .run_with("ItemOperations", Some(&request), &fetch_options())
        .await?;
    let Some(answer) = answer else {
        return Ok(None);
    };
    check_item_operations(&answer)?;
    let Some(fetch) = answer
        .child("ItemOperations", "Response")
        .and_then(|response| response.child("ItemOperations", "Fetch"))
    else {
        return Ok(None);
    };
    if fetch.child_text("ItemOperations", "Status").map(str::trim) != Some("1") {
        return Ok(None);
    }
    let Some(properties) = fetch.child("ItemOperations", "Properties") else {
        return Ok(None);
    };
    let Some(data) = properties.child("ItemOperations", "Data") else {
        return Ok(None);
    };
    let bytes = match (&data.value, data.text_value()) {
        (super::wbxml::Value::Opaque(bytes), _) => bytes.clone(),
        // Text is base64 (the protocol's own way of carrying a file).
        (_, Some(text)) => {
            let compact: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
            base64::engine::general_purpose::STANDARD
                .decode(compact.as_bytes())
                .unwrap_or_else(|_| text.as_bytes().to_vec())
        }
        _ => return Ok(None),
    };
    let content_type = properties
        .child_text("AirSyncBase", "ContentType")
        .map(str::to_owned);
    Ok(Some((bytes, content_type)))
}

/// The server item behind a local message: `(server id, server folder id)`.
async fn server_item_of(
    ctx: &SyncCtx,
    account_id: i64,
    message_id: i64,
) -> Result<Option<(String, String)>> {
    ctx.db
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT am.server_id, fm.server_id FROM activesync_messages am
                     JOIN activesync_folder_map fm
                       ON fm.account_id = am.account_id AND fm.folder_id = am.folder_id
                     WHERE am.account_id = ?1 AND am.message_id = ?2",
                    params![account_id, message_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
        .await
}

async fn server_folder_of(
    ctx: &SyncCtx,
    account_id: i64,
    folder_id: i64,
) -> Result<Option<String>> {
    ctx.db
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT server_id FROM activesync_folder_map WHERE account_id = ?1 AND folder_id = ?2",
                    params![account_id, folder_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await
}

async fn folder_key(ctx: &SyncCtx, account_id: i64, server_id: &str) -> Result<String> {
    let server_id = server_id.to_owned();
    ctx.db
        .read(move |conn| {
            Ok(store::folders(conn, account_id)?
                .into_iter()
                .find(|folder| folder.server_id == server_id)
                .map_or_else(|| "0".to_owned(), |folder| folder.sync_key))
        })
        .await
}

async fn save_key(ctx: &SyncCtx, account_id: i64, server_id: &str, key: &str) -> Result<()> {
    let (server_id, key) = (server_id.to_owned(), key.to_owned());
    ctx.db
        .write(move |conn| store::save_folder_key(conn, account_id, &server_id, &key))
        .await
}

/// Send `commands` (`Add`, `Change`, `Delete`) for one folder in a `Sync` and
/// keep the key the server hands back. Changes the server reports in the same
/// answer are not applied here: the folder is then read again from the start
/// (items are matched by their server id), so none is lost.
pub(crate) async fn send_commands(
    ctx: &SyncCtx,
    account_id: i64,
    session: &mut Session,
    folder_server_id: &str,
    commands: Node,
    deletes_as_moves: Option<bool>,
) -> Result<mail::Page> {
    let mut key = folder_key(ctx, account_id, folder_server_id).await?;
    if key == "0" {
        // A folder never read has no key to send commands with.
        let request = mail::sync_request(
            session.client.version(),
            folder_server_id,
            "0",
            None,
            None,
            false,
            None,
        );
        let answer = session.run("Sync", Some(&request)).await?;
        let page = mail::parse_page(answer, folder_server_id)?;
        key = page
            .key
            .ok_or_else(|| CoreError::Network("The Sync answer has no sync key.".into()))?;
        save_key(ctx, account_id, folder_server_id, &key).await?;
    }
    let request = mail::sync_request(
        session.client.version(),
        folder_server_id,
        &key,
        None,
        Some(commands),
        false,
        deletes_as_moves,
    );
    let answer = session.run("Sync", Some(&request)).await?;
    let page = mail::parse_page(answer, folder_server_id)?;
    match page.status.as_str() {
        "" | "1" => {}
        "3" => {
            save_key(ctx, account_id, folder_server_id, "0").await?;
            return Err(CoreError::Network(
                "The server did not know the folder's sync key; it is read again first.".into(),
            ));
        }
        "12" => {
            return Err(CoreError::Network(
                "The server's folder list changed; it is read again first.".into(),
            ));
        }
        other => {
            return Err(CoreError::Network(format!(
                "The server refused the change (Sync status {other})."
            )));
        }
    }
    let new_key = page.key.clone().unwrap_or(key);
    let unseen = !(page.adds.is_empty()
        && page.changes.is_empty()
        && page.deletes.is_empty()
        && page.soft_deletes.is_empty());
    save_key(
        ctx,
        account_id,
        folder_server_id,
        if unseen { "0" } else { &new_key },
    )
    .await?;
    Ok(page)
}

/// How the server answered one command: `Ok(true)` when it did not take it
/// because the item changed (status 7) or is gone (status 8) on the server, so
/// the server's version wins; `Ok(false)` when it was done.
fn command_status(page: &mail::Page, id: &str) -> Result<bool> {
    match page
        .responses
        .iter()
        .find(|(target, _)| target == id)
        .map(|(_, status)| status.as_str())
    {
        None | Some("1") => Ok(false),
        Some("7" | "8") => Ok(true),
        Some(other) => Err(CoreError::Network(super::errors::explain_status(&format!(
            "The server refused the change (Sync status {other})."
        )))),
    }
}

async fn change_item(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    action: &repo::actions::PendingAction,
) -> Result<()> {
    let Some(message_id) = action.message_id else {
        return Ok(());
    };
    // Not linked to the server (yet): nothing to change there.
    let Some((server_id, folder)) = server_item_of(ctx, config.id, message_id).await? else {
        return Ok(());
    };
    let mut data = Node::el("AirSync", "ApplicationData");
    match action.kind.as_str() {
        "mark_read" => data.push(Node::text("Email", "Read", "1")),
        "mark_unread" => data.push(Node::text("Email", "Read", "0")),
        "star" => data.push(
            Node::el("Email", "Flag")
                .with(Node::text("Email", "FlagStatus", "2"))
                .with(Node::text("Email", "FlagType", "Flag for follow up")),
        ),
        // An empty flag clears it.
        _ => data.push(Node::el("Email", "Flag")),
    }
    let commands = Node::el("AirSync", "Commands").with(
        Node::el("AirSync", "Change")
            .with(Node::text("AirSync", "ServerId", &server_id))
            .with(data),
    );
    let page = send_commands(ctx, config.id, session, &folder, commands, None).await?;
    if command_status(&page, &server_id)? {
        // Changed or removed on the server meanwhile: the server's version
        // wins. The folder is read again from the start so the message shows
        // what the server has (or goes if it is gone).
        save_key(ctx, config.id, &folder, "0").await?;
    }
    Ok(())
}

async fn move_item(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    action: &repo::actions::PendingAction,
) -> Result<()> {
    let account_id = config.id;
    let Some(message_id) = action.message_id else {
        return Ok(());
    };
    let Some((server_id, source)) = server_item_of(ctx, account_id, message_id).await? else {
        return Ok(());
    };
    let target = action.payload["targetFolderId"]
        .as_i64()
        .ok_or_else(|| CoreError::NotFound("target folder for a queued move".into()))?;
    let destination = server_folder_of(ctx, account_id, target)
        .await?
        .ok_or_else(|| {
            CoreError::Other("the destination folder is not an ActiveSync folder".into())
        })?;
    if destination == source {
        return Ok(());
    }
    let request = Node::el("Move", "MoveItems").with(
        Node::el("Move", "Move")
            .with(Node::text("Move", "SrcMsgId", &server_id))
            .with(Node::text("Move", "SrcFldId", &source))
            .with(Node::text("Move", "DstFldId", &destination)),
    );
    let answer = session.run("MoveItems", Some(&request)).await?;
    let response = answer
        .as_ref()
        .and_then(|node| node.child("Move", "Response"))
        .ok_or_else(|| CoreError::Network("The server sent no answer to the move.".into()))?;
    let new_id = match response.child_text("Move", "Status").map(str::trim) {
        // 3: moved. 4: already there.
        Some("3") => response
            .child_text("Move", "DstMsgId")
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty()),
        Some("4") => return Ok(()),
        // 1 (the source folder does not hold the item) and 5 (the move
        // failed): the message was moved or deleted on the server meanwhile.
        // The server's state wins; this change is dropped, the folder is
        // read again from the start and the person is told.
        Some("1" | "5") => {
            server_wins_over_move(ctx, account_id, &source).await?;
            return Ok(());
        }
        Some("2") => {
            return Err(CoreError::NotFound(
                "destination folder on the server".into(),
            ));
        }
        Some("7") => {
            return Err(CoreError::Other(
                "the server could not move the message (an item with that name exists)".into(),
            ));
        }
        other => {
            return Err(CoreError::Network(format!(
                "The server could not move the message (status {}).",
                other.unwrap_or("?")
            )));
        }
    };
    ctx.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM activesync_messages WHERE account_id = ?1 AND server_id = ?2",
                params![account_id, server_id],
            )?;
            // Without a new id the message is linked again when the server
            // reports it in its new folder.
            if let Some(new_id) = new_id {
                tx.execute(
                    "INSERT OR REPLACE INTO activesync_messages (account_id, server_id, message_id, folder_id)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![account_id, new_id, message_id, target],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
}

/// A queued move found the message gone from where it was. Keep what the
/// server has: read the source folder again (it reports the message's new
/// place or its removal) and say so.
async fn server_wins_over_move(ctx: &SyncCtx, account_id: i64, source: &str) -> Result<()> {
    save_key(ctx, account_id, source, "0").await?;
    ctx.bus.emit(CoreEvent::Notice {
        account_id,
        message: "A message could not be moved because it was moved or deleted on the server \
                  meanwhile. The server's version was kept."
            .into(),
    });
    Ok(())
}

async fn delete_item(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    action: &repo::actions::PendingAction,
) -> Result<()> {
    let account_id = config.id;
    let Some(message_id) = action.message_id else {
        return Ok(());
    };
    if crate::sync::is_local_only_draft(ctx, message_id).await? {
        return crate::sync::finish_permanent_delete(ctx, Some(message_id)).await;
    }
    if let Some((server_id, folder)) = server_item_of(ctx, account_id, message_id).await? {
        let commands = Node::el("AirSync", "Commands").with(
            Node::el("AirSync", "Delete").with(Node::text("AirSync", "ServerId", &server_id)),
        );
        // Not "as a move to Deleted Items": this one is meant to be gone.
        let page = send_commands(ctx, account_id, session, &folder, commands, Some(false)).await?;
        let _ = command_status(&page, &server_id)?;
        let id = server_id.clone();
        ctx.db
            .write(move |conn| {
                conn.execute(
                    "DELETE FROM activesync_messages WHERE account_id = ?1 AND server_id = ?2",
                    params![account_id, id],
                )?;
                Ok(())
            })
            .await?;
    }
    crate::sync::finish_permanent_delete(ctx, Some(message_id)).await
}

async fn empty_trash(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    action: &repo::actions::PendingAction,
) -> Result<()> {
    let account_id = config.id;
    let folder_id = action.payload["folderId"]
        .as_i64()
        .ok_or_else(|| CoreError::NotFound("Trash folder for a queued purge".into()))?;
    let folder = ctx
        .db
        .read(move |conn| repo::folders::get(conn, folder_id))
        .await?
        .ok_or_else(|| CoreError::NotFound("Trash folder".into()))?;
    if folder.account_id != account_id || folder.role.as_deref() != Some(roles::TRASH) {
        return Err(CoreError::Other(
            "the queued Trash folder belongs to another account".into(),
        ));
    }
    let server_folder = server_folder_of(ctx, account_id, folder_id)
        .await?
        .ok_or_else(|| CoreError::NotFound("Deleted Items folder".into()))?;
    let snapshot = crate::sync::snapshot_trash_ids(ctx, account_id).await?;
    let request = Node::el("ItemOperations", "ItemOperations").with(
        Node::el("ItemOperations", "EmptyFolderContents").with(Node::text(
            "AirSync",
            "CollectionId",
            &server_folder,
        )),
    );
    let answer = session.run("ItemOperations", Some(&request)).await?;
    let answer = answer
        .ok_or_else(|| CoreError::Network("The server sent no answer to the purge.".into()))?;
    check_item_operations(&answer)?;
    if let Some(status) = answer
        .child("ItemOperations", "Response")
        .and_then(|response| response.child("ItemOperations", "EmptyFolderContents"))
        .and_then(|empty| empty.child_text("ItemOperations", "Status"))
        && status.trim() != "1"
    {
        return Err(CoreError::Network(format!(
            "The server could not empty the folder (status {}).",
            status.trim()
        )));
    }
    crate::sync::finish_empty_trash(ctx, account_id, snapshot).await
}

async fn execute(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    action: &repo::actions::PendingAction,
) -> Result<()> {
    match action.kind.as_str() {
        "mark_read" | "mark_unread" | "star" | "unstar" => {
            change_item(ctx, config, session, action).await
        }
        "archive" | "unarchive" | "trash" | "spam" | "not_spam" | "move" => {
            move_item(ctx, config, session, action).await
        }
        "delete_permanently" => delete_item(ctx, config, session, action).await,
        "empty_trash" => empty_trash(ctx, config, session, action).await,
        "save_draft" => {
            let Some(draft_id) = action.payload["draftId"].as_i64().or(action.message_id) else {
                return Ok(());
            };
            // Read the Drafts folder first: a draft that someone changed on
            // the server meanwhile is noticed (and flagged on this action)
            // before it would be replaced.
            read_drafts_first(ctx, config, session).await?;
            let keep_both = server_edited(ctx, action.id).await;
            super::send::push_draft(ctx, config, session, draft_id, keep_both).await
        }
        "delete_draft" => match (
            action.payload["serverId"].as_str(),
            action.payload["folderServerId"].as_str(),
        ) {
            (Some(server_id), Some(folder)) => {
                super::send::delete_remote_draft(ctx, config, session, folder, server_id).await
            }
            _ => Ok(()),
        },
        // Snoozes stay in the app database.
        "snooze" | "unsnooze" => Ok(()),
        other => {
            tracing::warn!("activesync: unsupported queued action {other}");
            Ok(())
        }
    }
}

/// Read the Drafts folder before a draft is saved. A read that fails stops the
/// save (it is tried again later): going ahead would replace a copy that
/// someone changed on the server without ever having seen the change.
async fn read_drafts_first(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
) -> Result<()> {
    let folders = super::folders::map_folders(ctx, config.id).await?;
    let Some(mut drafts) = folders
        .into_iter()
        .find(|folder| folder.role == Some(roles::DRAFTS))
    else {
        // No Drafts folder is known: there is no server copy to protect.
        return Ok(());
    };
    let mut budget = mail::Budget::new();
    mail::sync_folder(ctx, config, session, &mut drafts, &mut budget).await?;
    Ok(())
}

/// Whether the read that came before the save found the draft changed on the
/// server (see `mail::apply`).
async fn server_edited(ctx: &SyncCtx, action_id: i64) -> bool {
    ctx.db
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT json_extract(payload, '$.serverEdited') FROM pending_actions WHERE id = ?1",
                    params![action_id],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten()
                == Some(1))
        })
        .await
        .unwrap_or(false)
}

/// Kinds the protocol or this client cannot carry out; they fail at once with
/// the reason instead of retrying for nothing.
fn unsupported_reason(kind: &str) -> Option<&'static str> {
    match kind {
        "add_label" | "remove_label" => Some(
            "Labels are not kept on an ActiveSync server; they cannot be changed for this account.",
        ),
        _ => None,
    }
}

/// Send what is waiting in the action queue (not the sends: the send
/// dispatcher has them).
pub(crate) async fn run_due_actions(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
) -> Result<()> {
    let account_id = config.id;
    let actions = ctx
        .db
        .read(move |conn| repo::actions::due_except_send(conn, account_id, now_ms(), 50))
        .await?;
    for action in actions {
        let action_id = action.id;
        if !ctx
            .db
            .write(move |conn| repo::actions::try_claim(conn, action_id))
            .await?
        {
            continue;
        }
        if let Some(reason) = unsupported_reason(&action.kind) {
            ctx.db
                .write(move |conn| {
                    repo::actions::set_state(conn, action_id, "failed", Some(reason))
                })
                .await?;
            ctx.bus.emit(CoreEvent::ActionState {
                action_id,
                state: "failed".into(),
                error: Some(reason.to_owned()),
            });
            continue;
        }
        match execute(ctx, config, session, &action).await {
            Ok(()) => {
                ctx.db
                    .write(move |conn| repo::actions::set_state(conn, action_id, "done", None))
                    .await?;
                ctx.bus.emit(CoreEvent::ActionState {
                    action_id,
                    state: "done".into(),
                    error: None,
                });
            }
            Err(error @ (CoreError::Auth(_) | CoreError::NeedsReauth)) => {
                let message = error.to_string();
                ctx.db
                    .write(move |conn| {
                        repo::actions::bump_attempt(conn, action_id, now_ms() + 60_000, &message)
                    })
                    .await?;
                return Err(error);
            }
            // No connection says nothing about the action: keep its retry
            // budget and wait for the network.
            Err(CoreError::Offline) => {
                let retry_at = now_ms() + 60_000;
                ctx.db
                    .write(move |conn| {
                        repo::actions::defer_offline(conn, action_id, retry_at, "offline")
                    })
                    .await?;
                return Err(CoreError::Offline);
            }
            Err(error) => {
                let message = error.to_string();
                let attempts = action.attempts + 1;
                let saved = message.clone();
                if attempts >= MAX_ACTION_ATTEMPTS || matches!(error, CoreError::NotFound(_)) {
                    ctx.db
                        .write(move |conn| {
                            repo::actions::set_state(conn, action_id, "failed", Some(&saved))
                        })
                        .await?;
                    ctx.bus.emit(CoreEvent::ActionState {
                        action_id,
                        state: "failed".into(),
                        error: Some(message),
                    });
                } else {
                    let retry_at = now_ms() + (1_i64 << attempts.min(8)) * 1000 + action_id % 997;
                    ctx.db
                        .write(move |conn| {
                            repo::actions::bump_attempt(conn, action_id, retry_at, &saved)
                        })
                        .await?;
                    tracing::warn!(account_id, action_id, kind = %action.kind, error = %message, "activesync action retry scheduled");
                }
            }
        }
    }
    Ok(())
}

/// Read the whole of a message that was cached cut short (or fetch it again)
/// and replace the cached copy: text, attachments, search entry.
pub(crate) async fn fetch_full_body(
    ctx: &SyncCtx,
    config: &AccountConfig,
    message_id: i64,
) -> Result<()> {
    let account_id = config.id;
    let Some((server_id, folder)) = server_item_of(ctx, account_id, message_id).await? else {
        return Err(CoreError::NotFound("message".into()));
    };
    let mut session = open_session(ctx, config).await?;
    let item = fetch_item(&mut session, &folder, &server_id)
        .await?
        .ok_or_else(|| CoreError::NotFound("the message is no longer on the server".into()))?;
    let raw = match &item.body {
        Some(body) if body.kind == 4 && !body.truncated && !body.data.is_empty() => {
            body.data.clone()
        }
        _ => {
            let mut item = item;
            let mut partial = false;
            mail::rebuild_from_fields(&mut session, account_id, &mut item, &mut partial).await
        }
    };
    let parsed = crate::mime::parse_message(&raw)?;
    let cache_dir = ctx.paths.mail_dir(account_id);
    let thread_id = ctx
        .db
        .write(move |conn| {
            std::fs::create_dir_all(&cache_dir)?;
            let tx = conn.transaction()?;
            let (thread_id, raw_path): (i64, Option<String>) = tx
                .query_row(
                    "SELECT thread_id, raw_path FROM messages WHERE id = ?1 AND account_id = ?2",
                    params![message_id, account_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| CoreError::NotFound("message".into()))?;
            let path = match raw_path {
                Some(path) => std::path::PathBuf::from(path),
                None => cache_dir.join(format!("{message_id}.local.eml")),
            };
            crate::vault::write(&path, &raw)?;
            let has_attachments = parsed.attachments.iter().any(|a| !a.is_inline);
            repo::messages::store_body(
                &tx,
                message_id,
                parsed.text.as_deref(),
                parsed.html.as_deref(),
                Some(&path.to_string_lossy()),
                has_attachments,
                Some(&parsed.snippet),
            )?;
            // A read receipt the sender asked for, to be offered in the reader.
            repo::messages::set_receipt_request(
                &tx,
                message_id,
                parsed.headers.receipt_to.as_deref(),
            )?;
            if let Some(receipt) = &parsed.headers.returned_receipt {
                repo::returned_receipts::record(&tx, message_id, receipt)?;
            }
            tx.execute(
                "UPDATE messages SET size = ?2 WHERE id = ?1",
                params![message_id, raw.len() as i64],
            )?;
            let attachments = parsed
                .attachments
                .iter()
                .map(|attachment| repo::messages::NewAttachment {
                    message_id,
                    part_id: Some(&attachment.part_id),
                    filename: attachment.filename.as_deref(),
                    mime_type: attachment.mime_type.as_deref(),
                    size: Some(attachment.size),
                    content_id: attachment.content_id.as_deref(),
                    is_inline: attachment.is_inline,
                })
                .collect::<Vec<_>>();
            repo::messages::replace_attachments(&tx, message_id, &attachments)?;
            repo::search::index_message(&tx, message_id)?;
            repo::threads::recompute(&tx, thread_id)?;
            tx.commit()?;
            Ok(thread_id)
        })
        .await?;
    ctx.bus.emit(CoreEvent::MailUpdated {
        thread_ids: vec![thread_id],
    });
    Ok(())
}

/// Answers the reading pane's requests: a body that was cut is completed,
/// attachments come from the stored copy.
pub(crate) async fn body_actor(
    ctx: SyncCtx,
    config: AccountConfig,
    mut rx: mpsc::Receiver<PriorityFetchCmd>,
) {
    while let Some(command) = rx.recv().await {
        match command {
            PriorityFetchCmd::Body(message_id) => {
                if let Err(error) = fetch_full_body(&ctx, &config, message_id).await {
                    tracing::warn!(account_id = config.id, %error, "activesync: could not read a whole message");
                    // The cut text stays; opening the message tries again.
                    let _ = ctx
                        .db
                        .write(move |conn| repo::messages::cancel_body_fetch(conn, message_id))
                        .await;
                }
            }
            PriorityFetchCmd::Original { complete, .. } => {
                let _ = complete.send(Err(
                    "this kind of account cannot download the original message directly".into(),
                ));
            }
            PriorityFetchCmd::Attachment {
                attachment_id,
                complete,
            } => {
                let result = crate::nntp::attachment_bytes(&ctx, attachment_id)
                    .await
                    .map_err(|error| error.to_string());
                let _ = complete.send(result);
            }
        }
    }
}
