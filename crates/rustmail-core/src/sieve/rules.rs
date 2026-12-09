//! The user's filter rules (Settings > Filters) as Sieve (RFC 5228), kept in
//! the app's script beside the automatic reply, so an IMAP server sorts mail
//! while Rustmail is closed. A rule goes to the server only when Sieve gives
//! it the result the app gives. The first enabled rule that cannot go, and
//! every rule after it, stay in the app alone: the server's rules run first,
//! as mail arrives, so sending a later rule ahead of an earlier one would
//! change the order the person set. Rules the app runs after delivery find
//! their work done (a message already filed is no longer in the inbox).

use super::script::{Rules, list, string};
use crate::models::{FilterCondition, FilterField, FilterOp, FilterRule};

const INDENT: &str = "          ";

/// What was written for the server, and where it stopped.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Mirror {
    pub(crate) rules: Rules,
    /// How many rules went to the server.
    pub(crate) sent: usize,
    /// The first enabled rule that stayed in the app, and why.
    pub(crate) stopped: Option<(String, String)>,
}

/// Names the folder a kind of action means on this account: `archive`,
/// `spam` and `trash` by role, `move` by the folder's name. `None` when the
/// account has no such folder.
pub(crate) type Resolve<'a> = &'a (dyn Fn(&str, &str) -> Option<String> + Sync);

fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn wildcard_safe(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('*', "\\*")
        .replace('?', "\\?")
}

/// The Sieve test for a text comparison of `header`, or why not.
fn text_test(header: &str, op: FilterOp, value: &str) -> Result<String, &'static str> {
    let name = string(header);
    let value_text = |v: &str| string(v);
    Ok(match op {
        FilterOp::Contains => format!("header :contains {name} {}", value_text(value)),
        FilterOp::NotContains => format!("not header :contains {name} {}", value_text(value)),
        FilterOp::Equals => format!("header :is {name} {}", value_text(value)),
        FilterOp::StartsWith => format!(
            "header :matches {name} {}",
            value_text(&format!("{}*", wildcard_safe(value)))
        ),
        FilterOp::EndsWith => format!(
            "header :matches {name} {}",
            value_text(&format!("*{}", wildcard_safe(value)))
        ),
        _ => return Err("a pattern (regular expression) condition"),
    })
}

fn number(condition: &FilterCondition) -> Result<i64, &'static str> {
    condition
        .value
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|n| (0..=2_000_000).contains(n))
        .ok_or("a size that is not a number")
}

/// One condition as a Sieve test; the extensions it needs are added to
/// `requires`.
fn test(condition: &FilterCondition, requires: &mut Vec<&'static str>) -> Result<String, String> {
    let text = |header: &str| text_test(header, condition.op, &condition.value);
    let sentence = match condition.field {
        // The app looks at "Name <address>", which Sieve's header test reads
        // as well; comparing the start, the end or the whole is another matter.
        FilterField::From | FilterField::To | FilterField::Cc
            if !matches!(condition.op, FilterOp::Contains | FilterOp::NotContains) =>
        {
            Err("a sender or recipient compared as a whole, at its start or at its end")
        }
        FilterField::From => text("From"),
        FilterField::To => text("To"),
        FilterField::Cc => text("Cc"),
        FilterField::Subject => text("Subject"),
        FilterField::Header => {
            let name = condition.name.trim();
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                Err("a header name Sieve cannot test")
            } else {
                text(name)
            }
        }
        FilterField::Body => match condition.op {
            FilterOp::Contains | FilterOp::NotContains => {
                requires.push("body");
                let test = format!("body :text :contains {}", string(&condition.value));
                Ok(if condition.op == FilterOp::NotContains {
                    format!("not {test}")
                } else {
                    test
                })
            }
            _ => Err("a body condition other than contains"),
        },
        FilterField::Size => {
            let kb = number(condition).map_err(str::to_owned)?;
            // The app compares whole kilobytes: size / 1024 > N.
            match condition.op {
                FilterOp::Greater => Ok(format!("size :over {}", (kb + 1) * 1024 - 1)),
                FilterOp::Less => Ok(format!("size :under {}", kb * 1024)),
                _ => Err("a size compared another way"),
            }
        }
        FilterField::ListMail => match condition.op {
            FilterOp::Yes => Ok("exists \"List-Unsubscribe\"".to_owned()),
            FilterOp::No => Ok("not exists \"List-Unsubscribe\"".to_owned()),
            _ => Err("a list-mail condition"),
        },
        FilterField::HasAttachment
        | FilterField::Age
        | FilterField::Read
        | FilterField::Starred => Err("a condition on attachments, age, read or starred state"),
    };
    sentence.map_err(str::to_owned)
}

/// The actions as Sieve statements: flags first, so they go with the filed
/// message, then the move, then `stop`.
fn actions(
    rule: &FilterRule,
    resolve: Resolve<'_>,
    requires: &mut Vec<&'static str>,
) -> Result<Vec<String>, String> {
    let mut flags: Vec<&str> = Vec::new();
    let mut moved: Option<String> = None;
    for action in &rule.actions {
        match action.kind.as_str() {
            "mark_read" => flags.push("\\Seen"),
            "star" => flags.push("\\Flagged"),
            "archive" | "spam" | "trash" | "move" => {
                let folder = resolve(&action.kind, &action.value).ok_or_else(|| {
                    format!("the folder for \"{}\" is not on this account", action.kind)
                })?;
                if moved.replace(folder).is_some() {
                    return Err("two moves in one rule".into());
                }
            }
            "mark_unread" => return Err("\"mark unread\" has no Sieve form".into()),
            "add_label" => return Err("labels are not kept on an IMAP server".into()),
            // A copy would be made again by the app, and a forward or a
            // command is for the app to run.
            other => return Err(format!("\"{other}\" runs in the app only")),
        }
    }
    let mut lines = Vec::new();
    if !flags.is_empty() {
        requires.push("imap4flags");
        lines.push(format!("addflag {};", list(&flags)));
    }
    if let Some(folder) = moved {
        requires.push("fileinto");
        lines.push(format!("fileinto {};", string(&folder)));
    }
    if lines.is_empty() {
        return Err("nothing in it the server can do".into());
    }
    if rule.stop {
        lines.push("stop;".into());
    }
    Ok(lines)
}

/// The rules as a Sieve section: the leading rules the server can run, in
/// order. `has` says whether the server's Sieve offers an extension.
pub(crate) fn compile(
    rules: &[FilterRule],
    resolve: Resolve<'_>,
    has: &dyn Fn(&str) -> bool,
) -> Mirror {
    let mut mirror = Mirror::default();
    let mut text = String::new();
    let mut requires: Vec<&'static str> = Vec::new();
    for rule in rules
        .iter()
        .filter(|rule| rule.enabled && !rule.conditions.is_empty())
    {
        let name = one_line(&rule.name);
        let mut needs = Vec::new();
        let built = (|| {
            let tests = rule
                .conditions
                .iter()
                .map(|c| test(c, &mut needs))
                .collect::<Result<Vec<_>, _>>()?;
            let body = actions(rule, resolve, &mut needs)?;
            Ok::<_, String>((tests, body))
        })();
        let built = built.and_then(|built| match needs.iter().find(|e| !has(e)) {
            Some(missing) => Err(format!("the server's Sieve lacks \"{missing}\"")),
            None => Ok(built),
        });
        let (tests, body) = match built {
            Ok(built) => built,
            Err(why) => {
                mirror.stopped = Some((name, why));
                break;
            }
        };
        requires.extend(needs);
        let join = if rule.match_all { "allof" } else { "anyof" };
        let condition = if tests.len() == 1 {
            tests[0].clone()
        } else {
            format!("{join} ({})", tests.join(&format!(",\r\n{INDENT}")))
        };
        text.push_str(&format!("# Rule: {name}\r\nif {condition} {{\r\n"));
        for line in body {
            text.push_str(&format!("  {line}\r\n"));
        }
        text.push_str("}\r\n");
        mirror.sent += 1;
    }
    requires.sort_unstable();
    requires.dedup();
    mirror.rules = Rules {
        text,
        requires: requires.into_iter().map(str::to_owned).collect(),
    };
    mirror
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::FilterAction;

    fn cond(field: FilterField, op: FilterOp, value: &str) -> FilterCondition {
        FilterCondition {
            field,
            op,
            value: value.into(),
            name: String::new(),
        }
    }

    fn rule(name: &str, conditions: Vec<FilterCondition>, actions: &[(&str, &str)]) -> FilterRule {
        FilterRule {
            id: name.into(),
            name: name.into(),
            enabled: true,
            match_all: true,
            conditions,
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

    fn folders(kind: &str, value: &str) -> Option<String> {
        match kind {
            "archive" => Some("Archive".into()),
            "trash" => Some("Trash".into()),
            "move" if value.eq_ignore_ascii_case("work") => Some("INBOX.Work".into()),
            _ => None,
        }
    }

    fn all(_: &str) -> bool {
        true
    }

    #[test]
    fn a_rule_becomes_tests_flags_and_a_move_in_that_order() {
        let mut r = rule(
            "Boss",
            vec![
                cond(FilterField::From, FilterOp::Contains, "boss@example.org"),
                cond(FilterField::Subject, FilterOp::StartsWith, "Re: 50% *off*"),
            ],
            &[("move", "Work"), ("mark_read", ""), ("star", "")],
        );
        r.stop = true;
        let m = compile(&[r], &folders, &all);
        assert_eq!(m.sent, 1, "{m:?}");
        assert!(m.stopped.is_none());
        let text = &m.rules.text;
        assert!(text.contains("# Rule: Boss"));
        assert!(text.contains("header :contains \"From\" \"boss@example.org\""));
        assert!(text.contains("header :matches \"Subject\" \"Re: 50% \\\\*off\\\\**\""));
        let at = |needle: &str| text.find(needle).unwrap();
        assert!(at("addflag") < at("fileinto") && at("fileinto") < at("stop;"));
        assert!(text.contains("addflag [\"\\\\Seen\", \"\\\\Flagged\"]"));
        assert_eq!(m.rules.requires, ["fileinto", "imap4flags"]);
    }

    #[test]
    fn sizes_match_the_apps_whole_kilobytes() {
        let r = rule(
            "Big",
            vec![
                cond(FilterField::Size, FilterOp::Greater, "100"),
                cond(FilterField::Size, FilterOp::Less, "5000"),
            ],
            &[("trash", "")],
        );
        let m = compile(&[r], &folders, &all);
        assert!(
            m.rules.text.contains("size :over 103423"),
            "{}",
            m.rules.text
        );
        assert!(m.rules.text.contains("size :under 5120000"));
    }

    #[test]
    fn the_first_rule_the_server_cannot_run_ends_what_goes_to_it() {
        let fine = |n: &str| {
            rule(
                n,
                vec![cond(FilterField::Subject, FilterOp::Contains, n)],
                &[("archive", "")],
            )
        };
        let rules = vec![
            fine("one"),
            rule(
                "labels",
                vec![cond(FilterField::Subject, FilterOp::Contains, "x")],
                &[("add_label", "Bills")],
            ),
            fine("three"),
        ];
        let m = compile(&rules, &folders, &all);
        assert_eq!(m.sent, 1);
        let (name, why) = m.stopped.unwrap();
        assert_eq!(name, "labels");
        assert!(why.contains("labels"), "{why}");
        assert!(!m.rules.text.contains("three"), "later rules wait for it");
    }

    #[test]
    fn disabled_rules_and_rules_without_conditions_are_skipped_not_blocking() {
        let mut off = rule(
            "off",
            vec![cond(FilterField::Subject, FilterOp::Contains, "a")],
            &[("trash", "")],
        );
        off.enabled = false;
        let empty = rule("empty", vec![], &[("trash", "")]);
        let on = rule(
            "on",
            vec![cond(FilterField::Subject, FilterOp::Contains, "b")],
            &[("trash", "")],
        );
        let m = compile(&[off, empty, on], &folders, &all);
        assert_eq!((m.sent, m.stopped), (1, None));
    }

    #[test]
    fn what_sieve_would_read_differently_stays_in_the_app() {
        for condition in [
            cond(FilterField::From, FilterOp::Equals, "a@example.org"),
            cond(FilterField::From, FilterOp::StartsWith, "a"),
            cond(FilterField::Subject, FilterOp::Regex, "^a"),
            cond(FilterField::Read, FilterOp::Yes, ""),
            cond(FilterField::Size, FilterOp::Greater, "many"),
        ] {
            let m = compile(
                &[rule("r", vec![condition], &[("trash", "")])],
                &folders,
                &all,
            );
            assert_eq!(m.sent, 0, "{m:?}");
            assert!(m.stopped.is_some());
        }
    }

    #[test]
    fn a_missing_folder_or_extension_keeps_the_rule_in_the_app() {
        let r = rule(
            "r",
            vec![cond(FilterField::Subject, FilterOp::Contains, "a")],
            &[("move", "Nowhere")],
        );
        assert_eq!(compile(&[r], &folders, &all).sent, 0);
        let r = rule(
            "r",
            vec![cond(FilterField::Body, FilterOp::Contains, "a")],
            &[("trash", "")],
        );
        let no_body = |e: &str| e != "body";
        let m = compile(std::slice::from_ref(&r), &folders, &no_body);
        assert!(m.stopped.unwrap().1.contains("body"));
        assert_eq!(
            compile(&[r], &folders, &all).rules.requires,
            ["body", "fileinto"]
        );
    }

    #[test]
    fn names_and_values_cannot_break_out_of_their_strings() {
        let r = rule(
            "evil\r\n\"; keep; #",
            vec![cond(
                FilterField::Subject,
                FilterOp::Contains,
                "a\"; discard; \"",
            )],
            &[("trash", "")],
        );
        let m = compile(&[r], &folders, &all);
        assert!(!m.rules.text.contains("\r\n\"; keep"), "{}", m.rules.text);
        assert!(m.rules.text.contains("\\\"; discard; \\\""));
    }
}
