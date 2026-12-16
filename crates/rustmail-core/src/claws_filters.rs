//! Claws Mail filtering rules (`matcherrc`) read as filter rules.
//!
//! Written from Claws Mail's own parser tables (`matcher_parser_lex.l` and the
//! `matchparser_tab` in `matcher.c`), not from a real file. A rule line is
//!
//! ```text
//! [enabled|disabled] [rulename "Name"] <test> [& <test> ...] <action> [<action> ...]
//! ```
//!
//! in the `[filtering]` section, for example
//! `enabled rulename "Lists" header "List-Id" matchcase "rust" move "#mh/Mailbox/Lists"`.
//!
//! In Claws `match` and `regexp` are **case sensitive** and `matchcase` and
//! `regexpcase` are **case insensitive** (the names say the opposite). Our
//! filters never look at case, so only the insensitive forms are exact. A
//! rule is imported only when every test and action means the same here; any
//! other rule is left out whole and named, so a filter never does more or
//! less than it did in Claws. Nothing in the file is run.

use crate::models::{FilterAction, FilterCondition, FilterField, FilterOp, FilterRule};
use crate::thunderbird_filters::ParsedFilters;

const MAX_RULES: usize = 200;

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Text(String),
    Number(i64),
    And,
    Or,
}

fn tokens(line: &str) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            c if c.is_whitespace() => {
                chars.next();
            }
            '&' => {
                chars.next();
                out.push(Token::And);
            }
            '|' => {
                chars.next();
                out.push(Token::Or);
            }
            '"' => {
                chars.next();
                let mut text = String::new();
                loop {
                    match chars.next()? {
                        '\\' => text.push(chars.next()?),
                        '"' => break,
                        other => text.push(other),
                    }
                }
                out.push(Token::Text(text));
            }
            _ => {
                let mut word = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() || matches!(c, '"' | '&' | '|') {
                        break;
                    }
                    word.push(c);
                    chars.next();
                }
                match word.parse::<i64>() {
                    Ok(number) => out.push(Token::Number(number)),
                    Err(_) => out.push(Token::Word(word)),
                }
            }
        }
    }
    Some(out)
}

const ACTIONS: [&str; 27] = [
    "score",
    "move",
    "copy",
    "delete",
    "mark",
    "unmark",
    "lock",
    "unlock",
    "mark_as_read",
    "mark_as_unread",
    "mark_as_spam",
    "mark_as_ham",
    "forward",
    "forward_as_attachment",
    "execute",
    "color",
    "redirect",
    "change_score",
    "set_score",
    "stop",
    "hide",
    "ignore",
    "watch",
    "add_to_addressbook",
    "set_tag",
    "unset_tag",
    "clear_tags",
];

/// A folder's last name from Claws's folder notation (`#mh/Mailbox/Lists`,
/// `#imap/me@host/INBOX/Old`).
fn folder_of(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?.trim();
    (!name.is_empty() && !name.starts_with('#')).then(|| name.to_owned())
}

/// The condition for `criterion` (without a leading `~`), its match type and
/// the text. `negated` for `~criterion`.
fn text_test(
    field: FilterField,
    name: &str,
    negated: bool,
    kind: &str,
    text: &str,
) -> Result<FilterCondition, String> {
    let op = match (kind, negated) {
        ("matchcase", false) => FilterOp::Contains,
        ("matchcase", true) => FilterOp::NotContains,
        ("regexpcase", false) => FilterOp::Regex,
        ("regexpcase", true) => return Err("a negated regular expression".into()),
        ("match" | "regexp", _) => {
            return Err(format!(
                "a case-sensitive test (\"{kind}\"); Rustmail ignores case"
            ));
        }
        (other, _) => return Err(format!("the match type \"{other}\"")),
    };
    Ok(FilterCondition {
        field,
        op,
        value: text.to_owned(),
        name: name.to_owned(),
    })
}

fn flag_test(field: FilterField, yes: bool) -> FilterCondition {
    FilterCondition {
        field,
        op: if yes { FilterOp::Yes } else { FilterOp::No },
        value: String::new(),
        name: String::new(),
    }
}

/// Reads one test from the tokens at `at` and moves `at` past it.
fn one_test(items: &[Token], at: &mut usize) -> Result<(Vec<FilterCondition>, bool), String> {
    let Some(Token::Word(word)) = items.get(*at) else {
        return Err("a test it does not understand".into());
    };
    *at += 1;
    let (negated, key) = match word.strip_prefix('~') {
        Some(rest) => (true, rest),
        None => (false, word.as_str()),
    };
    let take_type_and_text = |at: &mut usize| -> Result<(String, String), String> {
        let (Some(Token::Word(kind)), Some(Token::Text(text))) =
            (items.get(*at), items.get(*at + 1))
        else {
            return Err(format!("a malformed \"{key}\" test"));
        };
        *at += 2;
        Ok((kind.clone(), text.clone()))
    };
    let field = match key {
        "subject" => Some(FilterField::Subject),
        "from" => Some(FilterField::From),
        "to" => Some(FilterField::To),
        "cc" => Some(FilterField::Cc),
        "body_part" => Some(FilterField::Body),
        _ => None,
    };
    if let Some(field) = field {
        let (kind, text) = take_type_and_text(at)?;
        return text_test(field, "", negated, &kind, &text).map(|c| (vec![c], false));
    }
    match key {
        "header" => {
            let Some(Token::Text(name)) = items.get(*at) else {
                return Err("a malformed \"header\" test".into());
            };
            *at += 1;
            let (kind, text) = take_type_and_text(at)?;
            text_test(FilterField::Header, name, negated, &kind, &text).map(|c| (vec![c], false))
        }
        "age_greater" | "age_lower" => {
            let Some(Token::Number(days)) = items.get(*at) else {
                return Err(format!("a malformed \"{key}\" test"));
            };
            *at += 1;
            Ok((
                vec![FilterCondition {
                    field: FilterField::Age,
                    op: if key == "age_greater" {
                        FilterOp::Greater
                    } else {
                        FilterOp::Less
                    },
                    value: days.to_string(),
                    name: String::new(),
                }],
                false,
            ))
        }
        "unread" => Ok((vec![flag_test(FilterField::Read, negated)], false)),
        "marked" => Ok((vec![flag_test(FilterField::Starred, !negated)], false)),
        "has_attachment" => Ok((vec![flag_test(FilterField::HasAttachment, !negated)], false)),
        // Claws counts bytes, we count kilobytes: only whole kilobytes agree.
        "size_greater" | "size_smaller" => {
            let Some(Token::Number(bytes)) = items.get(*at) else {
                return Err(format!("a malformed \"{key}\" test"));
            };
            *at += 1;
            if *bytes <= 0 || bytes % 1024 != 0 {
                return Err(format!(
                    "a size of {bytes} bytes (Rustmail counts whole kilobytes)"
                ));
            }
            Ok((
                vec![FilterCondition {
                    field: FilterField::Size,
                    op: if key == "size_greater" {
                        FilterOp::Greater
                    } else {
                        FilterOp::Less
                    },
                    value: (bytes / 1024).to_string(),
                    name: String::new(),
                }],
                false,
            ))
        }
        // To or Cc: two conditions of which either may match.
        "to_or_cc" => {
            let (kind, text) = take_type_and_text(at)?;
            if negated {
                return Err("a negated \"to_or_cc\" test".into());
            }
            Ok((
                vec![
                    text_test(FilterField::To, "", false, &kind, &text)?,
                    text_test(FilterField::Cc, "", false, &kind, &text)?,
                ],
                true,
            ))
        }
        "all" => Err("it matches every message".into()),
        other => Err(format!("the test \"{other}\"")),
    }
}

fn actions_of(items: &[Token], mut at: usize) -> Result<(Vec<FilterAction>, bool), String> {
    let (mut out, mut stop) = (Vec::new(), false);
    while at < items.len() {
        let Token::Word(word) = &items[at] else {
            return Err("something it does not understand after the tests".into());
        };
        at += 1;
        let simple = |kind: &str| FilterAction {
            kind: kind.into(),
            value: String::new(),
        };
        match word.as_str() {
            "move" | "copy" => {
                let Some(Token::Text(path)) = items.get(at) else {
                    return Err(format!("a malformed \"{word}\" action"));
                };
                at += 1;
                let folder = folder_of(path).ok_or("a folder it cannot name")?;
                out.push(FilterAction {
                    kind: word.clone(),
                    value: folder,
                });
            }
            "mark_as_read" => out.push(simple("mark_read")),
            "mark_as_unread" => out.push(simple("mark_unread")),
            "mark" => out.push(simple("star")),
            "stop" => stop = true,
            other if ACTIONS.contains(&other) => {
                return Err(format!("the action \"{other}\""));
            }
            other => return Err(format!("the word \"{other}\"")),
        }
    }
    if out.is_empty() {
        return Err("no action we can do".into());
    }
    Ok((out, stop))
}

fn rule_of(line: &str, number: usize) -> Result<FilterRule, String> {
    let items = tokens(line).ok_or("an unfinished quotation")?;
    let mut at = 0;
    let mut enabled = true;
    let mut name = None;
    if let Some(Token::Word(word)) = items.get(at)
        && (word == "enabled" || word == "disabled")
    {
        enabled = word == "enabled";
        at += 1;
    }
    if let (Some(Token::Word(word)), Some(Token::Text(text))) = (items.get(at), items.get(at + 1))
        && word == "rulename"
    {
        name = Some(text.clone());
        at += 2;
    }
    if matches!(items.get(at), Some(Token::Word(word)) if word == "account") {
        return Err("it belongs to one account".into());
    }
    let (mut conditions, mut either) = one_test(&items, &mut at)?;
    let mut joiner = None;
    while let Some(token @ (Token::And | Token::Or)) = items.get(at) {
        if *joiner.get_or_insert(token) != token {
            return Err("tests joined with both & and |".into());
        }
        at += 1;
        let (mut more, is_either) = one_test(&items, &mut at)?;
        either |= is_either;
        conditions.append(&mut more);
    }
    // "To or Cc" is an either-or: it cannot sit among tests that must all match.
    if either && !matches!(joiner, Some(Token::Or)) && conditions.len() > 2 {
        return Err("\"to_or_cc\" together with other tests that must all match".into());
    }
    let (actions, stop) = actions_of(&items, at)?;
    Ok(FilterRule {
        id: String::new(),
        name: name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| format!("Claws rule {number}"))
            .chars()
            .take(60)
            .collect(),
        enabled,
        match_all: !either && !matches!(joiner, Some(Token::Or)),
        conditions,
        actions,
        stop,
    })
}

/// The `[filtering]` rules of a `matcherrc`.
pub fn parse(text: &str) -> ParsedFilters {
    let mut out = ParsedFilters::default();
    let mut in_filtering = false;
    for (index, line) in text.lines().take(100_000).enumerate() {
        let line = line.trim();
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_filtering = section.eq_ignore_ascii_case("filtering");
            continue;
        }
        if !in_filtering || line.is_empty() || line.starts_with('#') {
            continue;
        }
        if out.rules.len() + out.left_out.len() >= MAX_RULES {
            break;
        }
        let number = out.rules.len() + out.left_out.len() + 1;
        match rule_of(line, number) {
            Ok(rule) => out.rules.push(rule),
            Err(why) => {
                let shown: String = tokens(line)
                    .and_then(|items| {
                        items.iter().enumerate().find_map(|(i, token)| {
                            match (token, items.get(i + 1)) {
                                (Token::Word(w), Some(Token::Text(name))) if w == "rulename" => {
                                    Some(name.clone())
                                }
                                _ => None,
                            }
                        })
                    })
                    .unwrap_or_else(|| format!("line {}", index + 1));
                out.left_out.push(format!("{shown}: {why}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "[global]\nenabled rulename \"ignored\" all delete\n\n[filtering]\n\
enabled rulename \"Lists\" header \"List-Id\" matchcase \"rust\" & ~subject matchcase \"spam\" move \"#mh/Mailbox/Lists\" stop\n\
disabled rulename \"Old\" from regexpcase \"@old\\\\.example$\" | to matchcase \"me\" mark_as_read mark\n\
enabled rulename \"Big\" age_greater 30 & unread copy \"#imap/me@h/INBOX/Archive 2024\"\n\
enabled rulename \"Exact\" subject match \"Hello\" mark\n\
enabled rulename \"Gone\" from matchcase \"x\" delete\n\
enabled rulename \"Mixed\" from matchcase \"a\" & to matchcase \"b\" | cc matchcase \"c\" mark\n\
enabled rulename \"Everything\" all mark\n\
enabled from matchcase \"bob\" mark\n\
[preprocessing]\nenabled rulename \"Pre\" all mark\n";

    #[test]
    fn rules_that_mean_the_same_here_are_read_and_the_rest_are_named() {
        let found = parse(FILE);
        let names: Vec<&str> = found.rules.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Lists", "Old", "Big", "Claws rule 8"], "{found:?}");
        let lists = &found.rules[0];
        assert!(lists.enabled && lists.match_all && lists.stop);
        assert_eq!(lists.conditions[0].field, FilterField::Header);
        assert_eq!(lists.conditions[0].name, "List-Id");
        assert_eq!(lists.conditions[0].op, FilterOp::Contains);
        assert_eq!(lists.conditions[1].op, FilterOp::NotContains);
        assert_eq!(lists.actions[0].value, "Lists");
        let old = &found.rules[1];
        assert!(!old.enabled && !old.match_all);
        assert_eq!(old.conditions[0].op, FilterOp::Regex);
        assert_eq!(old.conditions[0].value, "@old\\.example$");
        assert_eq!(
            old.actions
                .iter()
                .map(|a| a.kind.as_str())
                .collect::<Vec<_>>(),
            ["mark_read", "star"]
        );
        let big = &found.rules[2];
        assert_eq!(big.conditions[0].field, FilterField::Age);
        assert_eq!(big.conditions[0].value, "30");
        assert_eq!(big.conditions[1].field, FilterField::Read);
        assert_eq!(big.conditions[1].op, FilterOp::No);
        assert_eq!(big.actions[0].kind, "copy");
        assert_eq!(big.actions[0].value, "Archive 2024");
        let whys: Vec<&str> = found.left_out.iter().map(String::as_str).collect();
        assert_eq!(whys.len(), 4, "{whys:?}");
        assert!(whys[0].starts_with("Exact: a case-sensitive test"));
        assert!(whys[1].starts_with("Gone: the action \"delete\""));
        assert!(whys[2].starts_with("Mixed: tests joined with both"));
        assert!(whys[3].starts_with("Everything: it matches every message"));
    }

    #[test]
    fn to_or_cc_and_whole_kilobyte_sizes_are_read_and_the_rest_is_named() {
        let file = "[filtering]\n\
enabled rulename \"Boss\" to_or_cc matchcase \"boss@example.org\" mark\n\
enabled rulename \"Either\" to_or_cc matchcase \"a\" | subject matchcase \"b\" mark\n\
enabled rulename \"Both\" to_or_cc matchcase \"a\" & subject matchcase \"b\" mark\n\
enabled rulename \"Neg\" ~to_or_cc matchcase \"a\" mark\n\
enabled rulename \"Big\" size_greater 102400 & size_smaller 1048576 mark\n\
enabled rulename \"Odd\" size_greater 1000 mark\n";
        let found = parse(file);
        let names: Vec<&str> = found.rules.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Boss", "Either", "Big"], "{found:?}");
        let boss = &found.rules[0];
        assert!(!boss.match_all);
        assert_eq!(
            (boss.conditions[0].field, boss.conditions[1].field),
            (FilterField::To, FilterField::Cc)
        );
        assert!(!found.rules[1].match_all);
        let big = &found.rules[2];
        assert_eq!(
            (
                big.conditions[0].value.as_str(),
                big.conditions[1].value.as_str()
            ),
            ("100", "1024")
        );
        assert_eq!(found.left_out.len(), 3, "{:?}", found.left_out);
    }

    #[test]
    fn broken_lines_are_left_out_and_never_panic() {
        for text in [
            "",
            "[filtering]\nenabled rulename \"x",
            "[filtering]\nenabled from matchcase mark",
            "[filtering]\n& | ~",
            "[filtering]\nenabled rulename \"a\" header \"h\" matchcase",
            "[filtering]\nenabled age_greater x mark",
            "[filtering]\nenabled from matchcase \"a\" move \"#mh\"",
            "[filtering]\nenabled from matchcase \"a\" mark 12 \"zz\"",
            "[filtering]\nenabled account 1 from matchcase \"a\" mark",
        ] {
            let found = parse(text);
            assert!(found.rules.is_empty(), "{text}: {found:?}");
        }
        let many = "[filtering]\n".to_owned() + &"enabled from matchcase \"a\" mark\n".repeat(1000);
        assert!(parse(&many).rules.len() <= MAX_RULES);
    }
}
