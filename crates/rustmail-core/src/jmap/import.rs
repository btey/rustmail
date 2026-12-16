//! Filing a message from a file into a JMAP mailbox: the raw message is
//! uploaded as a blob and `Email/import` places it in the mailbox with the
//! read and starred keywords it had. (Saving a draft does the same.)

use super::client::{self, ConnectedClient};
use crate::error::{CoreError, Result};

/// Upload `raw` and import it into `mailbox_id`.
pub(crate) async fn import_raw(
    connected: &ConnectedClient,
    mailbox_id: &str,
    raw: Vec<u8>,
    seen: bool,
    flagged: bool,
) -> Result<()> {
    let mut uploaded = connected
        .client
        .upload(Some(&connected.account_id), raw, Some("message/rfc822"))
        .await
        .map_err(client::map_error)?;
    let blob_id = uploaded.take_blob_id();
    let mut keywords: Vec<&str> = Vec::new();
    if seen {
        keywords.push("$seen");
    }
    if flagged {
        keywords.push("$flagged");
    }
    let mut request = connected.request();
    let import = request
        .import_email()
        .account_id(&connected.account_id)
        .email(blob_id)
        .mailbox_ids([mailbox_id.to_owned()])
        .keywords(keywords);
    let create_id = import.create_id();
    request
        .send_import_email()
        .await
        .map_err(client::map_error)?
        .created(&create_id)
        .map_err(client::map_error)?
        .id()
        .ok_or_else(|| CoreError::Jmap("Email/import returned no id".into()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn session(origin: &str) -> Value {
        let mail = json!({
            "maxMailboxesPerEmail": null, "maxMailboxDepth": 10,
            "maxSizeMailboxName": 255, "maxSizeAttachmentsPerEmail": 50_000_000,
            "emailQuerySortOptions": ["receivedAt"], "mayCreateTopLevelMailbox": true
        });
        let submission = json!({ "maxDelayedSend": 0, "submissionExtensions": [] });
        json!({
            "capabilities": {
                "urn:ietf:params:jmap:core": {
                    "maxSizeUpload": 50_000_000, "maxConcurrentUpload": 4,
                    "maxSizeRequest": 10_000_000, "maxConcurrentRequests": 4,
                    "maxCallsInRequest": 16, "maxObjectsInGet": 500,
                    "maxObjectsInSet": 500, "collationAlgorithms": []
                },
                "urn:ietf:params:jmap:mail": mail,
                "urn:ietf:params:jmap:submission": submission,
            },
            "accounts": { "a1": {
                "name": "Test", "isPersonal": true, "isReadOnly": false,
                "accountCapabilities": {
                    "urn:ietf:params:jmap:mail": mail,
                    "urn:ietf:params:jmap:submission": submission,
                },
            }},
            "primaryAccounts": { "urn:ietf:params:jmap:mail": "a1" },
            "username": "me@example.test",
            "apiUrl": format!("{origin}/api"),
            "downloadUrl": format!("{origin}/download/{{accountId}}/{{blobId}}/{{name}}?accept={{type}}"),
            "uploadUrl": format!("{origin}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{origin}/events?types={{types}}&closeafter={{closeafter}}&ping={{ping}}"),
            "state": "session-1"
        })
    }

    /// A JMAP server that takes an upload and an `Email/import`; it keeps
    /// what it was sent (the uploaded bytes and the import call).
    #[allow(clippy::type_complexity)]
    async fn jmap_server() -> (String, Arc<Mutex<(Vec<u8>, Value)>>) {
        let seen = Arc::new(Mutex::new((Vec::new(), Value::Null)));
        let kept = Arc::clone(&seen);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let known = origin.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (kept, known) = (Arc::clone(&kept), known.clone());
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let get = line.starts_with("GET ");
                    let upload = line.contains("/upload/");
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        stream.read_line(&mut header).await.unwrap();
                        if header.trim().is_empty() {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    let answer = if get {
                        session(&known)
                    } else if upload {
                        let size = body.len();
                        kept.lock().unwrap().0 = body;
                        json!({ "accountId": "a1", "blobId": "B1",
                                "type": "message/rfc822", "size": size })
                    } else {
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        let call = request["methodCalls"][0].clone();
                        assert_eq!(call[0], "Email/import");
                        kept.lock().unwrap().1 = call[1].clone();
                        let create_id = call[1]["emails"]
                            .as_object()
                            .unwrap()
                            .keys()
                            .next()
                            .unwrap()
                            .clone();
                        json!({ "methodResponses": [[
                            "Email/import",
                            { "accountId": "a1", "oldState": null, "newState": "2",
                              "created": { create_id: { "id": "E1", "blobId": "B1",
                                                         "threadId": "T1", "size": 10 } } },
                            call[2],
                        ]], "sessionState": "session-1" })
                    };
                    let body = answer.to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
                });
            }
        });
        (origin, seen)
    }

    #[tokio::test]
    async fn a_message_is_uploaded_and_imported_with_its_marks() {
        let (origin, seen) = jmap_server().await;
        let connected = super::super::client::connect_with(
            "me@example.test",
            "me@example.test",
            "secret",
            &origin,
            Some("a1"),
        )
        .await
        .unwrap();
        let raw = b"From: a@example.org\r\nSubject: hi\r\n\r\nbody\r\n".to_vec();
        import_raw(&connected, "mb-archive", raw.clone(), true, true)
            .await
            .unwrap();
        let (uploaded, call) = seen.lock().unwrap().clone();
        assert_eq!(uploaded, raw);
        let email = call["emails"].as_object().unwrap().values().next().unwrap();
        assert_eq!(email["blobId"], "B1");
        assert_eq!(email["mailboxIds"], json!({ "mb-archive": true }));
        assert_eq!(
            email["keywords"],
            json!({ "$seen": true, "$flagged": true })
        );
    }
}
