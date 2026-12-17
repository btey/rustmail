//! mutt and NeoMutt aliases read as contacts.
//!
//! The syntax is from the NeoMutt guide: `alias [-group name ...] key address
//! [, address ...] [# [comments] [tags:...]]`, as in
//! `alias alan Alan Jones <alan@example.com>  # Al tags:friends`. An alias with
//! more than one address, or that names other aliases (`alias friends alan,
//! briony`), is a list of people, not a contact, and is counted as unusable.
//! The comment becomes the notes and `tags:` become the tags. The file is
//! untrusted text; nothing in it is run (an `unalias`, `source` or any other
//! line is ignored).

use crate::contacts_io::blank_record;
use crate::models::ContactRecord;

fn valid_email(email: &str) -> bool {
    email.len() <= 320
        && email.matches('@').count() == 1
        && !email.starts_with('@')
        && !email.ends_with('@')
        && !email
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | ','))
}

/// The text before an unquoted `#`, and the comment after it.
fn split_comment(line: &str) -> (&str, &str) {
    let mut quoted = false;
    let mut angle = false;
    for (index, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            '#' if !quoted && !angle => return (&line[..index], line[index + 1..].trim()),
            _ => {}
        }
    }
    (line, "")
}

/// The addresses of a list separated by commas outside quotes and brackets.
fn split_addresses(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut quoted, mut angle, mut start) = (false, false, 0);
    for (index, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' if !quoted && !angle => {
                out.push(text[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    out.push(text[start..].trim());
    out.retain(|part| !part.is_empty());
    out
}

/// `Name <addr>`, `"Name" <addr>`, `addr (Name)` or a bare `addr`.
pub(crate) fn name_and_address(text: &str) -> Option<(String, String)> {
    let text = text.trim();
    if let (Some(open), Some(close)) = (text.rfind('<'), text.rfind('>'))
        && open < close
    {
        let name = text[..open].trim().trim_matches('"').trim().to_owned();
        let address = text[open + 1..close].trim().to_owned();
        return valid_email(&address).then_some((name, address));
    }
    if let (Some(open), Some(close)) = (text.rfind('('), text.rfind(')'))
        && open < close
    {
        let address = text[..open].trim().to_owned();
        let name = text[open + 1..close].trim().to_owned();
        return valid_email(&address).then_some((name, address));
    }
    valid_email(text).then(|| (String::new(), text.to_owned()))
}

/// The contacts of the file, how many aliases could not be used, and how many
/// were left unread after `limit`.
pub fn parse(text: &str, limit: usize) -> (Vec<ContactRecord>, usize, usize) {
    let (mut records, mut invalid, mut over) = (Vec::new(), 0, 0);
    for line in text.lines().take(200_000) {
        let line = line.trim_start();
        let Some(rest) = line.strip_prefix("alias") else {
            continue;
        };
        // `alias` must be the whole first word.
        if !rest.starts_with([' ', '\t']) {
            continue;
        }
        let (body, comment) = split_comment(rest);
        let mut words = body.trim_start();
        // `-group name` options.
        while let Some(after) = words.strip_prefix("-group") {
            let after = after.trim_start();
            let end = after.find(char::is_whitespace).unwrap_or(after.len());
            words = after[end..].trim_start();
        }
        let Some(key_end) = words.find(char::is_whitespace) else {
            invalid += 1;
            continue;
        };
        let (key, addresses) = (&words[..key_end], words[key_end..].trim());
        let list = split_addresses(addresses);
        let [single] = list.as_slice() else {
            invalid += 1;
            continue;
        };
        let Some((name, email)) = name_and_address(single) else {
            invalid += 1;
            continue;
        };
        if records.len() >= limit {
            over += 1;
            continue;
        }
        let mut record = blank_record();
        record.name = if name.is_empty() {
            key.to_owned()
        } else {
            name
        };
        record.email = email;
        // `tags:friends,work` or `tags:friends` after the comment text.
        let (notes, tags) = match comment.split_once("tags:") {
            Some((before, tags)) => (before.trim(), tags.trim()),
            None => (comment, ""),
        };
        record.notes = notes.to_owned();
        record.tags = tags.to_owned();
        records.push(record);
    }
    (records, invalid, over)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "# Some aliases\n\
alias alan   Alan Jones <alan@example.com>      # Al tags:friends\n\
alias briony \"Williams, Briony\" <bw@example.com>   # tags:friends\n\
alias jim    James Smith <js@example.com>       # Pointy-haired boss\n\
alias -group work bob bob@example.org (Bob B)\n\
alias bare carl@example.org\n\
alias friends alan, briony\n\
alias two a@example.org, b@example.org\n\
alias broken\n\
alias hash \"A # B\" <ab@example.org>\n\
aliasx notanalias <x@example.org>\n\
unalias alan\n\
set alias_file=~/.aliases\n";

    #[test]
    fn single_address_aliases_are_contacts_and_lists_are_counted() {
        let (records, invalid, over) = parse(FILE, 100);
        let names: Vec<&str> = records.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Alan Jones",
                "Williams, Briony",
                "James Smith",
                "Bob B",
                "bare",
                "A # B"
            ],
            "{records:?}"
        );
        assert_eq!((invalid, over), (3, 0));
        assert_eq!(records[0].email, "alan@example.com");
        assert_eq!(
            (records[0].notes.as_str(), records[0].tags.as_str()),
            ("Al", "friends")
        );
        assert_eq!(records[2].notes, "Pointy-haired boss");
        assert_eq!(records[3].email, "bob@example.org");
        let (limited, _, over) = parse(FILE, 2);
        assert_eq!((limited.len(), over), (2, 4));
    }

    #[test]
    fn damaged_files_give_nothing_and_never_panic() {
        for text in [
            "",
            "alias",
            "alias ",
            "alias a <",
            "alias a \"",
            "alias -group",
            "alias a #",
            "\0alias a b@c.d",
        ] {
            let _ = parse(text, 10);
        }
    }
}
