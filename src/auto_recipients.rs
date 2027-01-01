//! The Cc and Bcc an account adds to every message written from it.

use rustmail_core::models::AutoRecipients;

/// The addresses the composer added by itself, so that choosing another
/// account takes them out again.
#[derive(Default)]
pub(crate) struct Added {
    cc: Vec<String>,
    bcc: Vec<String>,
}

fn entries(field: &str) -> impl Iterator<Item = &str> {
    field
        .split([',', ';'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
}

/// The bare address of `Name <a@b>` or `a@b`, in lower case.
fn email(entry: &str) -> String {
    entry
        .rsplit_once('<')
        .and_then(|(_, rest)| rest.split_once('>'))
        .map_or(entry, |(email, _)| email)
        .trim()
        .to_ascii_lowercase()
}

/// Replace what the last account added with what this one adds. An address
/// that is already a recipient is not added again. A field that does not
/// change is returned as it was typed.
pub(crate) fn apply(
    to: &str,
    cc: &str,
    bcc: &str,
    previous: &Added,
    auto: &AutoRecipients,
) -> (String, String, Added) {
    let without = |field: &str, gone: &[String]| {
        if !entries(field).any(|entry| gone.contains(&email(entry))) {
            return field.to_owned();
        }
        entries(field)
            .filter(|entry| !gone.contains(&email(entry)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut cc = without(cc, &previous.cc);
    let mut bcc = without(bcc, &previous.bcc);
    let mut present: Vec<String> = [to, &cc, &bcc]
        .into_iter()
        .flat_map(entries)
        .map(email)
        .collect();
    let mut add = |field: &mut String, wanted: &str| {
        let mut added = Vec::new();
        for entry in entries(wanted) {
            let address = email(entry);
            if present.contains(&address) {
                continue;
            }
            let typed = field.trim_end_matches([' ', ',', ';']);
            *field = if typed.is_empty() {
                entry.to_owned()
            } else {
                format!("{typed}, {entry}")
            };
            present.push(address.clone());
            added.push(address);
        }
        added
    };
    let added = Added {
        cc: add(&mut cc, &auto.cc),
        bcc: add(&mut bcc, &auto.bcc),
    };
    (cc, bcc, added)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auto(cc: &str, bcc: &str) -> AutoRecipients {
        AutoRecipients {
            cc: cc.to_owned(),
            bcc: bcc.to_owned(),
        }
    }

    #[test]
    fn adds_to_what_is_there_without_repeating_anyone() {
        let work = auto("Team <team@example.org>, ann@example.org", "me@example.org");
        let (cc, bcc, _) = apply(
            "Ann <ANN@example.org>",
            "bob@example.org",
            "",
            &Added::default(),
            &work,
        );
        assert_eq!(cc, "bob@example.org, Team <team@example.org>");
        assert_eq!(bcc, "me@example.org");
    }

    #[test]
    fn another_account_takes_the_last_ones_addresses_out() {
        let (cc, bcc, added) = apply(
            "",
            "bob@example.org",
            "",
            &Added::default(),
            &auto("team@example.org", "me@example.org"),
        );
        let (cc, bcc, _) = apply("", &cc, &bcc, &added, &auto("", "other@example.org"));
        assert_eq!(cc, "bob@example.org");
        assert_eq!(bcc, "other@example.org");
    }

    #[test]
    fn an_address_the_writer_already_had_stays() {
        let work = auto("bob@example.org", "");
        let (cc, _, added) = apply("", "bob@example.org, ", "", &Added::default(), &work);
        assert_eq!(cc, "bob@example.org, ");
        let (cc, _, _) = apply("", &cc, "", &added, &auto("", ""));
        assert_eq!(cc, "bob@example.org, ");
    }
}
