//! Automatic replies of a Microsoft 365 mailbox (Graph `mailboxSettings`),
//! the same ones Outlook and Outlook on the web show. Adapted from Flectar
//! Mail. The server sends the replies; this reads and writes the setting.
//!
//! Reading needs `MailboxSettings.Read`, which sign-in asks for; writing needs
//! `MailboxSettings.ReadWrite`, which the default scopes do not include. Add it
//! under the account's scopes and sign in again; until then a refusal is
//! reported as [`PERMISSION_NEEDED`].

use super::client::GraphMail;
use crate::error::{CoreError, Result};
use crate::models::AutoReply;
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{Value, json};

pub const PERMISSION_NEEDED: &str = "Saving automatic replies needs the Microsoft permission \
     MailboxSettings.ReadWrite. Add it to the account's scopes and sign in again.";

/// When only one end of the days is set, the other is this far away.
const OPEN_ENDED_DAYS: i64 = 3650;

impl GraphMail {
    fn mailbox_settings_url(&self) -> url::Url {
        self.endpoint(&["mailboxSettings"])
    }

    /// The mailbox's automatic replies.
    pub async fn auto_reply(&self) -> Result<AutoReply> {
        let mut url = self.mailbox_settings_url();
        url.query_pairs_mut()
            .append_pair("$select", "automaticRepliesSetting");
        let value = self
            .json(reqwest::Method::GET, url, None, &[])
            .await
            .map_err(permission)?;
        Ok(parse(&value["automaticRepliesSetting"]))
    }

    /// Saves `reply`; returns what the mailbox keeps now.
    pub async fn set_auto_reply(&self, reply: &AutoReply) -> Result<AutoReply> {
        if reply.domain_only {
            return Err(CoreError::Other(
                "Microsoft 365 cannot limit replies to the account's own domain; \
                 it can reply to contacts only, or to everyone."
                    .into(),
            ));
        }
        let body = json!({ "automaticRepliesSetting": setting(reply, Utc::now()) });
        self.json(
            reqwest::Method::PATCH,
            self.mailbox_settings_url(),
            Some(&body),
            &[],
        )
        .await
        .map_err(permission)?;
        self.auto_reply().await
    }
}

fn permission(error: CoreError) -> CoreError {
    match &error {
        CoreError::Other(text) if text.contains("403") || text.contains("ErrorAccessDenied") => {
            CoreError::Other(PERMISSION_NEEDED.into())
        }
        _ => error,
    }
}

fn html(text: &str) -> String {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        "<html><body>{}</body></html>",
        escaped.replace("\r\n", "\n").replace('\n', "<br>")
    )
}

fn time(at: i64) -> Value {
    let at = DateTime::<Utc>::from_timestamp_millis(at).unwrap_or_default();
    json!({"dateTime": at.format("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": "UTC"})
}

/// The `automaticRepliesSetting` for `reply`.
fn setting(reply: &AutoReply, now: DateTime<Utc>) -> Value {
    let audience = if reply.contacts_only {
        "contactsOnly"
    } else {
        "all"
    };
    let message = html(&reply.text);
    let mut value = json!({
        "status": "disabled",
        "externalAudience": audience,
        "internalReplyMessage": message,
        "externalReplyMessage": message,
    });
    if !reply.enabled {
        return value;
    }
    if reply.starts_at.is_none() && reply.ends_at.is_none() {
        value["status"] = json!("alwaysEnabled");
        return value;
    }
    let start = reply.starts_at.unwrap_or(now.timestamp_millis());
    let end = reply
        .ends_at
        .map(|at| at + 1)
        .unwrap_or(start + OPEN_ENDED_DAYS * 86_400_000);
    value["status"] = json!("scheduled");
    value["scheduledStartDateTime"] = time(start);
    value["scheduledEndDateTime"] = time(end);
    value
}

fn millis(value: &Value) -> Option<i64> {
    let text = value["dateTime"].as_str()?;
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|at| at.and_utc().timestamp_millis())
}

fn parse(value: &Value) -> AutoReply {
    let status = value["status"].as_str().unwrap_or("disabled");
    let message = value["externalReplyMessage"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| value["internalReplyMessage"].as_str())
        .unwrap_or_default();
    let scheduled = status == "scheduled";
    let starts_at = scheduled
        .then(|| millis(&value["scheduledStartDateTime"]))
        .flatten();
    let ends_at = scheduled
        .then(|| millis(&value["scheduledEndDateTime"]))
        .flatten()
        .map(|at| at - 1);
    let open_ended = starts_at
        .zip(ends_at)
        .is_some_and(|(s, e)| e - s > (OPEN_ENDED_DAYS - 2) * 86_400_000);
    AutoReply {
        enabled: status != "disabled",
        subject: String::new(),
        text: mail_parser::decoders::html::html_to_text(message)
            .trim()
            .to_owned(),
        starts_at,
        ends_at: if open_ended { None } else { ends_at },
        contacts_only: value["externalAudience"].as_str() == Some("contactsOnly"),
        domain_only: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::client::StaticToken;
    use crate::exchange::settings::{ExchangeCloud, ExchangeSettings};
    use crate::exchange::testing::{FakeServer, Reply};
    use std::sync::Arc;

    fn client(server: &FakeServer) -> GraphMail {
        let settings = ExchangeSettings {
            enabled: true,
            client_id: "facd6cff-a294-4415-b59f-c5b01937d7bd".into(),
            cloud: ExchangeCloud::Custom,
            custom_login_url: server.url(),
            custom_graph_url: format!("{}/graph", server.url()),
            ..ExchangeSettings::default()
        };
        GraphMail::new(&settings, Arc::new(StaticToken("TOKEN"))).unwrap()
    }

    #[test]
    fn days_are_scheduled_in_utc_and_end_on_their_last_millisecond() {
        let reply = AutoReply {
            enabled: true,
            text: "Away <soon>\nBack".into(),
            starts_at: Some(1_794_787_200_000),
            ends_at: Some(1_795_219_199_999),
            contacts_only: true,
            ..AutoReply::default()
        };
        let value = setting(&reply, Utc::now());
        assert_eq!(value["status"], "scheduled");
        assert_eq!(value["externalAudience"], "contactsOnly");
        assert_eq!(
            value["scheduledEndDateTime"]["dateTime"],
            "2026-11-21T00:00:00"
        );
        assert!(
            value["externalReplyMessage"]
                .as_str()
                .unwrap()
                .contains("Away &lt;soon&gt;<br>Back")
        );
        // What Graph sends back reads as what was written.
        let mut echoed = value.clone();
        for key in ["scheduledStartDateTime", "scheduledEndDateTime"] {
            let text = format!("{}.0000000", echoed[key]["dateTime"].as_str().unwrap());
            echoed[key]["dateTime"] = json!(text);
        }
        let back = parse(&echoed);
        assert_eq!(back.starts_at, reply.starts_at);
        assert_eq!(back.ends_at, reply.ends_at);
        assert!(back.contacts_only && back.enabled);
        assert_eq!(back.text, "Away <soon>\nBack");
    }

    #[test]
    fn replies_without_days_are_always_on_and_off_means_disabled() {
        let always = AutoReply {
            enabled: true,
            text: "Away".into(),
            ..AutoReply::default()
        };
        assert_eq!(setting(&always, Utc::now())["status"], "alwaysEnabled");
        let off = AutoReply {
            enabled: false,
            ..always
        };
        assert_eq!(setting(&off, Utc::now())["status"], "disabled");
        // A start with no end is not read back as a real last day.
        let open = AutoReply {
            enabled: true,
            text: "x".into(),
            starts_at: Some(1_794_787_200_000),
            ..AutoReply::default()
        };
        let mut echoed = setting(&open, Utc::now());
        echoed["scheduledStartDateTime"]["dateTime"] = json!("2026-11-16T00:00:00.0000000");
        assert_eq!(parse(&echoed).ends_at, None);
    }

    #[tokio::test]
    async fn the_mailbox_settings_are_read_and_patched() {
        let stored = Arc::new(std::sync::Mutex::new(json!({"status": "disabled"})));
        let state = stored.clone();
        let server = FakeServer::start(move |request| {
            assert_eq!(request.path, "/graph/v1.0/me/mailboxSettings");
            assert_eq!(request.header("authorization"), Some("Bearer TOKEN"));
            if request.method == "PATCH" {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                *state.lock().unwrap() = body["automaticRepliesSetting"].clone();
                return Reply::json(200, "{}");
            }
            Reply::json(
                200,
                &json!({"automaticRepliesSetting": *state.lock().unwrap()}).to_string(),
            )
        })
        .await;
        let graph = client(&server);
        assert!(!graph.auto_reply().await.unwrap().enabled);
        let saved = graph
            .set_auto_reply(&AutoReply {
                enabled: true,
                text: "Away".into(),
                ..AutoReply::default()
            })
            .await
            .unwrap();
        assert!(saved.enabled);
        assert_eq!(saved.text, "Away");
        assert_eq!(stored.lock().unwrap()["status"], "alwaysEnabled");
        let domain = AutoReply {
            domain_only: true,
            ..saved
        };
        assert!(graph.set_auto_reply(&domain).await.is_err());
    }

    #[tokio::test]
    async fn a_refused_write_says_which_permission_is_missing() {
        let server = FakeServer::start(|_| {
            Reply::json(
                403,
                r#"{"error":{"code":"ErrorAccessDenied","message":"Access is denied."}}"#,
            )
        })
        .await;
        let error = client(&server)
            .set_auto_reply(&AutoReply::default())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("MailboxSettings.ReadWrite"),
            "{error}"
        );
    }
}
