//! Sending and drafts of an ActiveSync account.
//!
//! A message goes out with `SendMail` (protocol 14.0 and later) carrying its
//! MIME, or with `SmartReply` / `SmartForward` when it answers a message of
//! this server, so the server also marks the original as answered. The server
//! files the copy in Sent Items (`SaveInSentItems`); Rustmail does not append
//! one itself.
//!
//! A send is never repeated by itself when its answer may have been lost: the
//! Sent Items folder is read for the message's own Message-ID, and only a copy
//! there proves it went out. Without that proof the send stays reported as
//! uncertain and the person decides.

use super::client::CommandOptions;
use super::folders::MailFolder;
use super::mail::{self, Budget};
use super::mail_actions::{open_session, send_commands};
use super::session::Session;
use super::store;
use super::wbxml::Node;
use crate::error::{CoreError, Result};
use crate::events::CoreEvent;
use crate::models::{AccountConfig, roles};
use crate::sync::engine::SyncCtx;
use rusqlite::{OptionalExtension, params};
use std::time::Duration;

const SEND_TIMEOUT: Duration = Duration::from_secs(120);
/// How often, and how long apart, Sent Items is read to find the copy of a
/// message whose answer was lost.
const CONFIRM_ATTEMPTS: usize = 3;
const CONFIRM_WAIT: Duration = Duration::from_secs(2);

/// The value of a header in the head of a built message (unfolded, trimmed).
fn header_value(raw: &[u8], name: &str) -> Option<String> {
    let end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut found: Option<String> = None;
    for line in head.split("\r\n") {
        if line.starts_with([' ', '\t']) {
            if let Some(value) = found.as_mut() {
                value.push_str(line.trim());
            }
        } else if found.is_some() {
            break;
        } else if let Some((key, value)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case(name)
        {
            found = Some(value.trim().to_owned());
        }
    }
    found.filter(|value| !value.is_empty())
}

fn at_least_14(version: &str) -> bool {
    version.starts_with("14.") || version.starts_with("16.")
}

/// What a draft answers: the command to use and the item it answers.
struct Reply {
    command: &'static str,
    folder: String,
    item: String,
}

async fn reply_target(ctx: &SyncCtx, account_id: i64, draft_id: i64) -> Result<Option<Reply>> {
    let row: Option<(String, String, String)> = ctx
        .db
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT dm.mode, am.server_id, fm.server_id
                     FROM drafts_meta dm
                     JOIN activesync_messages am
                       ON am.account_id = ?1 AND am.message_id = dm.in_reply_to_message_id
                     JOIN activesync_folder_map fm
                       ON fm.account_id = am.account_id AND fm.folder_id = am.folder_id
                     WHERE dm.message_id = ?2",
                    params![account_id, draft_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?)
        })
        .await?;
    Ok(row.and_then(|(mode, item, folder)| {
        let mode = mode.to_ascii_lowercase();
        let command = if mode.contains("forward") {
            "SmartForward"
        } else if mode.contains("reply") {
            "SmartReply"
        } else {
            return None;
        };
        Some(Reply {
            command,
            folder,
            item,
        })
    }))
}

fn client_id_of(message_id: Option<&str>) -> String {
    let safe: String = message_id
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(64)
        .collect();
    if safe.is_empty() {
        format!("{:032x}", rand::random::<u128>())
    } else {
        safe
    }
}

/// Send the built message (`raw`) of `draft_id`.
pub(crate) async fn send_raw(
    ctx: &SyncCtx,
    config: &AccountConfig,
    draft_id: i64,
    raw: &[u8],
) -> Result<()> {
    let account_id = config.id;
    let mut session = open_session(ctx, config).await?;
    let version = session.client.version().to_owned();
    if !at_least_14(&version) {
        return Err(CoreError::Other(format!(
            "Sending needs ActiveSync 14.0 or newer; this server offers {version}."
        )));
    }
    let message_id = header_value(raw, "message-id");
    let client_id = client_id_of(message_id.as_deref());
    let mut reply = reply_target(ctx, account_id, draft_id).await?;
    if let Some(found) = &reply
        && !session.server_info().supports(found.command)
    {
        reply = None;
    }
    let command = reply.as_ref().map_or("SendMail", |found| found.command);
    let mut request =
        Node::el("ComposeMail", command).with(Node::text("ComposeMail", "ClientId", &client_id));
    if let Some(found) = &reply {
        request.push(
            Node::el("ComposeMail", "Source")
                .with(Node::text("ComposeMail", "FolderId", &found.folder))
                .with(Node::text("ComposeMail", "ItemId", &found.item)),
        );
    }
    request.push(Node::el("ComposeMail", "SaveInSentItems"));
    if reply.is_some() {
        // The message already holds the quoted text the person saw.
        request.push(Node::el("ComposeMail", "ReplaceMime"));
    }
    request.push(Node::opaque("ComposeMail", "Mime", raw.to_vec()));
    let options = CommandOptions {
        timeout: SEND_TIMEOUT,
        max_response: 1024 * 1024,
        uncertain: true,
    };
    match session.run_with(command, Some(&request), &options).await {
        Ok(None) => {}
        Ok(Some(answer)) => {
            // An answer body is an error report.
            let status = answer
                .child_text("ComposeMail", "Status")
                .map(str::trim)
                .unwrap_or("1");
            if status != "1" {
                return Err(CoreError::Other(format!(
                    "The server refused the message (send status {status})."
                )));
            }
        }
        Err(CoreError::SendUncertain(note)) => {
            if !confirm_in_sent(ctx, config, &mut session, draft_id).await {
                return Err(CoreError::SendUncertain(format!(
                    "{note}; Sent Items holds no copy of it yet, so it is not sent again automatically"
                )));
            }
            tracing::info!(
                account_id,
                "activesync send: the answer was lost but Sent Items holds the message"
            );
        }
        Err(error) => return Err(error),
    }
    // The server's copy of the draft (if one was pushed) is not wanted now.
    discard_after_send(ctx, config, &mut session, draft_id).await;
    Ok(())
}

/// Whether Sent Items now holds the message of `draft_id`: the folder is read
/// and a copy with the same Message-ID is linked to the draft's row.
async fn confirm_in_sent(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    draft_id: i64,
) -> bool {
    let account_id = config.id;
    let sent: Option<(String, i64, String)> = ctx
        .db
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT fm.server_id, fm.folder_id, COALESCE(af.sync_key, '0')
                     FROM activesync_folder_map fm
                     JOIN folders f ON f.id = fm.folder_id
                     LEFT JOIN activesync_folders af
                       ON af.account_id = fm.account_id AND af.server_id = fm.server_id
                     WHERE fm.account_id = ?1 AND f.role = ?2",
                    params![account_id, roles::SENT],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?)
        })
        .await
        .ok()
        .flatten();
    let Some((server_id, folder_id, sync_key)) = sent else {
        return false;
    };
    let mut folder = MailFolder {
        server_id,
        folder_id,
        role: Some(roles::SENT),
        folder_type: 5,
        name: "Sent Items".into(),
        sync_key,
    };
    for attempt in 0..CONFIRM_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(CONFIRM_WAIT).await;
        }
        let mut budget = Budget::new();
        if mail::sync_folder(ctx, config, session, &mut folder, &mut budget)
            .await
            .is_err()
        {
            continue;
        }
        let linked = ctx
            .db
            .read(move |conn| {
                Ok(conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM activesync_messages WHERE account_id = ?1 AND message_id = ?2)",
                    params![account_id, draft_id],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .await
            .unwrap_or(false);
        if linked {
            return true;
        }
    }
    false
}

/// Best effort: remove the server copy of a draft that was just sent.
async fn discard_after_send(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    draft_id: i64,
) {
    let account_id = config.id;
    let mapped: Option<(String, String)> = ctx
        .db
        .write(move |conn| {
            let row = conn
                .query_row(
                    "SELECT am.server_id, fm.server_id FROM activesync_messages am
                     JOIN activesync_folder_map fm
                       ON fm.account_id = am.account_id AND fm.folder_id = am.folder_id
                     JOIN folders f ON f.id = am.folder_id
                     WHERE am.account_id = ?1 AND am.message_id = ?2 AND f.role = ?3",
                    params![account_id, draft_id, roles::DRAFTS],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if row.is_some() {
                // Unlinked first, so the Sent copy can be adopted by its
                // Message-ID.
                conn.execute(
                    "DELETE FROM activesync_messages WHERE account_id = ?1 AND message_id = ?2",
                    params![account_id, draft_id],
                )?;
            }
            Ok(row)
        })
        .await
        .ok()
        .flatten();
    if let Some((server_id, folder)) = mapped {
        let _ = delete_on_server(ctx, account_id, session, &folder, &server_id).await;
    }
}

async fn delete_on_server(
    ctx: &SyncCtx,
    account_id: i64,
    session: &mut Session,
    folder: &str,
    server_id: &str,
) -> Result<()> {
    let commands = Node::el("AirSync", "Commands")
        .with(Node::el("AirSync", "Delete").with(Node::text("AirSync", "ServerId", server_id)));
    let page = send_commands(ctx, account_id, session, folder, commands, Some(false)).await?;
    match page
        .responses
        .iter()
        .find(|(id, _)| id == server_id)
        .map(|(_, status)| status.as_str())
    {
        None | Some("1" | "8") => Ok(()),
        Some(other) => Err(CoreError::Network(format!(
            "The server refused to delete the draft (status {other})."
        ))),
    }
}

/// Make the server's copy of a local draft match the local one. Only protocol
/// 16.0 and later can store a draft; before that the draft stays on this
/// computer.
///
/// With `keep_both` the draft was also changed on the server: the server's
/// copy is left where it is (it is read back as a draft of its own) and the
/// person is told, instead of the server's changes being thrown away.
pub(crate) async fn push_draft(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    draft_id: i64,
    keep_both: bool,
) -> Result<()> {
    let account_id = config.id;
    if !session.client.version().starts_with("16.") {
        return Ok(());
    }
    // Sent or deleted meanwhile: nothing to push.
    let still_draft: Option<i64> = ctx
        .db
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT folder_id FROM messages WHERE id = ?1 AND is_draft = 1",
                    params![draft_id],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten())
        })
        .await?;
    if still_draft.is_none() {
        return Ok(());
    }
    let drafts: Option<(String, i64)> = ctx
        .db
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT fm.server_id, fm.folder_id FROM activesync_folder_map fm
                     JOIN folders f ON f.id = fm.folder_id
                     WHERE fm.account_id = ?1 AND f.role = ?2",
                    params![account_id, roles::DRAFTS],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
        .await?;
    let Some((drafts_server, drafts_local)) = drafts else {
        return Ok(());
    };
    let parts = crate::exchange::draft::load_parts(ctx, draft_id).await?;
    let (message_id, raw) = crate::exchange::draft::build_raw(&parts).await?;
    let client_id = format!("d{}", client_id_of(Some(&message_id)));
    let previous: Option<String> = ctx
        .db
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT server_id FROM activesync_messages WHERE account_id = ?1 AND message_id = ?2",
                    params![account_id, draft_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await?;
    let commands = Node::el("AirSync", "Commands").with(
        Node::el("AirSync", "Add")
            .with(Node::text("AirSync", "ClientId", &client_id))
            .with(
                Node::el("AirSync", "ApplicationData").with(
                    Node::el("AirSyncBase", "Body")
                        .with(Node::text("AirSyncBase", "Type", "4"))
                        .with(Node::opaque("AirSyncBase", "Data", raw)),
                ),
            ),
    );
    let page = send_commands(ctx, account_id, session, &drafts_server, commands, None).await?;
    match page
        .responses
        .iter()
        .find(|(id, _)| *id == client_id)
        .map(|(_, status)| status.as_str())
    {
        None | Some("1") => {}
        Some(other) => {
            return Err(CoreError::Network(format!(
                "The server refused to store the draft (status {other})."
            )));
        }
    }
    let new_id = page
        .added
        .iter()
        .find(|(client, _)| *client == client_id)
        .map(|(_, server)| server.clone());
    let stable = message_id.clone();
    let linked = new_id.clone();
    let kept = ctx
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let still_draft: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ?1 AND is_draft = 1)",
                params![draft_id],
                |row| row.get(0),
            )?;
            if still_draft {
                tx.execute(
                    "UPDATE messages SET message_id = ?2 WHERE id = ?1 AND is_draft = 1",
                    params![draft_id, stable],
                )?;
                tx.execute(
                    "DELETE FROM activesync_messages WHERE account_id = ?1 AND message_id = ?2",
                    params![account_id, draft_id],
                )?;
                if let Some(server_id) = linked {
                    tx.execute(
                        "INSERT OR REPLACE INTO activesync_messages (account_id, server_id, message_id, folder_id)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![account_id, server_id, draft_id, drafts_local],
                    )?;
                }
            }
            tx.commit()?;
            Ok(still_draft)
        })
        .await?;
    // The copy made before is replaced (or, if the draft was sent or deleted
    // while this one was stored, this one is not wanted).
    if !kept {
        if let Some(server_id) = new_id {
            let _ = delete_on_server(ctx, account_id, session, &drafts_server, &server_id).await;
        }
    } else if let Some(old) = previous
        && Some(&old) != new_id.as_ref()
    {
        if keep_both {
            // Read the folder from the start: the server's copy, now
            // unlinked from the local draft, arrives as a message of its own.
            let (server, folder_server) = (drafts_server.clone(), account_id);
            ctx.db
                .write(move |conn| store::save_folder_key(conn, folder_server, &server, "0"))
                .await?;
            ctx.bus.emit(CoreEvent::Notice {
                account_id,
                message: "A draft was changed here and on the server. Both copies were kept."
                    .into(),
            });
        } else {
            delete_on_server(ctx, account_id, session, &drafts_server, &old).await?;
        }
    }
    Ok(())
}

/// Remove the server copy of a draft that was deleted here.
pub(crate) async fn delete_remote_draft(
    ctx: &SyncCtx,
    config: &AccountConfig,
    session: &mut Session,
    folder: &str,
    server_id: &str,
) -> Result<()> {
    delete_on_server(ctx, config.id, session, folder, server_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_id_is_read_from_the_head_only() {
        let raw = b"From: a@b.c\r\nMessage-ID:\r\n <abc@example.org>\r\nSubject: x\r\n\r\nMessage-ID: <body@x>\r\n";
        assert_eq!(
            header_value(raw, "message-id").as_deref(),
            Some("<abc@example.org>")
        );
        assert_eq!(
            header_value(b"Subject: x\r\n\r\nMessage-ID: <b@x>", "message-id"),
            None
        );
    }

    #[test]
    fn a_client_id_is_made_from_the_message_id_and_is_never_empty() {
        assert_eq!(client_id_of(Some("<ab.c@x.org>")), "abcxorg");
        assert_eq!(
            client_id_of(Some("<ab.c@x.org>")),
            client_id_of(Some("<ab.c@x.org>"))
        );
        assert!(!client_id_of(None).is_empty());
        assert!(client_id_of(Some(&"a".repeat(500))).len() <= 64);
    }

    #[test]
    fn only_protocols_14_and_16_can_send() {
        assert!(at_least_14("14.0") && at_least_14("14.1") && at_least_14("16.1"));
        assert!(!at_least_14("12.1"));
    }
}
