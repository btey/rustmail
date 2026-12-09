//! The user's filter rules as Gmail filters (`users.settings.filters`), so
//! Google sorts mail while Rustmail is closed. Gmail filters have no order and
//! no "stop", so the leading rules that Gmail can express exactly go, up to
//! and including the first rule marked stop; the first rule that cannot go,
//! and every rule after it, stay in the app. A Gmail filter has no name, so
//! the ids of the ones made here are kept in `gmail-filter-ids.json` in the
//! data directory, and only those are replaced next time: the person's own
//! filters are never touched.
//!
//! Needs `gmail.settings.basic`, the scope the automatic reply already asks
//! for; without it the error is the same consent message.

use crate::auto_reply_gmail::GmailReplies;
use crate::error::{CoreError, Result as CoreResult};
use crate::models::{FilterCondition, FilterField, FilterOp, FilterRule};
use serde_json::{Value, json};
use std::path::Path;
use std::result::Result;

pub const IDS_FILE: &str = "gmail-filter-ids.json";
const MOST_FILTERS: usize = 50;

/// What was made for Gmail, and where it stopped.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Compiled {
    pub(crate) filters: Vec<Value>,
    pub(crate) stopped: Option<(String, String)>,
}

fn phrase(value: &str) -> Result<String, &'static str> {
    let clean: String = value
        .chars()
        .filter(|c| !matches!(c, '"' | '{' | '}' | '(' | ')') && !c.is_control())
        .collect();
    let clean = clean.trim();
    if clean.is_empty() || clean.chars().count() > 200 {
        return Err("a value that is empty or too long for a Gmail search");
    }
    Ok(format!("\"{clean}\""))
}

/// One condition as a Gmail search term, and whether it is a "not".
fn term(condition: &FilterCondition) -> Result<(String, bool), &'static str> {
    let word = |operator: &str| -> Result<(String, bool), &'static str> {
        let negative = match condition.op {
            FilterOp::Contains => false,
            FilterOp::NotContains => true,
            _ => return Err("a comparison Gmail's search cannot make exactly"),
        };
        let phrase = phrase(&condition.value)?;
        Ok((
            format!("{}{operator}:{phrase}", if negative { "-" } else { "" }),
            negative,
        ))
    };
    match condition.field {
        FilterField::From => word("from"),
        FilterField::To => word("to"),
        FilterField::Cc => word("cc"),
        FilterField::Subject => word("subject"),
        FilterField::HasAttachment => match condition.op {
            FilterOp::Yes => Ok(("has:attachment".into(), false)),
            FilterOp::No => Ok(("-has:attachment".into(), true)),
            _ => Err("an attachment condition"),
        },
        FilterField::Size => {
            let kb = condition
                .value
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|n| (0..=2_000_000).contains(n))
                .ok_or("a size that is not a number")?;
            match condition.op {
                FilterOp::Greater => Ok((format!("larger:{}k", kb + 1), false)),
                FilterOp::Less => Ok((format!("smaller:{kb}k"), false)),
                _ => Err("a size compared another way"),
            }
        }
        FilterField::Body => Err("a body condition (Gmail's search also reads the subject)"),
        FilterField::Header => Err("a header condition"),
        FilterField::ListMail => Err("a mailing-list condition"),
        FilterField::Age | FilterField::Read | FilterField::Starred => {
            Err("a condition on age, read or starred state, which Gmail sees only after delivery")
        }
    }
}

fn query(rule: &FilterRule) -> Result<String, String> {
    let terms = rule
        .conditions
        .iter()
        .map(term)
        .collect::<Result<Vec<_>, _>>()
        .map_err(str::to_owned)?;
    if rule.match_all || terms.len() == 1 {
        Ok(terms
            .into_iter()
            .map(|(t, _)| t)
            .collect::<Vec<_>>()
            .join(" "))
    } else if terms.iter().any(|(_, negative)| *negative) {
        Err("\"any of\" with a \"not\" in it".into())
    } else {
        Ok(format!(
            "{{{}}}",
            terms
                .into_iter()
                .map(|(t, _)| t)
                .collect::<Vec<_>>()
                .join(" ")
        ))
    }
}

/// The label changes of a rule's actions. `label` finds a label's id by name.
fn action(rule: &FilterRule, label: &dyn Fn(&str) -> Option<String>) -> Result<Value, String> {
    let (mut add, mut remove): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let named = |name: &str, out: &mut Vec<String>| -> Result<(), String> {
        out.push(label(name).ok_or_else(|| format!("there is no Gmail label \"{name}\""))?);
        Ok(())
    };
    for a in &rule.actions {
        match a.kind.as_str() {
            "mark_read" => remove.push("UNREAD".into()),
            "mark_unread" => add.push("UNREAD".into()),
            "star" => add.push("STARRED".into()),
            "archive" => remove.push("INBOX".into()),
            "trash" => {
                add.push("TRASH".into());
                remove.push("INBOX".into());
            }
            "spam" => {
                add.push("SPAM".into());
                remove.push("INBOX".into());
            }
            "move" => {
                named(&a.value, &mut add)?;
                remove.push("INBOX".into());
            }
            "add_label" => named(&a.value, &mut add)?,
            other => return Err(format!("\"{other}\" runs in the app only")),
        }
    }
    add.sort();
    add.dedup();
    remove.sort();
    remove.dedup();
    if add.is_empty() && remove.is_empty() {
        return Err("nothing in it Gmail can do".into());
    }
    Ok(json!({"addLabelIds": add, "removeLabelIds": remove}))
}

pub(crate) fn compile(rules: &[FilterRule], label: &dyn Fn(&str) -> Option<String>) -> Compiled {
    let mut out = Compiled::default();
    for rule in rules
        .iter()
        .filter(|r| r.enabled && !r.conditions.is_empty())
    {
        if out.filters.len() >= MOST_FILTERS {
            out.stopped = Some((rule.name.clone(), "Gmail takes a limited number".into()));
            break;
        }
        match query(rule).and_then(|q| action(rule, label).map(|a| (q, a))) {
            Ok((query, action)) => {
                out.filters
                    .push(json!({"criteria": {"query": query}, "action": action}));
                // Gmail has no "stop": what follows stays in the app.
                if rule.stop {
                    break;
                }
            }
            Err(why) => {
                out.stopped = Some((rule.name.clone(), why));
                break;
            }
        }
    }
    out
}

/// The ids kept in `file` for every account (account id -> list of ids).
pub(crate) fn read_ids(dir: &Path, file: &str) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(dir.join(file))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// What was made for `account_id`, according to `file`.
pub(crate) fn ids_of(dir: &Path, file: &str, account_id: i64) -> Vec<String> {
    read_ids(dir, file)
        .get(&account_id.to_string())
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(|i| i.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Keeps `ids` as what exists for `account_id` in `file`; other accounts'
/// ids stay.
pub(crate) fn remember_ids(
    dir: &Path,
    file: &str,
    account_id: i64,
    ids: &[String],
) -> CoreResult<()> {
    let mut all = read_ids(dir, file);
    all.insert(account_id.to_string(), json!(ids));
    let text = serde_json::to_string(&all).map_err(|e| CoreError::Other(e.to_string()))?;
    std::fs::write(dir.join(file), text).map_err(|e| CoreError::Other(format!("server rules: {e}")))
}

/// Replaces the filters this app made for `account_id` with `compiled`.
/// Returns how many are now in Gmail.
pub(crate) async fn replace(
    client: &GmailReplies,
    dir: &Path,
    account_id: i64,
    compiled: &Compiled,
) -> CoreResult<usize> {
    let old = ids_of(dir, IDS_FILE, account_id);
    for id in &old {
        client.delete_filter(id).await?;
    }
    let mut made = Vec::new();
    let mut failed = None;
    for filter in &compiled.filters {
        match client.create_filter(filter).await {
            Ok(id) => made.push(id),
            Err(error) => {
                failed = Some(error);
                break;
            }
        }
    }
    // Remember what exists now, even when a later one failed, so the next
    // run can remove it.
    remember_ids(dir, IDS_FILE, account_id, &made)?;
    match failed {
        Some(error) => Err(error),
        None => Ok(made.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::client::StaticToken;
    use crate::exchange::testing::{FakeServer, Reply};
    use crate::models::FilterAction;
    use std::sync::{Arc, Mutex};

    fn rule(
        name: &str,
        conditions: Vec<(FilterField, FilterOp, &str)>,
        actions: &[(&str, &str)],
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
                .map(|(kind, value)| FilterAction {
                    kind: (*kind).into(),
                    value: (*value).into(),
                })
                .collect(),
            stop: false,
        }
    }

    fn labels(name: &str) -> Option<String> {
        name.eq_ignore_ascii_case("Bills").then(|| "Label_7".into())
    }

    #[test]
    fn a_rule_becomes_one_search_and_label_changes() {
        let r = rule(
            "Bills",
            vec![
                (FilterField::From, FilterOp::Contains, "billing@x.org"),
                (
                    FilterField::Subject,
                    FilterOp::NotContains,
                    "spam \"offer\"",
                ),
                (FilterField::Size, FilterOp::Greater, "100"),
                (FilterField::HasAttachment, FilterOp::Yes, ""),
            ],
            &[("move", "bills"), ("mark_read", "")],
        );
        let c = compile(&[r], &labels);
        assert_eq!(c.stopped, None);
        assert_eq!(
            c.filters[0]["criteria"]["query"],
            "from:\"billing@x.org\" -subject:\"spam offer\" larger:101k has:attachment"
        );
        assert_eq!(c.filters[0]["action"]["addLabelIds"], json!(["Label_7"]));
        assert_eq!(
            c.filters[0]["action"]["removeLabelIds"],
            json!(["INBOX", "UNREAD"])
        );
    }

    #[test]
    fn any_of_uses_braces_and_refuses_a_not() {
        let mut r = rule(
            "r",
            vec![
                (FilterField::From, FilterOp::Contains, "a"),
                (FilterField::Subject, FilterOp::Contains, "b"),
            ],
            &[("star", "")],
        );
        r.match_all = false;
        assert_eq!(
            compile(&[r.clone()], &labels).filters[0]["criteria"]["query"],
            "{from:\"a\" subject:\"b\"}"
        );
        r.conditions[1].op = FilterOp::NotContains;
        let c = compile(&[r], &labels);
        assert!(c.filters.is_empty() && c.stopped.unwrap().1.contains("not"));
    }

    #[test]
    fn what_gmail_cannot_do_exactly_stays_in_the_app_with_what_follows() {
        let fine = |n: &str| {
            rule(
                n,
                vec![(FilterField::Subject, FilterOp::Contains, n)],
                &[("archive", "")],
            )
        };
        let bad = rule(
            "bad",
            vec![(FilterField::From, FilterOp::Equals, "a")],
            &[("archive", "")],
        );
        let c = compile(&[fine("one"), bad, fine("three")], &labels);
        assert_eq!(c.filters.len(), 1);
        assert_eq!(c.stopped.unwrap().0, "bad");
        for (conditions, actions) in [
            (
                vec![(FilterField::Body, FilterOp::Contains, "x")],
                vec![("archive", "")],
            ),
            (
                vec![(FilterField::Subject, FilterOp::Contains, "x")],
                vec![("forward", "a@b.c")],
            ),
            (
                vec![(FilterField::Subject, FilterOp::Contains, "x")],
                vec![("move", "Nowhere")],
            ),
        ] {
            let c = compile(&[rule("r", conditions, &actions)], &labels);
            assert!(c.filters.is_empty() && c.stopped.is_some());
        }
    }

    #[test]
    fn a_stop_rule_ends_what_goes_to_gmail_but_goes_itself() {
        let mut first = rule(
            "first",
            vec![(FilterField::Subject, FilterOp::Contains, "a")],
            &[("archive", "")],
        );
        first.stop = true;
        let second = rule(
            "second",
            vec![(FilterField::Subject, FilterOp::Contains, "b")],
            &[("archive", "")],
        );
        let c = compile(&[first, second], &labels);
        assert_eq!((c.filters.len(), c.stopped), (1, None));
    }

    #[tokio::test]
    async fn only_the_filters_this_app_made_are_replaced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(IDS_FILE),
            r#"{"5":["old1","old2"],"6":["other"]}"#,
        )
        .unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let server = FakeServer::start(move |request| {
            log.lock()
                .unwrap()
                .push(format!("{} {}", request.method, request.path));
            match request.method.as_str() {
                "DELETE" if request.path.ends_with("old2") => {
                    Reply::json(404, r#"{"error":{"message":"gone"}}"#)
                }
                "DELETE" => Reply::json(204, ""),
                _ => Reply::json(200, r#"{"id":"new1"}"#),
            }
        })
        .await;
        let gmail = GmailReplies::new(
            &format!("{}/gmail/v1", server.url()),
            Arc::new(StaticToken("T")),
        )
        .unwrap();
        let compiled = Compiled {
            filters: vec![
                json!({"criteria": {"query": "x"}, "action": {"addLabelIds": ["STARRED"]}}),
            ],
            stopped: None,
        };
        assert_eq!(replace(&gmail, dir.path(), 5, &compiled).await.unwrap(), 1);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            [
                "DELETE /gmail/v1/users/me/settings/filters/old1",
                "DELETE /gmail/v1/users/me/settings/filters/old2",
                "POST /gmail/v1/users/me/settings/filters",
            ]
        );
        let kept = read_ids(dir.path(), IDS_FILE);
        assert_eq!(kept["5"], json!(["new1"]));
        assert_eq!(kept["6"], json!(["other"]), "another account's ids stay");
    }
}
