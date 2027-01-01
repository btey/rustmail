//! Questions worth asking before a message goes out: a recipient that is
//! probably not who was meant, a conversation leaving its organisation, mail
//! in the clear to someone who is known to use keys. Judged from data on this
//! computer.

use crate::autoconfig::base_domain;
use crate::risk::{self, RiskInput};

/// From this many visible recipients on, ask.
pub const MANY_RECIPIENTS: usize = 15;
/// An address written to this often is "the usual one".
const USUAL_SENDS: i64 = 3;

#[derive(Debug, Clone)]
pub struct Contact {
    pub name: String,
    pub email: String,
    pub sent: i64,
}

#[derive(Debug, Default)]
pub struct GuardInput<'a> {
    /// To and Cc, then Bcc.
    pub to_cc: &'a [String],
    pub bcc: &'a [String],
    /// People written to before.
    pub contacts: &'a [Contact],
    /// The base domains of the user's own addresses.
    pub own_domains: &'a [String],
    /// From, To and Cc of the message being answered.
    pub original: &'a [String],
    /// The message will go out encrypted.
    pub encrypted: bool,
    /// Addresses that have sent validly signed mail.
    pub known_keys: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardWarning {
    /// Never written to, and its domain imitates `like`.
    Lookalike {
        address: String,
        like: String,
    },
    /// Never written to; the same name is usually written to at `usual`.
    OtherAddress {
        address: String,
        usual: String,
    },
    /// An answer to a conversation inside `domain` also goes to `address`.
    LeavesDomain {
        domain: String,
        address: String,
    },
    /// Everyone addressed has a key, yet the message is not encrypted.
    Unencrypted {
        address: String,
    },
    ManyRecipients(usize),
}

fn domain_of(address: &str) -> Option<String> {
    base_domain(&address.rsplit_once('@')?.1.to_lowercase())
}

pub fn check(input: &GuardInput<'_>) -> Vec<GuardWarning> {
    let everyone: Vec<String> = input
        .to_cc
        .iter()
        .chain(input.bcc)
        .map(|a| a.trim().to_lowercase())
        .filter(|a| !a.is_empty())
        .collect();
    let written = |address: &str| {
        input
            .contacts
            .iter()
            .any(|c| c.email.eq_ignore_ascii_case(address))
    };
    let pairs: Vec<(String, String)> = input
        .contacts
        .iter()
        .map(|c| (c.name.clone(), c.email.clone()))
        .collect();
    // Answering someone who wrote first is not a mistake in the address.
    let fresh: Vec<&String> = everyone
        .iter()
        .filter(|a| !written(a) && !input.original.iter().any(|o| o.eq_ignore_ascii_case(a)))
        .collect();

    let mut out = Vec::new();
    for address in &fresh {
        let Some(domain) = domain_of(address) else {
            continue;
        };
        let known = RiskInput {
            contacts: &pairs,
            own_domains: input.own_domains,
            ..Default::default()
        };
        if let Some(like) = risk::imitated(&domain, &known) {
            out.push(GuardWarning::Lookalike {
                address: (*address).clone(),
                like,
            });
            continue;
        }
        let Some((local, _)) = address.rsplit_once('@') else {
            continue;
        };
        // Short and generic names are shared by unrelated people.
        if local.chars().count() < 4
            || ["info", "sales", "support", "admin", "contact", "office"].contains(&local)
        {
            continue;
        }
        if let Some(usual) = input.contacts.iter().find(|c| {
            c.sent >= USUAL_SENDS
                && c.email
                    .rsplit_once('@')
                    .is_some_and(|(l, _)| l.eq_ignore_ascii_case(local))
        }) {
            out.push(GuardWarning::OtherAddress {
                address: (*address).clone(),
                usual: usual.email.clone(),
            });
        }
    }

    let mut original_domains: Vec<String> =
        input.original.iter().filter_map(|a| domain_of(a)).collect();
    original_domains.sort();
    original_domains.dedup();
    if let [domain] = original_domains.as_slice()
        && input.own_domains.contains(domain)
        && !risk::is_public_provider(domain)
        && let Some(outside) = everyone
            .iter()
            .find(|a| domain_of(a).as_deref() != Some(domain.as_str()))
    {
        out.push(GuardWarning::LeavesDomain {
            domain: domain.clone(),
            address: outside.clone(),
        });
    }

    if !input.encrypted
        && !everyone.is_empty()
        && everyone
            .iter()
            .all(|a| input.known_keys.iter().any(|k| k.eq_ignore_ascii_case(a)))
    {
        out.push(GuardWarning::Unencrypted {
            address: everyone[0].clone(),
        });
    }

    if input.to_cc.len() >= MANY_RECIPIENTS {
        out.push(GuardWarning::ManyRecipients(input.to_cc.len()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn contact(email: &str, sent: i64) -> Contact {
        Contact {
            name: String::new(),
            email: email.to_owned(),
            sent,
        }
    }

    #[test]
    fn a_probably_wrong_recipient_is_named_once() {
        let contacts = [contact("maria@acmecorp.com", 5)];
        let check_to = |address: &str| {
            let to = list(&[address]);
            check(&GuardInput {
                to_cc: &to,
                contacts: &contacts,
                ..Default::default()
            })
        };
        assert_eq!(
            check_to("boss@acrnecorp.com"),
            [GuardWarning::Lookalike {
                address: "boss@acrnecorp.com".into(),
                like: "acmecorp.com".into()
            }]
        );
        assert_eq!(
            check_to("maria@other.org"),
            [GuardWarning::OtherAddress {
                address: "maria@other.org".into(),
                usual: "maria@acmecorp.com".into()
            }]
        );
        assert!(check_to("maria@acmecorp.com").is_empty());
        assert!(check_to("stranger@other.org").is_empty());
    }

    #[test]
    fn an_internal_conversation_leaving_the_domain_is_questioned() {
        let own = list(&["acmecorp.com"]);
        let original = list(&["a@acmecorp.com", "me@acmecorp.com"]);
        let to = list(&["a@acmecorp.com"]);
        let cc = list(&["x@press.example"]);
        let input = GuardInput {
            to_cc: &to,
            bcc: &cc,
            own_domains: &own,
            original: &original,
            ..Default::default()
        };
        assert_eq!(
            check(&input),
            [GuardWarning::LeavesDomain {
                domain: "acmecorp.com".into(),
                address: "x@press.example".into()
            }]
        );
        // Public mail providers are not an organisation.
        let own = list(&["gmail.com"]);
        let original = list(&["a@gmail.com"]);
        let to = list(&["x@press.example"]);
        assert!(
            check(&GuardInput {
                to_cc: &to,
                own_domains: &own,
                original: &original,
                ..Default::default()
            })
            .is_empty()
        );
    }

    #[test]
    fn plain_mail_to_key_users_and_large_audiences_are_questioned() {
        let to = list(&["Ann@x.org"]);
        let keys = list(&["ann@x.org"]);
        let mut input = GuardInput {
            to_cc: &to,
            known_keys: &keys,
            ..Default::default()
        };
        assert_eq!(
            check(&input),
            [GuardWarning::Unencrypted {
                address: "ann@x.org".into()
            }]
        );
        input.encrypted = true;
        assert!(check(&input).is_empty());

        let many: Vec<String> = (0..MANY_RECIPIENTS)
            .map(|i| format!("p{i}@x.org"))
            .collect();
        let input = GuardInput {
            to_cc: &many,
            ..Default::default()
        };
        assert_eq!(check(&input), [GuardWarning::ManyRecipients(15)]);
    }
}
