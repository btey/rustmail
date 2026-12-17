//! Thunderbird's saved searches (`virtualFolders.dat`) read as saved searches.
//!
//! The layout is from Thunderbird's own source (`nsMsgAccountManager.cpp`):
//! `version=1`, then for each search folder `uri=<folder address>`,
//! `scope=<folder addresses joined by |, or *>`, `terms=<a filter condition
//! string>` and `searchOnline=`. The terms are written like the conditions of
//! a message filter, so the same reader is used.
//!
//! A search is imported only when our search language says the same: AND of
//! `contains` tests on subject, body, from, to and cc, an age or a size, or a
//! tag, over all folders or one folder. Anything else (OR, "is", "doesn't
//! contain", several folders, other fields) is left out whole and named.

use crate::thunderbird_filters::{terms, unescape};

const MAX_BYTES: usize = 1024 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedSearches {
    /// Name and query.
    pub searches: Vec<(String, String)>,
    pub left_out: Vec<String>,
}

#[derive(Default)]
struct Entry {
    uri: String,
    scope: String,
    terms: String,
}

/// The last part of a folder address, decoded.
fn last_part(uri: &str) -> String {
    unescape(uri.rsplit('/').next().unwrap_or(""))
}

fn word(value: &str) -> Result<&str, String> {
    if value.is_empty() || value.contains(char::is_whitespace) || value.contains('"') {
        Err(format!("the value \"{value}\" (it has spaces or quotes)"))
    } else {
        Ok(value)
    }
}

fn phrase(value: &str) -> Result<String, String> {
    if value.trim().is_empty() || value.contains('"') {
        Err(format!("the value \"{value}\""))
    } else {
        Ok(format!("\"{}\"", value.trim()))
    }
}

fn query_of(entry: &Entry) -> Result<String, String> {
    let (match_all, terms) = terms(&entry.terms).ok_or("a condition it does not understand")?;
    if terms.is_empty() {
        return Err("it matches every message".into());
    }
    if !match_all && terms.len() > 1 {
        return Err("tests joined with OR".into());
    }
    let mut parts = Vec::new();
    for (attribute, operator, value) in &terms {
        let part = match (attribute.as_str(), operator.as_str()) {
            ("subject", "contains") => format!("subject:{}", phrase(value)?),
            ("body", "contains") => format!("body:{}", phrase(value)?),
            ("from", "contains") => format!("from:{}", word(value)?),
            ("to", "contains") => format!("to:{}", word(value)?),
            ("cc", "contains") => format!("cc:{}", word(value)?),
            ("tag", "is" | "contains") => format!("label:{}", word(value)?),
            ("age in days", "is less than") | ("age in days", "is greater than") => {
                let days: u32 = value
                    .trim()
                    .parse()
                    .map_err(|_| format!("the number \"{value}\""))?;
                let key = if operator == "is less than" {
                    "newer_than"
                } else {
                    "older_than"
                };
                format!("{key}:{days}d")
            }
            ("size", "is greater than") | ("size", "is less than") => {
                let kb: u32 = value
                    .trim()
                    .parse()
                    .map_err(|_| format!("the number \"{value}\""))?;
                let key = if operator == "is greater than" {
                    "larger"
                } else {
                    "smaller"
                };
                format!("{key}:{kb}K")
            }
            (attribute, operator) => {
                return Err(format!("the test \"{attribute}\" \"{operator}\""));
            }
        };
        parts.push(part);
    }
    // One folder becomes `in:`, every folder is no limit.
    let scope = entry.scope.trim();
    if !scope.is_empty() && scope != "*" {
        if scope.contains('|') {
            return Err("it searches several folders".into());
        }
        parts.push(format!("in:{}", word(&last_part(scope))?));
    }
    Ok(parts.join(" "))
}

pub fn parse(text: &str) -> ParsedSearches {
    let mut out = ParsedSearches::default();
    let mut entry: Option<Entry> = None;
    let finish = |entry: Option<Entry>, out: &mut ParsedSearches| {
        let Some(entry) = entry else { return };
        let name = last_part(&entry.uri);
        if name.trim().is_empty() {
            return;
        }
        match query_of(&entry) {
            Ok(query) => out.searches.push((name, query)),
            Err(why) => out.left_out.push(format!("{name}: {why}")),
        }
    };
    for line in text.lines().take(10_000) {
        if let Some(uri) = line.strip_prefix("uri=") {
            finish(entry.take(), &mut out);
            entry = Some(Entry {
                uri: uri.trim().to_owned(),
                ..Default::default()
            });
        } else if let Some(current) = entry.as_mut() {
            if let Some(scope) = line.strip_prefix("scope=") {
                current.scope = scope.trim().to_owned();
            } else if let Some(terms) = line.strip_prefix("terms=") {
                current.terms = terms.trim().to_owned();
            }
        }
    }
    finish(entry.take(), &mut out);
    out
}

impl crate::Core {
    /// Adds the saved searches of a Thunderbird profile's `virtualFolders.dat`
    /// (a search with the name of a saved one is skipped, so a repeat adds
    /// nothing). Returns how many were added and the ones left out, with reasons.
    pub async fn import_thunderbird_searches(
        &self,
        profile: std::path::PathBuf,
    ) -> crate::error::Result<(usize, Vec<String>)> {
        let path = profile.join("virtualFolders.dat");
        let text = tokio::task::spawn_blocking(move || {
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if !meta.is_file() || meta.len() as usize > MAX_BYTES {
                return None;
            }
            std::fs::read(&path)
                .ok()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        })
        .await
        .map_err(|error| crate::error::CoreError::Other(error.to_string()))?;
        let Some(text) = text else {
            return Ok((0, Vec::new()));
        };
        let mut parsed = parse(&text);
        let existing: Vec<String> = self
            .list_saved_searches()
            .await?
            .into_iter()
            .map(|search| search.name.to_lowercase())
            .collect();
        let mut added = 0;
        for (name, query) in parsed.searches {
            if existing.contains(&name.to_lowercase()) {
                continue;
            }
            match self.save_search(name.clone(), query).await {
                Ok(_) => added += 1,
                Err(error) => parsed.left_out.push(format!("{name}: {error}")),
            }
        }
        Ok((added, parsed.left_out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_that_say_the_same_here_are_read_and_the_rest_are_named() {
        let file = "version=1\n\
uri=mailbox://nobody@Smart%20Mailboxes/Big%20and%20old\nscope=*\nterms=AND (size,is greater than,500) (age in days,is greater than,90)\nsearchOnline=false\n\
uri=mailbox://nobody@Smart%20Mailboxes/From%20Ann\nscope=mailbox://nobody@Local%20Folders/Inbox\nterms=AND (from,contains,ann@example.org) (subject,contains,quarterly report)\nsearchOnline=false\n\
uri=mailbox://nobody@Smart%20Mailboxes/Either\nscope=*\nterms=OR (subject,contains,a) (subject,contains,b)\n\
uri=mailbox://nobody@Smart%20Mailboxes/Two%20places\nscope=mailbox://a/Inbox|mailbox://a/Sent\nterms=AND (subject,contains,x)\n\
uri=mailbox://nobody@Smart%20Mailboxes/Exact\nscope=*\nterms=AND (from,is,ann@example.org)\n\
uri=mailbox://nobody@Smart%20Mailboxes/Tagged\nscope=\nterms=AND (tag,is,work)\n";
        let found = parse(file);
        assert_eq!(
            found.searches,
            [
                (
                    "Big and old".to_owned(),
                    "larger:500K older_than:90d".to_owned()
                ),
                (
                    "From Ann".to_owned(),
                    "from:ann@example.org subject:\"quarterly report\" in:Inbox".to_owned()
                ),
                ("Tagged".to_owned(), "label:work".to_owned()),
            ]
        );
        assert_eq!(found.left_out.len(), 3, "{:?}", found.left_out);
        assert!(found.left_out[0].starts_with("Either: tests joined with OR"));
        assert!(found.left_out[1].starts_with("Two places: it searches several folders"));
        assert!(found.left_out[2].starts_with("Exact: the test \"from\" \"is\""));
    }

    #[test]
    fn damaged_input_gives_nothing_and_never_panics() {
        for text in [
            "",
            "uri=",
            "uri=x\nterms=AND (((",
            "terms=AND (a,b,c)\nuri=",
            "uri=a/b\nscope=|\nterms=AND (subject,contains,\")",
        ] {
            let found = parse(text);
            assert!(found.searches.len() <= 1);
        }
    }
}
