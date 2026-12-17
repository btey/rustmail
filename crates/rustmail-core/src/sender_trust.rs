//! Whose "Authentication-Results" a verification mark may rest on (G4b).
//!
//! A receiving server writes the result of its SPF, DKIM, DMARC and BIMI checks
//! in an `Authentication-Results` field that starts with its own name, the
//! `authserv-id` (RFC 8601). Anyone can write such a field into a message they
//! send, so the mark ("verified sender") is kept only when the name in the
//! topmost field is the account's own server or its provider. A field that
//! names another server is ignored and the message gets no mark. A field with
//! no `authserv-id` (some providers leave it out) cannot be checked and is
//! used as before.

use crate::mime::ParsedHeaders;
use crate::models::{AccountConfig, SenderVerification};

/// Providers whose `authserv-id` is not the name of the IMAP host (a mail
/// address on one's own domain, hosted by them): the registered domains the
/// name ends with.
const PROVIDER_DOMAINS: &[&str] = &[
    "google.com",
    "googlemail.com",
    "outlook.com",
    "office365.com",
    "protection.outlook.com",
    "hotmail.com",
    "live.com",
    "yahoo.com",
    "yahoodns.net",
    "fastmail.com",
    "messagingengine.com",
    "icloud.com",
    "me.com",
    "apple.com",
    "gmx.net",
    "gmx.com",
    "web.de",
    "zoho.com",
    "zohomail.com",
    "proton.me",
    "protonmail.ch",
    "mailbox.org",
    "posteo.de",
    "runbox.com",
    "migadu.com",
    "ovh.net",
    "mail.ru",
    "yandex.ru",
];

/// The registered part of a host name (its last two labels, three under
/// `co.uk` and the like).
fn registered(host: &str) -> Option<String> {
    crate::autoconfig::base_domain(host)
}

/// The registered domains that count as the account's own server: its IMAP,
/// SMTP and JMAP hosts and the domain of its address.
pub fn own_domains(config: &AccountConfig) -> Vec<String> {
    let mut hosts: Vec<String> = vec![config.imap_host.clone(), config.smtp_host.clone()];
    if let Ok(url) = url::Url::parse(&config.jmap_url)
        && let Some(host) = url.host_str()
    {
        hosts.push(host.to_owned());
    }
    if let Some((_, domain)) = config.email.rsplit_once('@') {
        hosts.push(domain.to_owned());
    }
    let mut out: Vec<String> = hosts
        .iter()
        .filter_map(|host| registered(host.trim()))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether `id` (an `authserv-id`) names the account's own server or one of the
/// known providers.
pub fn names_our_server(id: &str, own: &[String]) -> bool {
    let id = id.trim_end_matches('.').to_ascii_lowercase();
    let ends_with = |domain: &str| id == domain || id.ends_with(&format!(".{domain}"));
    own.iter().any(|domain| ends_with(domain)) || PROVIDER_DOMAINS.iter().any(|d| ends_with(d))
}

/// The mark for a message of an account whose own servers are `own_domains`
/// (see [`own_domains`]): what the headers say, unless the field was written by
/// a server that is not the account's.
pub fn checked(headers: &ParsedHeaders, own_domains: &[String]) -> SenderVerification {
    match &headers.authserv_id {
        Some(id) if !names_our_server(id, own_domains) => SenderVerification::None,
        _ => headers.sender_verification,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(hosts: &[&str]) -> Vec<String> {
        let mut out: Vec<String> = hosts.iter().filter_map(|h| registered(h)).collect();
        out.sort();
        out
    }

    #[test]
    fn the_name_must_be_the_accounts_server_or_its_provider() {
        let mine = own(&["imap.example.org", "example.org"]);
        assert!(names_our_server("mx.example.org", &mine));
        assert!(names_our_server("example.org", &mine));
        assert!(names_our_server("MX.Example.ORG.", &mine));
        // A hosted domain: the provider's own name.
        assert!(names_our_server("mx.google.com", &own(&["imap.gmail.com"])));
        assert!(names_our_server("mx5.messagingengine.com", &mine));
        // Someone else, and a name that only ends in the same letters.
        assert!(!names_our_server("attacker.net", &mine));
        assert!(!names_our_server("evilexample.org", &mine));
        assert!(!names_our_server("example.org.attacker.net", &mine));
        assert!(!names_our_server("notgoogle.com", &mine));
    }

    fn headers(authentication: &str) -> ParsedHeaders {
        let raw = format!(
            "Authentication-Results: {authentication}\r\nFrom: Brand <hello@brand.example>\r\nSubject: hi\r\n\r\n"
        );
        crate::mime::parse_header_block(raw.as_bytes()).unwrap()
    }

    #[test]
    fn a_mark_from_another_servers_field_is_dropped_and_ours_is_kept() {
        let mine = own(&["imap.example.org"]);
        let ours = headers("mx.example.org; bimi=pass header.d=brand.example");
        assert_eq!(ours.authserv_id.as_deref(), Some("mx.example.org"));
        let kept = checked(&ours, &mine);
        assert_ne!(kept, SenderVerification::None, "our server's result counts");
        // The same result written by a sender's own server.
        let forged = headers("attacker.net; bimi=pass header.d=brand.example");
        assert_eq!(checked(&forged, &mine), SenderVerification::None);
        // A version after the name, and no name at all.
        let versioned = headers("MX.Example.org 1; bimi=pass header.d=brand.example");
        assert_eq!(versioned.authserv_id.as_deref(), Some("mx.example.org"));
        assert_ne!(checked(&versioned, &mine), SenderVerification::None);
        let nameless = headers("bimi=pass header.d=brand.example");
        assert_eq!(nameless.authserv_id, None);
        assert_ne!(checked(&nameless, &mine), SenderVerification::None);
    }
}
