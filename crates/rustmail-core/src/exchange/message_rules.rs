//! The user's filter rules as Outlook inbox rules (Graph
//! `mailFolders/inbox/messageRules`), so Microsoft 365 sorts mail while
//! Rustmail is closed. Outlook runs rules in order and has "stop processing",
//! so as for Sieve the leading rules that can go exactly are sent, in order;
//! the first that cannot, and every rule after it, stay in the app. A rule's
//! ids are kept in `outlook-rule-ids.json` in the data directory so only the
//! rules made here are replaced. Writing needs `MailboxSettings.ReadWrite`.

use super::client::GraphMail;
use crate::error::{CoreError, Result as CoreResult};
use crate::gmail_filters::{ids_of, remember_ids};
use crate::models::{FilterCondition, FilterField, FilterOp, FilterRule};
use serde_json::{Value, json};
use std::path::Path;
use std::result::Result;

pub const IDS_FILE: &str = "outlook-rule-ids.json";
const MOST_RULES: usize = 40;

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Compiled {
    pub(crate) rules: Vec<Value>,
    pub(crate) stopped: Option<(String, String)>,
}

fn text(value: &str) -> Result<String, &'static str> {
    let clean: String = value.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim();
    if clean.is_empty() || clean.chars().count() > 255 {
        return Err("a value that is empty or too long");
    }
    Ok(clean.to_owned())
}

fn put(
    yes: &mut serde_json::Map<String, Value>,
    no: &mut serde_json::Map<String, Value>,
    into_no: bool,
    key: &str,
    value: Value,
) -> Result<(), String> {
    let map = if into_no { no } else { yes };
    if map.insert(key.to_owned(), value).is_some() {
        return Err(format!("two conditions of the same kind ({key})"));
    }
    Ok(())
}

/// Conditions go into one object, "not" conditions into the exceptions. Each
/// kind may appear once, because Outlook reads a list as "any of".
fn conditions(rule: &FilterRule) -> Result<(Value, Value), String> {
    if !rule.match_all && rule.conditions.len() > 1 {
        return Err("\"any of\" several conditions".into());
    }
    let (mut yes, mut no) = (serde_json::Map::new(), serde_json::Map::new());
    let one = |c: &FilterCondition| -> Result<(bool, Value), String> {
        let negative = match c.op {
            FilterOp::Contains => false,
            FilterOp::NotContains => true,
            _ => return Err("a comparison Outlook rules do not have".into()),
        };
        Ok((negative, json!([text(&c.value).map_err(str::to_owned)?])))
    };
    for c in &rule.conditions {
        match c.field {
            FilterField::From => {
                let (n, v) = one(c)?;
                put(&mut yes, &mut no, n, "senderContains", v)?;
            }
            FilterField::Subject => {
                let (n, v) = one(c)?;
                put(&mut yes, &mut no, n, "subjectContains", v)?;
            }
            FilterField::Body => {
                let (n, v) = one(c)?;
                put(&mut yes, &mut no, n, "bodyContains", v)?;
            }
            FilterField::HasAttachment => match c.op {
                FilterOp::Yes => put(&mut yes, &mut no, false, "hasAttachments", json!(true))?,
                FilterOp::No => put(&mut yes, &mut no, true, "hasAttachments", json!(true))?,
                _ => return Err("an attachment condition".into()),
            },
            FilterField::Size => {
                let kb: i64 = c
                    .value
                    .trim()
                    .parse()
                    .ok()
                    .filter(|n| (0..=2_000_000).contains(n))
                    .ok_or("a size that is not a number")?;
                let range = yes.entry("withinSizeRange").or_insert_with(|| json!({}));
                match c.op {
                    FilterOp::Greater => range["minimumSize"] = json!(kb + 1),
                    FilterOp::Less => range["maximumSize"] = json!((kb - 1).max(0)),
                    _ => return Err("a size compared another way".into()),
                }
            }
            FilterField::To | FilterField::Cc => {
                return Err("a To or Cc condition (Outlook's recipient test reads both)".into());
            }
            FilterField::Header | FilterField::ListMail => {
                return Err("a header or mailing-list condition".into());
            }
            FilterField::Age | FilterField::Read | FilterField::Starred => {
                return Err("a condition on age, read or starred state".into());
            }
        }
    }
    Ok((Value::Object(yes), Value::Object(no)))
}

fn actions(rule: &FilterRule) -> Result<Value, String> {
    let mut value = serde_json::Map::new();
    for a in &rule.actions {
        match a.kind.as_str() {
            "mark_read" => {
                value.insert("markAsRead".into(), json!(true));
            }
            "trash" => {
                value.insert("delete".into(), json!(true));
            }
            "archive" => {
                value.insert("moveToFolder".into(), json!("archive"));
            }
            "spam" => {
                value.insert("moveToFolder".into(), json!("junkemail"));
            }
            other => return Err(format!("\"{other}\" runs in the app only")),
        }
    }
    if value.is_empty() {
        return Err("nothing in it Outlook can do".into());
    }
    if rule.stop {
        value.insert("stopProcessingRules".into(), json!(true));
    }
    Ok(Value::Object(value))
}

pub(crate) fn compile(rules: &[FilterRule]) -> Compiled {
    let mut out = Compiled::default();
    for rule in rules
        .iter()
        .filter(|r| r.enabled && !r.conditions.is_empty())
    {
        if out.rules.len() >= MOST_RULES {
            out.stopped = Some((rule.name.clone(), "Outlook takes a limited number".into()));
            break;
        }
        match conditions(rule).and_then(|(c, e)| actions(rule).map(|a| (c, e, a))) {
            Ok((conditions, exceptions, actions)) => {
                let mut value = json!({
                    "displayName": format!("Rustmail: {}", rule.name.chars().take(80).collect::<String>()),
                    "sequence": out.rules.len() + 1,
                    "isEnabled": true,
                    "conditions": conditions,
                    "actions": actions,
                });
                if exceptions.as_object().is_some_and(|m| !m.is_empty()) {
                    value["exceptions"] = exceptions;
                }
                out.rules.push(value);
            }
            Err(why) => {
                out.stopped = Some((rule.name.clone(), why));
                break;
            }
        }
    }
    out
}

fn permission(error: CoreError) -> CoreError {
    match &error {
        CoreError::Other(text) if text.contains("denied") || text.contains("403") => {
            CoreError::Other(
                super::auto_replies::PERMISSION_NEEDED
                    .replace("Saving automatic replies", "Saving rules"),
            )
        }
        _ => error,
    }
}

impl GraphMail {
    fn rules_url(&self, tail: &[&str]) -> url::Url {
        let mut path = vec!["mailFolders", "inbox", "messageRules"];
        path.extend(tail);
        self.endpoint(&path)
    }

    /// Replaces the inbox rules this app made for `account_id` with
    /// `compiled`; returns how many exist now.
    pub(crate) async fn replace_rules(
        &self,
        dir: &Path,
        account_id: i64,
        compiled: &Compiled,
    ) -> CoreResult<usize> {
        for id in ids_of(dir, IDS_FILE, account_id) {
            match self
                .json(reqwest::Method::DELETE, self.rules_url(&[&id]), None, &[])
                .await
            {
                Ok(_) | Err(CoreError::NotFound(_)) => {}
                Err(error) => return Err(permission(error)),
            }
        }
        let (mut made, mut failed) = (Vec::new(), None);
        for rule in &compiled.rules {
            match self
                .json(reqwest::Method::POST, self.rules_url(&[]), Some(rule), &[])
                .await
            {
                Ok(value) => match value["id"].as_str() {
                    Some(id) => made.push(id.to_owned()),
                    None => {
                        failed = Some(CoreError::Network(
                            "Outlook did not name the new rule".into(),
                        ));
                        break;
                    }
                },
                Err(error) => {
                    failed = Some(permission(error));
                    break;
                }
            }
        }
        remember_ids(dir, IDS_FILE, account_id, &made)?;
        match failed {
            Some(error) => Err(error),
            None => Ok(made.len()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::client::StaticToken;
    use crate::exchange::settings::{ExchangeCloud, ExchangeSettings};
    use crate::exchange::testing::{FakeServer, Reply};
    use crate::models::FilterAction;
    use std::sync::{Arc, Mutex};

    fn rule(
        name: &str,
        conditions: Vec<(FilterField, FilterOp, &str)>,
        actions: &[&str],
    ) -> FilterRule {
        FilterRule {
            id: name.into(),
            name: name.into(),
            enabled: true,
            match_all: true,
            conditions: conditions
                .into_iter()
                .map(|(field, op, value)| FilterCondition {
                    field,
                    op,
                    value: value.into(),
                    name: String::new(),
                })
                .collect(),
            actions: actions
                .iter()
                .map(|k| FilterAction {
                    kind: (*k).into(),
                    value: String::new(),
                })
                .collect(),
            stop: false,
        }
    }

    #[test]
    fn conditions_exceptions_actions_and_order_are_kept() {
        let mut r = rule(
            "Bills",
            vec![
                (FilterField::From, FilterOp::Contains, "billing@x.org"),
                (FilterField::Subject, FilterOp::NotContains, "newsletter"),
                (FilterField::Size, FilterOp::Greater, "100"),
                (FilterField::HasAttachment, FilterOp::No, ""),
            ],
            &["mark_read", "archive"],
        );
        r.stop = true;
        let second = rule(
            "Two",
            vec![(FilterField::Body, FilterOp::Contains, "refund")],
            &["trash"],
        );
        let c = compile(&[r, second]);
        assert_eq!(c.stopped, None);
        let first = &c.rules[0];
        assert_eq!(first["displayName"], "Rustmail: Bills");
        assert_eq!(first["sequence"], 1);
        assert_eq!(
            first["conditions"]["senderContains"],
            json!(["billing@x.org"])
        );
        assert_eq!(first["conditions"]["withinSizeRange"]["minimumSize"], 101);
        assert_eq!(
            first["exceptions"]["subjectContains"],
            json!(["newsletter"])
        );
        assert_eq!(first["exceptions"]["hasAttachments"], true);
        assert_eq!(first["actions"]["moveToFolder"], "archive");
        assert_eq!(first["actions"]["markAsRead"], true);
        assert_eq!(first["actions"]["stopProcessingRules"], true);
        assert_eq!(c.rules[1]["sequence"], 2);
        assert_eq!(c.rules[1]["actions"]["delete"], true);
    }

    #[test]
    fn what_outlook_cannot_do_exactly_stays_in_the_app_with_what_follows() {
        for (conditions, actions) in [
            (
                vec![(FilterField::To, FilterOp::Contains, "a")],
                vec!["trash"],
            ),
            (
                vec![(FilterField::From, FilterOp::Equals, "a")],
                vec!["trash"],
            ),
            (
                vec![
                    (FilterField::From, FilterOp::Contains, "a"),
                    (FilterField::From, FilterOp::Contains, "b"),
                ],
                vec!["trash"],
            ),
            (
                vec![(FilterField::Subject, FilterOp::Contains, "a")],
                vec!["star"],
            ),
        ] {
            let c = compile(&[
                rule("r", conditions, &actions),
                rule(
                    "later",
                    vec![(FilterField::Subject, FilterOp::Contains, "z")],
                    &["trash"],
                ),
            ]);
            assert!(c.rules.is_empty(), "{c:?}");
            assert_eq!(c.stopped.unwrap().0, "r");
        }
        let mut any = rule(
            "any",
            vec![
                (FilterField::From, FilterOp::Contains, "a"),
                (FilterField::Subject, FilterOp::Contains, "b"),
            ],
            &["trash"],
        );
        any.match_all = false;
        assert!(compile(&[any]).stopped.is_some());
    }

    #[tokio::test]
    async fn only_the_rules_this_app_made_are_replaced_in_the_inbox() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(IDS_FILE), r#"{"3":["r1"],"4":["keep"]}"#).unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let server = FakeServer::start(move |request| {
            log.lock()
                .unwrap()
                .push(format!("{} {}", request.method, request.path));
            match request.method.as_str() {
                "DELETE" => Reply::json(404, r#"{"error":{"message":"gone"}}"#),
                _ => Reply::json(201, r#"{"id":"n1"}"#),
            }
        })
        .await;
        let settings = ExchangeSettings {
            enabled: true,
            client_id: "facd6cff-a294-4415-b59f-c5b01937d7bd".into(),
            cloud: ExchangeCloud::Custom,
            custom_login_url: server.url(),
            custom_graph_url: format!("{}/graph", server.url()),
            ..ExchangeSettings::default()
        };
        let client = GraphMail::new(&settings, Arc::new(StaticToken("T"))).unwrap();
        let compiled = compile(&[rule(
            "a",
            vec![(FilterField::Subject, FilterOp::Contains, "x")],
            &["trash"],
        )]);
        assert_eq!(
            client
                .replace_rules(dir.path(), 3, &compiled)
                .await
                .unwrap(),
            1
        );
        let seen = seen.lock().unwrap().clone();
        assert!(
            seen[0].starts_with("DELETE ")
                && seen[0].ends_with("/mailFolders/inbox/messageRules/r1"),
            "{seen:?}"
        );
        assert!(
            seen[1].starts_with("POST ") && seen[1].ends_with("/mailFolders/inbox/messageRules"),
            "{seen:?}"
        );
        let kept = crate::gmail_filters::read_ids(dir.path(), IDS_FILE);
        assert_eq!(kept["3"], json!(["n1"]));
        assert_eq!(kept["4"], json!(["keep"]));
    }
}
