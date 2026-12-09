//! Automatic replies of a Gmail account: the Gmail API's vacation responder
//! (`users.settings.getVacation` / `updateVacation`), the same setting Gmail
//! on the web shows. Adapted from Flectar Mail. Google sends the replies and
//! keeps its own rules against lists and automatic mail.
//!
//! Needs the `gmail.settings.basic` scope, which sign-in does not ask for: a
//! refusal is reported as [`CONSENT_NEEDED`], and
//! `Core::auto_reply_grant_google` asks for it in the browser.

use crate::error::{CoreError, Result};
use crate::exchange::client::AccessTokenSource;
use crate::models::AutoReply;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

pub const GMAIL_SETTINGS_SCOPE: &str = "https://www.googleapis.com/auth/gmail.settings.basic";
pub const DEFAULT_BASE: &str = "https://gmail.googleapis.com/gmail/v1";
pub const CONSENT_NEEDED: &str = "Gmail needs your permission to change automatic replies. \
     Choose “Allow automatic replies” to grant it in your browser.";

const MAX_BODY_BYTES: usize = 1024 * 1024;
const VACATION: &[&str] = &["settings", "vacation"];

pub struct GmailReplies {
    http: reqwest::Client,
    base: url::Url,
    tokens: Arc<dyn AccessTokenSource>,
}

impl GmailReplies {
    /// Inside `proxy_url::scoped` the client goes through the account's proxy.
    pub fn new(base: &str, tokens: Arc<dyn AccessTokenSource>) -> Result<Self> {
        let base = url::Url::parse(base.trim_end_matches('/'))
            .map_err(|_| CoreError::Other("The Gmail URL is not valid.".into()))?;
        let builder = reqwest::Client::builder()
            .user_agent(concat!("Rustmail/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        let builder = if crate::proxy_url::current().is_some() {
            crate::proxy_url::apply_scoped(builder)?
        } else {
            builder
        };
        let http = builder
            .build()
            .map_err(|error| CoreError::Network(format!("Gmail HTTP client: {error}")))?;
        Ok(Self { http, base, tokens })
    }

    fn url(&self, tail: &[&str]) -> url::Url {
        let mut url = self.base.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty();
            path.extend(["users", "me"]);
            path.extend(tail);
        }
        url
    }

    async fn call(
        &self,
        method: reqwest::Method,
        tail: &[&str],
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut refreshed = false;
        for _ in 0..2 {
            let token = self.tokens.access_token().await?;
            let mut request = self
                .http
                .request(method.clone(), self.url(tail))
                .bearer_auth(&token);
            if let Some(body) = body {
                request = request
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body.to_string());
            }
            let response = request.send().await.map_err(|error| {
                let error = error.without_url();
                if error.is_connect() || error.is_timeout() {
                    CoreError::Offline
                } else {
                    CoreError::Network(format!("Gmail request failed: {error}"))
                }
            })?;
            let status = response.status().as_u16();
            if status == 401 && !refreshed {
                refreshed = true;
                self.tokens.invalidate().await;
                continue;
            }
            let bytes = crate::http_body::bytes(response, MAX_BODY_BYTES, "Gmail response").await?;
            let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            return if (200..300).contains(&status) {
                Ok(value)
            } else {
                Err(status_error(status, &value))
            };
        }
        Err(CoreError::NeedsReauth)
    }

    pub async fn auto_reply(&self) -> Result<AutoReply> {
        Ok(parse(
            &self.call(reqwest::Method::GET, VACATION, None).await?,
        ))
    }

    /// The account's labels as (id, name).
    pub async fn labels(&self) -> Result<Vec<(String, String)>> {
        let value = self.call(reqwest::Method::GET, &["labels"], None).await?;
        Ok(value["labels"]
            .as_array()
            .map(|labels| {
                labels
                    .iter()
                    .filter_map(|l| {
                        Some((l["id"].as_str()?.to_owned(), l["name"].as_str()?.to_owned()))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Makes a filter; returns its id.
    pub async fn create_filter(&self, filter: &Value) -> Result<String> {
        let value = self
            .call(
                reqwest::Method::POST,
                &["settings", "filters"],
                Some(filter),
            )
            .await?;
        value["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| CoreError::Network("Gmail did not name the new filter".into()))
    }

    /// Removes a filter; one that is already gone is not an error.
    pub async fn delete_filter(&self, id: &str) -> Result<()> {
        match self
            .call(reqwest::Method::DELETE, &["settings", "filters", id], None)
            .await
        {
            Err(CoreError::Network(message)) if message.contains("404") => Ok(()),
            other => other.map(|_| ()),
        }
    }

    /// Saves `reply`; returns it as Gmail keeps it now.
    pub async fn set_auto_reply(&self, reply: &AutoReply) -> Result<AutoReply> {
        Ok(parse(
            &self
                .call(reqwest::Method::PUT, VACATION, Some(&body(reply)))
                .await?,
        ))
    }
}

fn status_error(status: u16, body: &Value) -> CoreError {
    let message = body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match status {
        401 => CoreError::NeedsReauth,
        403 if message.contains("insufficient authentication scopes")
            || message.contains("ACCESS_TOKEN_SCOPE_INSUFFICIENT")
            || body
                .pointer("/error/errors/0/reason")
                .and_then(Value::as_str)
                == Some("insufficientPermissions") =>
        {
            CoreError::Auth(CONSENT_NEEDED.into())
        }
        _ => CoreError::Network(format!(
            "Gmail returned {status}{}",
            if message.is_empty() {
                String::new()
            } else {
                format!(": {}", message.chars().take(200).collect::<String>())
            }
        )),
    }
}

fn body(reply: &AutoReply) -> Value {
    let mut value = json!({
        "enableAutoReply": reply.enabled,
        "responseSubject": reply.subject,
        "responseBodyPlainText": reply.text,
        "restrictToContacts": reply.contacts_only,
        "restrictToDomain": reply.domain_only,
    });
    // Gmail's end is when the replies stop: the start of the day after.
    if let Some(at) = reply.starts_at {
        value["startTime"] = json!(at.to_string());
    }
    if let Some(at) = reply.ends_at {
        value["endTime"] = json!((at + 1).to_string());
    }
    value
}

fn parse(value: &Value) -> AutoReply {
    let at = |key: &str| {
        value[key]
            .as_str()
            .and_then(|text| text.parse::<i64>().ok())
            .or_else(|| value[key].as_i64())
    };
    let text = value["responseBodyPlainText"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            value["responseBodyHtml"]
                .as_str()
                .map(mail_parser::decoders::html::html_to_text)
        })
        .unwrap_or_default();
    AutoReply {
        enabled: value["enableAutoReply"].as_bool().unwrap_or(false),
        subject: value["responseSubject"].as_str().unwrap_or_default().into(),
        text: text.trim().to_owned(),
        starts_at: at("startTime"),
        ends_at: at("endTime").map(|at| at - 1),
        contacts_only: value["restrictToContacts"].as_bool().unwrap_or(false),
        domain_only: value["restrictToDomain"].as_bool().unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::client::StaticToken;
    use crate::exchange::testing::{FakeServer, Reply};

    #[tokio::test]
    async fn the_vacation_responder_is_read_and_updated() {
        let kept = Arc::new(std::sync::Mutex::new(json!({"enableAutoReply": false})));
        let state = kept.clone();
        let server = FakeServer::start(move |request| {
            assert_eq!(request.path, "/gmail/v1/users/me/settings/vacation");
            assert_eq!(request.header("authorization"), Some("Bearer TOKEN"));
            if request.method == "PUT" {
                *state.lock().unwrap() = serde_json::from_slice(&request.body).unwrap();
            }
            Reply::json(200, &state.lock().unwrap().to_string())
        })
        .await;
        let gmail = GmailReplies::new(
            &format!("{}/gmail/v1", server.url()),
            Arc::new(StaticToken("TOKEN")),
        )
        .unwrap();
        assert!(!gmail.auto_reply().await.unwrap().enabled);
        let reply = AutoReply {
            enabled: true,
            subject: "Away".into(),
            text: "Back soon".into(),
            starts_at: Some(1_794_787_200_000),
            ends_at: Some(1_795_219_199_999),
            contacts_only: true,
            domain_only: false,
        };
        assert_eq!(gmail.set_auto_reply(&reply).await.unwrap(), reply);
        let sent = kept.lock().unwrap().clone();
        assert_eq!(sent["endTime"], "1795219200000");
        assert_eq!(sent["restrictToContacts"], true);
    }

    #[tokio::test]
    async fn a_missing_scope_asks_for_consent() {
        let server = FakeServer::start(|_| {
            Reply::json(
                403,
                r#"{"error":{"code":403,"message":"Request had insufficient authentication scopes.","errors":[{"reason":"insufficientPermissions"}]}}"#,
            )
        })
        .await;
        let gmail = GmailReplies::new(
            &format!("{}/gmail/v1", server.url()),
            Arc::new(StaticToken("TOKEN")),
        )
        .unwrap();
        let error = gmail.auto_reply().await.unwrap_err();
        assert!(error.to_string().contains("permission"), "{error}");
    }
}
