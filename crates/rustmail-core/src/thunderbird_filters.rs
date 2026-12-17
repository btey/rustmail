//! Thunderbird's message filters (`msgFilterRules.dat`) read as filter rules.
//!
//! The file is a list of `key="value"` lines; a rule starts at `name=` and
//! carries `enabled`, one `action=` with its `actionValue=` per action (in
//! order), and a `condition=` such as
//! `AND (subject,contains,invoice) AND (from,is,a@b.example)`.
//!
//! The file is untrusted text. A rule whose conditions or actions we cannot
//! express exactly is **left out and named**, never imported half way, so a
//! filter never does more or less than Thunderbird's did. Only the rules'
//! meaning is kept; nothing in the file is run.

use crate::models::{FilterAction, FilterCondition, FilterField, FilterOp, FilterRule};

/// Most bytes read from one file.
const MAX_BYTES: usize = 1024 * 1024;
const MAX_RULES: usize = 200;

/// What the file held: rules we can express, and the names of rules we could
/// not (with the reason).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedFilters {
    pub rules: Vec<FilterRule>,
    pub left_out: Vec<String>,
}

/// `%20` and the like, back to characters; anything that is not valid
/// percent-encoding stays as it is.
pub(crate) fn unescape(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && let Some(hex) = value.get(at + 1..at + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The text between the quotes of `key="value"`, with `\"` and `\\` undone.
fn quoted(line: &str) -> Option<(&str, String)> {
    let (key, rest) = line.split_once('=')?;
    let rest = rest.trim().strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    Some((key.trim(), out))
}

/// One term of a condition string: attribute, operator and value.
pub(crate) type Term = (String, String, String);

/// Whether all terms must match, and the terms of a condition string.
pub(crate) fn terms(condition: &str) -> Option<(bool, Vec<Term>)> {
    let condition = condition.trim();
    let match_all = if condition.starts_with("OR") {
        false
    } else if condition.starts_with("AND") || condition.starts_with("ALL") {
        true
    } else {
        return None;
    };
    // "ALL" is Thunderbird's "match all messages": there is no term.
    let mut out = Vec::new();
    let mut rest = condition;
    while let Some(open) = rest.find('(') {
        let after = &rest[open + 1..];
        let close = after.find(')')?;
        let inner = &after[..close];
        let mut parts = inner.splitn(3, ',');
        let (a, o, v) = (parts.next()?, parts.next()?, parts.next().unwrap_or(""));
        out.push((a.trim().to_owned(), o.trim().to_owned(), unescape(v)));
        rest = &after[close + 1..];
    }
    Some((match_all, out))
}

fn condition_of(
    attribute: &str,
    operator: &str,
    value: &str,
) -> Result<Vec<FilterCondition>, String> {
    // Size (in KB, as Thunderbird counts it) and age (in days) are numbers.
    if matches!(attribute, "size" | "age in days") {
        let op = match operator {
            "is greater than" => FilterOp::Greater,
            "is less than" => FilterOp::Less,
            other => return Err(format!("the test \"{other}\"")),
        };
        let number = value
            .trim()
            .parse::<u32>()
            .map_err(|_| format!("the number \"{value}\""))?;
        return Ok(vec![FilterCondition {
            field: if attribute == "size" {
                FilterField::Size
            } else {
                FilterField::Age
            },
            op,
            value: number.to_string(),
            name: String::new(),
        }]);
    }
    let op = match operator {
        "contains" => FilterOp::Contains,
        "doesn't contain" => FilterOp::NotContains,
        "is" => FilterOp::Equals,
        "begins with" => FilterOp::StartsWith,
        "ends with" => FilterOp::EndsWith,
        other => return Err(format!("the test \"{other}\"")),
    };
    let text = |field| {
        Ok(vec![FilterCondition {
            field,
            op,
            value: value.to_owned(),
            name: String::new(),
        }])
    };
    match attribute {
        "subject" => text(FilterField::Subject),
        "from" => text(FilterField::From),
        "to" => text(FilterField::To),
        "cc" => text(FilterField::Cc),
        "body" => text(FilterField::Body),
        // "To or Cc" is two conditions, either of which may match; the caller
        // allows it only where "either" is what the rule means.
        "to or cc"
            if matches!(
                op,
                FilterOp::Contains | FilterOp::Equals | FilterOp::StartsWith | FilterOp::EndsWith
            ) =>
        {
            Ok(["to", "cc"]
                .map(|field| FilterCondition {
                    field: if field == "to" {
                        FilterField::To
                    } else {
                        FilterField::Cc
                    },
                    op,
                    value: value.to_owned(),
                    name: String::new(),
                })
                .to_vec())
        }
        "to or cc" => Err("a negative test on \"To or Cc\"".into()),
        other if other.starts_with('"') && other.ends_with('"') && other.len() > 2 => {
            Ok(vec![FilterCondition {
                field: FilterField::Header,
                op,
                value: value.to_owned(),
                name: other.trim_matches('"').to_owned(),
            }])
        }
        other => Err(format!("the field \"{other}\"")),
    }
}

/// The last folder name of a Thunderbird folder address
/// (`mailbox://nobody@Local%20Folders/Archive`, `imap://me@host/INBOX/Old`).
fn folder_of(uri: &str) -> Option<String> {
    let rest = uri.split_once("://")?.1;
    let path = rest.split_once('/')?.1;
    let name = unescape(path.rsplit('/').next()?);
    (!name.trim().is_empty()).then_some(name)
}

fn actions_of(
    actions: &[(String, String)],
    tags: &Tags,
) -> Result<(Vec<FilterAction>, bool), String> {
    let mut out = Vec::new();
    let mut stop = false;
    for (action, value) in actions {
        let simple = |kind: &str| FilterAction {
            kind: kind.into(),
            value: String::new(),
        };
        match action.as_str() {
            "Move to folder" | "Copy to folder" => {
                let folder = folder_of(value).ok_or("a folder address it does not know")?;
                out.push(FilterAction {
                    kind: if action.starts_with("Move") {
                        "move"
                    } else {
                        "copy"
                    }
                    .into(),
                    value: folder,
                });
            }
            "Mark read" => out.push(simple("mark_read")),
            "Mark unread" => out.push(simple("mark_unread")),
            "Mark flagged" => out.push(simple("star")),
            "Delete" => out.push(simple("trash")),
            "Forward" if value.contains('@') && !value.contains(char::is_whitespace) => {
                out.push(FilterAction {
                    kind: "forward".into(),
                    value: value.clone(),
                });
            }
            "AddTag" => {
                // The tag's name from the profile; a key it does not name is
                // used as written.
                let name = tags
                    .get(value.as_str())
                    .map(|(name, _)| name.clone())
                    .unwrap_or_else(|| value.trim_start_matches('$').to_owned());
                if name.trim().is_empty() || name.len() > 100 {
                    return Err("a tag it cannot name".into());
                }
                out.push(FilterAction {
                    kind: "add_label".into(),
                    value: name,
                });
            }
            "Stop execution" => stop = true,
            other => return Err(format!("the action \"{other}\"")),
        }
    }
    if out.is_empty() {
        return Err("no action we can do".into());
    }
    Ok((out, stop))
}

fn finish(
    tags: &Tags,
    name: &str,
    enabled: bool,
    condition: &str,
    actions: &[(String, String)],
    out: &mut ParsedFilters,
) {
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    let left_out = |why: String, out: &mut ParsedFilters| {
        out.left_out.push(format!("{name}: {why}"));
    };
    let Some((match_all, terms)) = terms(condition) else {
        return left_out("a condition it does not understand".into(), out);
    };
    if terms.is_empty() {
        return left_out("it matches every message".into(), out);
    }
    let mut conditions = Vec::new();
    let mut either = false;
    for (attribute, operator, value) in &terms {
        match condition_of(attribute, operator, value) {
            Ok(mut part) => {
                either |= attribute == "to or cc";
                conditions.append(&mut part);
            }
            Err(why) => return left_out(why, out),
        }
    }
    // "To or Cc" among other tests joined by AND cannot be written here.
    let match_all = if either {
        if terms.len() > 1 && match_all {
            return left_out(
                "\"To or Cc\" together with other tests that must all match".into(),
                out,
            );
        }
        false
    } else {
        match_all
    };
    let (actions, stop) = match actions_of(actions, tags) {
        Ok(found) => found,
        Err(why) => return left_out(why, out),
    };
    out.rules.push(FilterRule {
        id: String::new(),
        name: name.chars().take(60).collect(),
        enabled,
        match_all,
        conditions,
        actions,
        stop,
    });
}

/// A rule being read: name, enabled, condition text, and the actions with
/// their values.
type RuleInProgress = (String, bool, String, Vec<(String, String)>);

/// Thunderbird tag keys to their names and colours (the profile's own, or
/// the five Thunderbird ships with).
type Tags = std::collections::HashMap<String, (String, String)>;

/// The rules of a `msgFilterRules.dat`, with Thunderbird's default tag names.
pub fn parse(text: &str) -> ParsedFilters {
    parse_with_tags(text, &crate::thunderbird::tag_definitions(""))
}

/// The rules of a `msgFilterRules.dat`; `tags` names the keys an `AddTag`
/// action uses.
pub fn parse_with_tags(text: &str, tags: &Tags) -> ParsedFilters {
    let mut out = ParsedFilters::default();
    let mut current: Option<RuleInProgress> = None;
    let mut pending_action: Option<String> = None;
    for line in text.lines().take(100_000) {
        let Some((key, value)) = quoted(line) else {
            continue;
        };
        match key {
            "name" => {
                if let Some((name, enabled, condition, actions)) = current.take() {
                    finish(tags, &name, enabled, &condition, &actions, &mut out);
                }
                if out.rules.len() + out.left_out.len() >= MAX_RULES {
                    break;
                }
                current = Some((value, true, String::new(), Vec::new()));
                pending_action = None;
            }
            "enabled" => {
                if let Some(rule) = current.as_mut() {
                    rule.1 = value == "yes";
                }
            }
            "condition" => {
                if let Some(rule) = current.as_mut() {
                    rule.2 = value;
                }
            }
            "action" => {
                // An action without a value (Mark read) is closed by the next
                // `action` or the next rule.
                if let (Some(rule), Some(previous)) = (current.as_mut(), pending_action.take()) {
                    rule.3.push((previous, String::new()));
                }
                pending_action = Some(value);
            }
            "actionValue" => {
                if let (Some(rule), Some(action)) = (current.as_mut(), pending_action.take()) {
                    rule.3.push((action, value));
                }
            }
            _ => {}
        }
        // Keep the flush of a valueless last action for the rule's end.
        if key == "condition"
            && let (Some(rule), Some(action)) = (current.as_mut(), pending_action.take())
        {
            rule.3.push((action, String::new()));
        }
    }
    if let Some((name, enabled, condition, mut actions)) = current.take() {
        if let Some(action) = pending_action.take() {
            actions.push((action, String::new()));
        }
        finish(tags, &name, enabled, &condition, &actions, &mut out);
    }
    out
}

impl crate::Core {
    /// Reads the `msgFilterRules.dat` of every account folder of a Thunderbird
    /// profile (`Mail/*` and `ImapMail/*`) and adds the rules, after the ones
    /// already there, that we can express. A rule with the same name as an
    /// existing one is skipped, so a repeat adds nothing. Returns how many
    /// were added and the rules left out, with reasons.
    pub async fn import_thunderbird_filters(
        &self,
        profile: std::path::PathBuf,
    ) -> crate::error::Result<(usize, Vec<String>)> {
        let profile_for_tags = profile.clone();
        let texts = tokio::task::spawn_blocking(move || {
            let mut texts = Vec::new();
            for group in ["Mail", "ImapMail"] {
                let Ok(entries) = std::fs::read_dir(profile.join(group)) else {
                    continue;
                };
                for entry in entries.flatten() {
                    // Never through a link.
                    let Ok(kind) = entry.file_type() else {
                        continue;
                    };
                    if !kind.is_dir() || kind.is_symlink() {
                        continue;
                    }
                    let path = entry.path().join("msgFilterRules.dat");
                    let Ok(meta) = std::fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if !meta.is_file() || meta.len() as usize > MAX_BYTES {
                        continue;
                    }
                    if let Ok(text) = std::fs::read(&path) {
                        texts.push(String::from_utf8_lossy(&text).into_owned());
                    }
                }
            }
            texts
        })
        .await
        .map_err(|error| crate::error::CoreError::Other(error.to_string()))?;
        // The profile's own tag names, when its prefs.js can be read.
        let prefs_path = profile_for_tags.join("prefs.js");
        let tags = tokio::task::spawn_blocking(move || {
            let text = std::fs::symlink_metadata(&prefs_path)
                .ok()
                .filter(|m| m.is_file() && m.len() <= crate::thunderbird::MAX_PREFS_BYTES)
                .and_then(|_| std::fs::read(&prefs_path).ok())
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            crate::thunderbird::tag_definitions(&text)
        })
        .await
        .map_err(|error| crate::error::CoreError::Other(error.to_string()))?;
        let mut parsed = ParsedFilters::default();
        for text in texts {
            let mut one = parse_with_tags(&text, &tags);
            parsed.rules.append(&mut one.rules);
            parsed.left_out.append(&mut one.left_out);
        }
        self.add_filter_rules(parsed).await
    }

    /// Reads one file of filters: a Thunderbird `msgFilterRules.dat` or a
    /// Claws Mail `matcherrc` (told apart by what is in it), and adds what can
    /// be expressed. Returns how many rules were added, the rules left out
    /// with reasons, and the program the file came from.
    pub async fn import_filter_file(
        &self,
        path: std::path::PathBuf,
    ) -> crate::error::Result<(usize, Vec<String>, &'static str)> {
        let text = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
            let meta = std::fs::symlink_metadata(&path)?;
            if !meta.is_file() || meta.len() as usize > MAX_BYTES {
                return Err(std::io::Error::other("not a filter file of a usable size"));
            }
            Ok(String::from_utf8_lossy(&std::fs::read(&path)?).into_owned())
        })
        .await
        .map_err(|error| crate::error::CoreError::Other(error.to_string()))?
        .map_err(|error| crate::error::CoreError::Other(error.to_string()))?;
        let (parsed, source) = if text
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("[filtering]"))
        {
            (crate::claws_filters::parse(&text), "Claws Mail")
        } else if text
            .lines()
            .any(|line| line.trim_start().starts_with("condition=\""))
        {
            (parse(&text), "Thunderbird")
        } else {
            return Err(crate::error::CoreError::Other(
                "This is not a Thunderbird msgFilterRules.dat or a Claws Mail matcherrc".into(),
            ));
        };
        let (added, left_out) = self.add_filter_rules(parsed).await?;
        Ok((added, left_out, source))
    }

    /// A local label of this name, made when there is none.
    async fn ensure_local_label(&self, name: &str, color: &str) -> crate::error::Result<()> {
        let existing = self.list_labels().await?;
        let wanted = name.to_lowercase();
        if existing
            .iter()
            .any(|l| l.owner_account_id.is_none() && !l.is_auto && l.name.to_lowercase() == wanted)
        {
            return Ok(());
        }
        self.save_label(
            None,
            name.to_owned(),
            color.to_owned(),
            existing.len() as i64,
            None,
        )
        .await?;
        Ok(())
    }

    /// Adds rules after the ones already there. A rule with the name of an
    /// existing one is skipped, so a repeat adds nothing; the list holds at
    /// most [`crate::filters::MAX_RULES`] rules.
    async fn add_filter_rules(
        &self,
        mut parsed: ParsedFilters,
    ) -> crate::error::Result<(usize, Vec<String>)> {
        if parsed.rules.is_empty() {
            return Ok((0, parsed.left_out));
        }
        let mut rules = self
            .db
            .read(|conn| Ok(crate::db::repo::settings::get(conn)?.filter_rules))
            .await?;
        let mut added = 0;
        let colors = crate::thunderbird::tag_definitions("");
        for rule in parsed.rules {
            if rules.len() >= crate::filters::MAX_RULES {
                parsed
                    .left_out
                    .push(format!("{}: the list of rules is full", rule.name));
                continue;
            }
            if rules
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(&rule.name))
            {
                continue;
            }
            // A rule that adds a label needs the label to exist.
            for action in rule.actions.iter().filter(|a| a.kind == "add_label") {
                let color = colors
                    .values()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&action.value))
                    .map(|(_, color)| color.clone())
                    .unwrap_or_else(|| "#6b7280".to_owned());
                self.ensure_local_label(&action.value, &color).await?;
            }
            rules.push(rule);
            added += 1;
        }
        if added > 0 {
            self.save_filter_rules(rules).await?;
        }
        Ok((added, parsed.left_out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "version=\"9\"\nlogging=\"no\"\n\
name=\"Invoices\"\nenabled=\"yes\"\ntype=\"17\"\naction=\"Move to folder\"\n\
actionValue=\"mailbox://nobody@Local%20Folders/Archive/Invoices%202024\"\n\
condition=\"OR (subject,contains,invoice) (from,is,billing@example.org)\"\n\
name=\"Read and flag\"\nenabled=\"no\"\ntype=\"17\"\naction=\"Mark read\"\naction=\"Mark flagged\"\naction=\"Stop execution\"\n\
condition=\"AND (\\\"X-Mailing-List\\\",contains,rust%20users) (body,doesn't contain,unsubscribe)\"\n\
name=\"Odd\"\nenabled=\"yes\"\ntype=\"17\"\naction=\"Change priority\"\nactionValue=\"Highest\"\ncondition=\"AND (subject,contains,x)\"\n\
name=\"Size\"\nenabled=\"yes\"\ntype=\"17\"\naction=\"Delete\"\ncondition=\"AND (size,is greater than,100)\"\n";

    #[test]
    fn rules_we_can_express_are_read_and_the_others_are_named() {
        let found = parse(FILE);
        assert_eq!(found.rules.len(), 3, "{found:?}");
        let invoices = &found.rules[0];
        assert!(invoices.enabled && !invoices.match_all && !invoices.stop);
        assert_eq!(invoices.conditions[0].field, FilterField::Subject);
        assert_eq!(invoices.conditions[1].field, FilterField::From);
        assert_eq!(invoices.conditions[1].op, FilterOp::Equals);
        assert_eq!(invoices.actions[0].kind, "move");
        assert_eq!(invoices.actions[0].value, "Invoices 2024");
        let second = &found.rules[1];
        assert!(!second.enabled && second.match_all && second.stop);
        assert_eq!(second.conditions[0].field, FilterField::Header);
        assert_eq!(second.conditions[0].name, "X-Mailing-List");
        assert_eq!(second.conditions[0].value, "rust users");
        assert_eq!(second.conditions[1].op, FilterOp::NotContains);
        assert_eq!(
            second
                .actions
                .iter()
                .map(|a| a.kind.as_str())
                .collect::<Vec<_>>(),
            ["mark_read", "star"]
        );
        assert_eq!(found.left_out.len(), 1, "{:?}", found.left_out);
        assert!(found.left_out[0].starts_with("Odd: the action"));
    }

    #[test]
    fn size_age_and_to_or_cc_are_read_where_they_mean_the_same() {
        let file = "name=\"Big\"\nenabled=\"yes\"\naction=\"Delete\"\ncondition=\"AND (size,is greater than,100) (age in days,is less than,7)\"\n\
name=\"Boss\"\nenabled=\"yes\"\naction=\"Mark flagged\"\ncondition=\"AND (to or cc,contains,boss@example.org)\"\n\
name=\"Mixed\"\nenabled=\"yes\"\naction=\"Mark read\"\ncondition=\"AND (to or cc,contains,x) (subject,contains,y)\"\n\
name=\"Not\"\nenabled=\"yes\"\naction=\"Mark read\"\ncondition=\"OR (to or cc,doesn't contain,x)\"\n\
name=\"Words\"\nenabled=\"yes\"\naction=\"Mark read\"\ncondition=\"AND (size,is greater than,lots)\"\n";
        let found = parse(file);
        let names: Vec<&str> = found.rules.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Big", "Boss"], "{found:?}");
        let big = &found.rules[0];
        assert!(big.match_all);
        assert_eq!(
            (
                big.conditions[0].field,
                big.conditions[0].op,
                big.conditions[0].value.as_str()
            ),
            (FilterField::Size, FilterOp::Greater, "100")
        );
        assert_eq!(big.conditions[1].field, FilterField::Age);
        assert_eq!(big.conditions[1].op, FilterOp::Less);
        let boss = &found.rules[1];
        assert!(!boss.match_all, "either To or Cc");
        assert_eq!(boss.conditions.len(), 2);
        assert_eq!(found.left_out.len(), 3, "{:?}", found.left_out);
    }

    #[test]
    fn a_tag_action_becomes_a_label_by_the_profiles_tag_name() {
        let file = "name=\"Tag\"\nenabled=\"yes\"\naction=\"AddTag\"\nactionValue=\"$label2\"\ncondition=\"AND (subject,contains,x)\"\n\
name=\"Mine\"\nenabled=\"yes\"\naction=\"AddTag\"\nactionValue=\"project\"\ncondition=\"AND (subject,contains,y)\"\n";
        let found = parse(file);
        assert_eq!(found.rules.len(), 2, "{found:?}");
        assert_eq!(found.rules[0].actions[0].kind, "add_label");
        assert_eq!(found.rules[0].actions[0].value, "Work");
        assert_eq!(found.rules[1].actions[0].value, "project");
    }

    #[test]
    fn hostile_files_give_nothing_and_never_panic() {
        for text in [
            "",
            "name=\"x\"",
            "name=\"x\"\ncondition=\"AND (((\"\n",
            "name=\"é\"\ncondition=\"AND (subject,contains,%é%é)\"\naction=\"Delete\"\n",
            "name=\"\"\ncondition=\"AND (a,b,c)\"",
            "action=\"Move to folder\"\nactionValue=\"%\"",
            &"name=\"r\"\ncondition=\"AND (subject,contains,%zz%\"\n".repeat(1000),
        ] {
            let found = parse(text);
            assert!(found.rules.len() <= MAX_RULES);
        }
        // A folder address with nothing usable.
        assert_eq!(folder_of("mailbox://x"), None);
        assert_eq!(
            folder_of("imap://u@h/INBOX/Old%20Mail").as_deref(),
            Some("Old Mail")
        );
    }
}
