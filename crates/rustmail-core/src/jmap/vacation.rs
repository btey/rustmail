//! Automatic replies through JMAP's VacationResponse (RFC 8621 section 8), for
//! accounts that offer it without JMAP Sieve. Servers with JMAP Sieve (Stalwart,
//! Cyrus) keep the response as a Sieve script of their own: saving one there
//! would turn the user's own filters off or be refused, so those accounts are
//! left alone. Adapted from Flectar Mail.

use super::client::{ConnectedClient, map_error};
use crate::error::Result;
use crate::models::AutoReply;
use jmap_client::core::response::{VacationResponseGetResponse, VacationResponseSetResponse};
use jmap_client::vacation_response::VacationResponse;

const VACATION_CAPABILITY: &str = "urn:ietf:params:jmap:vacationresponse";
const SIEVE_CAPABILITY: &str = "urn:ietf:params:jmap:sieve";

/// Whether the app can keep this account's automatic replies as its
/// VacationResponse.
pub(crate) fn offered(connected: &ConnectedClient) -> bool {
    connected
        .client
        .session()
        .account(&connected.account_id)
        .is_some_and(|account| {
            account.capability(VACATION_CAPABILITY).is_some()
                && account.capability(SIEVE_CAPABILITY).is_none()
        })
}

/// The account's automatic replies.
pub(crate) async fn read(connected: &ConnectedClient) -> Result<AutoReply> {
    let mut request = connected.request();
    request
        .get_vacation_response()
        .account_id(&connected.account_id)
        .ids(["singleton"]);
    let response = request
        .send_single::<VacationResponseGetResponse>()
        .await
        .map_err(map_error)?
        .take_list()
        .pop();
    Ok(response.as_ref().map(reply).unwrap_or_default())
}

/// Saves `wanted`, and gives the replies as the server keeps them now.
pub(crate) async fn save(connected: &ConnectedClient, wanted: &AutoReply) -> Result<AutoReply> {
    let mut request = connected.request();
    request
        .set_vacation_response()
        .account_id(&connected.account_id)
        .update("singleton")
        .is_enabled(wanted.enabled)
        .from_date(wanted.starts_at.map(|at| at.div_euclid(1000)))
        // JMAP's end is the first moment without replies.
        .to_date(wanted.ends_at.map(|at| (at + 1).div_euclid(1000)))
        // Without a subject of its own, the server chooses one.
        .subject((!wanted.subject.is_empty()).then(|| wanted.subject.clone()))
        .text_body(Some(wanted.text.clone()))
        .html_body(None::<String>);
    request
        .send_single::<VacationResponseSetResponse>()
        .await
        .map_err(map_error)?
        .updated("singleton")
        .map_err(map_error)?;
    read(connected).await
}

fn reply(response: &VacationResponse) -> AutoReply {
    let text = response
        .text_body()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            response
                .html_body()
                .map(mail_parser::decoders::html::html_to_text)
        })
        .map(|text| text.trim().to_owned())
        .unwrap_or_default();
    AutoReply {
        enabled: response.is_enabled(),
        subject: response.subject().unwrap_or_default().to_owned(),
        text,
        starts_at: response.from_date().map(|at| at * 1000),
        ends_at: response.to_date().map(|at| at * 1000 - 1),
        ..AutoReply::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn session(origin: &str, sieve: bool) -> Value {
        let mail = json!({
            "maxMailboxesPerEmail": null, "maxMailboxDepth": 10,
            "maxSizeMailboxName": 255, "maxSizeAttachmentsPerEmail": 50_000_000,
            "emailQuerySortOptions": ["receivedAt"], "mayCreateTopLevelMailbox": true
        });
        let submission = json!({ "maxDelayedSend": 0, "submissionExtensions": [] });
        let mut account = json!({
            "urn:ietf:params:jmap:mail": mail.clone(),
            "urn:ietf:params:jmap:submission": submission.clone(),
            "urn:ietf:params:jmap:vacationresponse": {},
        });
        if sieve {
            account["urn:ietf:params:jmap:sieve"] = json!({});
        }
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
                "urn:ietf:params:jmap:vacationresponse": {},
            },
            "accounts": { "a1": {
                "name": "Test", "isPersonal": true, "isReadOnly": false,
                "accountCapabilities": account,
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

    /// A JMAP server that keeps one VacationResponse, with JMAP Sieve or not.
    async fn jmap_server(sieve: bool) -> (String, Arc<Mutex<Value>>) {
        let stored = Arc::new(Mutex::new(json!({ "id": "singleton", "isEnabled": false })));
        let kept = Arc::clone(&stored);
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
                        session(&known, sieve)
                    } else {
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        let call = &request["methodCalls"][0];
                        let response = match call[0].as_str().unwrap() {
                            "VacationResponse/get" => json!([
                                "VacationResponse/get",
                                { "accountId": "a1", "state": "1",
                                  "list": [kept.lock().unwrap().clone()], "notFound": [] },
                                call[2],
                            ]),
                            "VacationResponse/set" => {
                                let mut object = kept.lock().unwrap();
                                for (name, value) in
                                    call[1]["update"]["singleton"].as_object().unwrap()
                                {
                                    object[name] = value.clone();
                                }
                                json!([
                                    "VacationResponse/set",
                                    { "accountId": "a1", "oldState": "1", "newState": "2",
                                      "updated": { "singleton": null } },
                                    call[2],
                                ])
                            }
                            other => panic!("unexpected {other}"),
                        };
                        json!({ "methodResponses": [response], "sessionState": "session-1" })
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
        (origin, stored)
    }

    async fn connect(origin: &str) -> ConnectedClient {
        super::super::client::connect_with(
            "me@example.test",
            "me@example.test",
            "secret",
            origin,
            Some("a1"),
        )
        .await
        .unwrap()
    }

    fn away() -> AutoReply {
        AutoReply {
            enabled: true,
            subject: "Out of office".into(),
            text: "I'm away until Monday.\n\nAlex".into(),
            starts_at: Some(1_763_251_200_000),
            ends_at: Some(1_763_683_199_999),
            ..AutoReply::default()
        }
    }

    #[tokio::test]
    async fn replies_go_to_a_jmap_server_as_its_vacation_response() {
        let (origin, stored) = jmap_server(false).await;
        let connected = connect(&origin).await;
        assert!(offered(&connected));
        assert!(!read(&connected).await.unwrap().enabled);

        let reply = away();
        let saved = save(&connected, &reply).await.unwrap();
        // JMAP keeps whole seconds, so the end comes back to the second.
        assert_eq!(
            saved.ends_at,
            reply.ends_at.map(|at| (at + 1) / 1000 * 1000 - 1)
        );
        assert_eq!(
            AutoReply {
                ends_at: reply.ends_at,
                ..saved
            },
            reply
        );
        let object = stored.lock().unwrap().clone();
        assert_eq!(object["isEnabled"], true);
        assert_eq!(object["textBody"], reply.text);
        // The end is the first moment without replies: the next day's start.
        assert_eq!(object["toDate"], "2025-11-21T00:00:00Z");
        assert_eq!(object["fromDate"], "2025-11-16T00:00:00Z");

        // Switched off, with no dates and no subject of its own.
        let off = AutoReply {
            enabled: false,
            subject: String::new(),
            starts_at: None,
            ends_at: None,
            ..reply
        };
        let saved = save(&connected, &off).await.unwrap();
        assert!(!saved.enabled);
        assert_eq!(saved.ends_at, None);
    }

    #[tokio::test]
    async fn a_jmap_server_with_sieve_keeps_its_replies_to_itself() {
        let (origin, _) = jmap_server(true).await;
        assert!(!offered(&connect(&origin).await));
    }

    #[test]
    fn replies_are_on_until_their_last_day_ends() {
        let reply = away();
        assert!(reply.on_at(1_763_251_200_000));
        assert!(reply.on_at(1_763_683_199_998));
        assert!(!reply.on_at(1_763_683_199_999));
        assert!(
            !AutoReply {
                enabled: false,
                ..reply.clone()
            }
            .on_at(0)
        );
        assert!(
            AutoReply {
                ends_at: None,
                ..reply
            }
            .on_at(i64::MAX - 1)
        );
    }
}
