//! The local "risk lens": reasons why a received message may not be what it
//! looks like. Everything is judged from data already on this computer; nothing
//! is sent anywhere. The signals are hints, not a verdict: a clean message is
//! not proven safe.

use crate::autoconfig::base_domain;
use html5ever::tokenizer::{BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer};
use std::cell::RefCell;

/// Longer bodies are only checked up to here.
const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
const MAX_LINKS: usize = 1000;
const MAX_LINK_TEXT: usize = 300;

/// Domains that are often imitated, whether or not the user writes to them.
const BRANDS: &[&str] = &[
    "amazon.com",
    "apple.com",
    "dhl.com",
    "docusign.com",
    "dropbox.com",
    "facebook.com",
    "fedex.com",
    "github.com",
    "google.com",
    "instagram.com",
    "linkedin.com",
    "microsoft.com",
    "netflix.com",
    "paypal.com",
    "whatsapp.com",
];

/// Real mail providers whose names are close to each other or to a brand.
const PROVIDERS: &[&str] = &[
    "aol.com",
    "email.com",
    "gmail.com",
    "gmx.com",
    "gmx.net",
    "googlemail.com",
    "hotmail.com",
    "icloud.com",
    "live.com",
    "mail.com",
    "me.com",
    "outlook.com",
    "proton.me",
    "yahoo.com",
    "ymail.com",
];

/// Endings that make a word look like a domain when it is a file name.
const FILE_ENDINGS: &[&str] = &[
    "csv", "doc", "docx", "exe", "gif", "htm", "html", "jpeg", "jpg", "js", "mp3", "mp4", "pdf",
    "php", "png", "ppt", "pptx", "txt", "xls", "xlsx",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskKind {
    /// `detail` imitates the domain `other`.
    LookalikeDomain,
    /// The domain `detail` mixes alphabets.
    MixedScriptDomain,
    /// The display name shows `detail`; the message comes from `other`.
    NameShowsOtherAddress,
    /// The name is a contact's, but `detail` is not their address (`other`).
    ContactNameOtherAddress,
    /// A link shows `detail` and opens `other`.
    LinkMismatch,
    /// Replies go to the domain `detail`, not the sender's `other`.
    ReplyToElsewhere,
    /// The tagged address `detail` was first written to by `other`'s domain;
    /// this sender is someone else.
    AliasLeak,
    /// `detail` signed with another key than the one seen before.
    KeyChanged,
    /// Nothing from `detail` was seen before. Information, not a warning.
    FirstTimeSender,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskSignal {
    pub kind: RiskKind,
    pub detail: String,
    pub other: String,
}

#[derive(Debug, Default)]
pub struct RiskInput<'a> {
    pub from_name: &'a str,
    pub from_addr: &'a str,
    pub reply_to: Option<&'a str>,
    /// Lists legitimately set their own Reply-To.
    pub mailing_list: bool,
    pub html: Option<&'a str>,
    /// Domains of the user's own accounts.
    pub own_domains: &'a [String],
    /// `(name, address)` of the people the user has written to.
    pub contacts: &'a [(String, String)],
    pub first_time: bool,
    /// A tagged address (`name+tag@`) of the user this message was sent to,
    /// with the domain that used it first.
    pub alias: Option<(&'a str, &'a str)>,
    /// The sender's signing key changed recently.
    pub key_changed: bool,
}

/// The reasons to look twice, warnings first.
pub fn assess(input: &RiskInput<'_>) -> Vec<RiskSignal> {
    let mut out = Vec::new();
    let mut push = |kind, detail: &str, other: &str| {
        let signal = RiskSignal {
            kind,
            detail: detail.to_owned(),
            other: other.to_owned(),
        };
        if !out.contains(&signal) {
            out.push(signal);
        }
    };
    let address = input.from_addr.trim().to_ascii_lowercase();
    let host = address.rsplit_once('@').map(|(_, host)| host).unwrap_or("");
    let domain = registered(host);

    if let Some(domain) = domain.as_deref() {
        let unicode = decoded(domain);
        if mixes_alphabets(&unicode) {
            push(RiskKind::MixedScriptDomain, &unicode, "");
        }
        if let Some(known) = imitated(domain, input) {
            push(RiskKind::LookalikeDomain, &unicode, &known);
        }
    }

    let name = input.from_name.trim();
    if let Some(shown) = address_in_name(name)
        && let (Some(shown_domain), Some(domain)) = (registered(&shown), domain.as_deref())
        && shown_domain != domain
    {
        push(RiskKind::NameShowsOtherAddress, &shown_domain, &address);
    }
    let wanted = folded(name);
    if wanted.contains(' ')
        && !input
            .contacts
            .iter()
            .any(|(_, known)| known.eq_ignore_ascii_case(&address))
        && let Some((_, theirs)) = input.contacts.iter().find(|(n, _)| folded(n) == wanted)
    {
        push(RiskKind::ContactNameOtherAddress, &address, theirs);
    }

    if let Some(html) = input.html {
        for (shown, actual) in mismatched_links(html).into_iter().take(2) {
            push(RiskKind::LinkMismatch, &shown, &actual);
        }
    }

    if !input.mailing_list
        && let Some(reply_host) = input.reply_to.and_then(|a| a.rsplit_once('@')).map(|p| p.1)
        && let (Some(reply), Some(domain)) = (registered(reply_host), domain.as_deref())
        && reply != domain
        && !input.own_domains.contains(&reply)
    {
        push(RiskKind::ReplyToElsewhere, &reply, domain);
    }

    if let Some((alias, first)) = input.alias
        && let Some(domain) = domain.as_deref()
        && domain != first
        && !tag_names(alias, domain)
    {
        push(RiskKind::AliasLeak, alias, first);
    }

    if input.key_changed && !address.is_empty() {
        push(RiskKind::KeyChanged, &address, "");
    }

    if input.first_time && !address.is_empty() {
        push(RiskKind::FirstTimeSender, &address, "");
    }
    out
}

/// A mail provider anyone can have an address at.
pub(crate) fn is_public_provider(domain: &str) -> bool {
    PROVIDERS.contains(&domain)
}

fn registered(host: &str) -> Option<String> {
    let host = host.trim().trim_end_matches('.').to_lowercase();
    base_domain(&host)
}

fn decoded(domain: &str) -> String {
    idna::domain_to_unicode(domain).0
}

fn folded(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// `you+shop@domain` for the service `shop` (a name or a web address), to give
/// to that service only. The tag is the service's main name, which is what the
/// leak warning compares with the sender's domain.
pub fn alias_for(address: &str, service: &str) -> Option<String> {
    let (local, host) = address.trim().split_once('@')?;
    let local = local.split_once('+').map_or(local, |(base, _)| base);
    let service = service.trim().to_lowercase();
    let service = service
        .split_once("://")
        .map_or(service.as_str(), |(_, rest)| rest);
    let service = service
        .split(['/', '?', '#', ':'])
        .next()
        .unwrap_or_default();
    // Of `www.shop.co.uk` or `news@shop.example`, only `shop` names it.
    let service = service.rsplit('@').next().unwrap_or_default();
    let name = if service.contains('.') && !service.contains(char::is_whitespace) {
        crate::autoconfig::base_domain(service)?
            .split('.')
            .next()?
            .to_owned()
    } else {
        service.to_owned()
    };
    let tag: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(32)
        .collect();
    let tag = tag.trim_matches('-');
    (!local.is_empty() && !host.is_empty() && !tag.is_empty())
        .then(|| format!("{local}+{tag}@{host}"))
}

/// `me+shop@x` given to `shop.example` is the shop's whichever of its domains
/// writes.
fn tag_names(alias: &str, domain: &str) -> bool {
    let tag = alias
        .split_once('@')
        .and_then(|(local, _)| local.split_once('+'))
        .map(|(_, tag)| tag.to_ascii_lowercase());
    tag.is_some_and(|tag| tag.len() >= 3 && domain.contains(&tag))
}

/// A label with Latin letters next to Cyrillic or Greek ones.
fn mixes_alphabets(domain: &str) -> bool {
    domain.split('.').any(|label| {
        label.chars().any(|c| c.is_ascii_alphabetic())
            && label.chars().any(|c| matches!(c, '\u{370}'..='\u{52f}'))
    })
}

/// The domain with characters that look alike made the same.
fn skeleton(domain: &str) -> String {
    let single: String = domain
        .chars()
        .map(|c| match c {
            '0' | 'о' | 'ο' => 'o',
            '1' | 'ӏ' => 'l',
            'а' | 'α' => 'a',
            'е' => 'e',
            'р' | 'ρ' => 'p',
            'с' => 'c',
            'х' => 'x',
            'у' => 'y',
            'і' => 'i',
            'ѕ' => 's',
            'ј' => 'j',
            'ԁ' => 'd',
            'ν' => 'v',
            other => other,
        })
        .collect();
    single.replace("rn", "m").replace("vv", "w")
}

/// One letter added, dropped, changed or swapped with its neighbour.
fn one_edit_apart(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a == b || a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let start = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[start..], &b[start..]);
    if a.len() > b.len() {
        a[1..] == *b
    } else if b.len() > a.len() {
        b[1..] == *a
    } else {
        a[1..] == b[1..] || (a.len() > 1 && a[0] == b[1] && a[1] == b[0] && a[2..] == b[2..])
    }
}

/// The known domain that `domain` could be taken for.
pub(crate) fn imitated(domain: &str, input: &RiskInput<'_>) -> Option<String> {
    let known: Vec<String> =
        input
            .own_domains
            .iter()
            .cloned()
            .chain(input.contacts.iter().filter_map(|(_, address)| {
                address.rsplit_once('@').and_then(|(_, h)| registered(h))
            }))
            .chain(BRANDS.iter().map(|b| (*b).to_owned()))
            .collect();
    if known.iter().any(|k| k == domain) || PROVIDERS.contains(&domain) {
        return None;
    }
    let shape = skeleton(&decoded(domain));
    let (name, ending) = domain.split_once('.')?;
    known.into_iter().find(|candidate| {
        if skeleton(&decoded(candidate)) == shape {
            return true;
        }
        candidate.split_once('.').is_some_and(|(other, tail)| {
            tail == ending && other.chars().count() >= 5 && one_edit_apart(name, other)
        })
    })
}

/// The host that `text` names, when the whole of it reads as a web address.
fn named_host(text: &str) -> Option<String> {
    let text = text
        .trim()
        .trim_matches(|c: char| "<>()[]\"'.,;:!".contains(c));
    if text.is_empty() || text.len() > MAX_LINK_TEXT || text.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = text.to_lowercase();
    let explicit = lower.starts_with("http://") || lower.starts_with("https://");
    let url = url::Url::parse(&if explicit {
        lower.clone()
    } else {
        format!("http://{lower}")
    })
    .ok()?;
    if !explicit && !url.username().is_empty() {
        return None;
    }
    let host = url.host_str()?.to_owned();
    let ending = host.rsplit_once('.')?.1;
    let looks_real = ending.len() >= 2
        && (ending.starts_with("xn--") || ending.chars().all(|c| c.is_ascii_alphabetic()));
    let file = !explicit && !lower.starts_with("www.") && FILE_ENDINGS.contains(&ending);
    (looks_real && !file).then_some(host)
}

/// The domain or address written inside a display name.
fn address_in_name(name: &str) -> Option<String> {
    name.split(|c: char| c.is_whitespace() || "<>()[]\"',;|".contains(c))
        .find_map(|word| match word.rsplit_once('@') {
            Some((_, host)) => named_host(host),
            None => named_host(word),
        })
}

#[derive(Default)]
struct Links {
    open: Option<(String, String)>,
    done: Vec<(String, String)>,
}

struct Sink(RefCell<Links>);

impl Links {
    fn close(&mut self) {
        if let Some(link) = self.open.take()
            && self.done.len() < MAX_LINKS
        {
            self.done.push(link);
        }
    }
}

impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
        let mut links = self.0.borrow_mut();
        match token {
            Token::TagToken(tag) if &*tag.name == "a" => {
                links.close();
                if tag.kind == TagKind::StartTag {
                    links.open = tag
                        .attrs
                        .iter()
                        .find(|a| &*a.name.local == "href")
                        .map(|a| (a.value.to_string(), String::new()));
                }
            }
            Token::CharacterTokens(text) => {
                if let Some((_, shown)) = links.open.as_mut()
                    && shown.len() <= MAX_LINK_TEXT
                {
                    shown.push_str(&text);
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

/// `(shown, actual)` hosts of links whose text names another site.
fn mismatched_links(html: &str) -> Vec<(String, String)> {
    let mut end = html.len().min(MAX_HTML_BYTES);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    let tokenizer = Tokenizer::new(Sink(RefCell::default()), Default::default());
    let input = BufferQueue::default();
    input.push_back(html[..end].into());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    let mut links = tokenizer.sink.0.borrow_mut();
    links.close();
    links
        .done
        .iter()
        .filter_map(|(href, text)| {
            let shown = named_host(text)?;
            let url = url::Url::parse(href.trim()).ok()?;
            if !matches!(url.scheme(), "http" | "https") {
                return None;
            }
            let actual = url.host_str()?.to_owned();
            (registered(&shown).unwrap_or_else(|| shown.clone())
                != registered(&actual).unwrap_or_else(|| actual.clone()))
            .then_some((shown, actual))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(input: &RiskInput<'_>) -> Vec<RiskKind> {
        assess(input).into_iter().map(|s| s.kind).collect()
    }

    fn from(address: &str) -> RiskInput<'_> {
        RiskInput {
            from_addr: address,
            ..Default::default()
        }
    }

    #[test]
    fn lookalike_domains_are_named_and_real_ones_are_not() {
        for fake in [
            "a@paypa1.com",
            "a@paypall.com",
            "a@rnicrosoft.com",
            "a@mail.arnazon.com",
            "a@xn--pypal-4ve.com", // Cyrillic "а"
        ] {
            assert!(
                kinds(&from(fake)).contains(&RiskKind::LookalikeDomain),
                "{fake}"
            );
        }
        assert_eq!(
            kinds(&from("a@xn--pypal-4ve.com")),
            [RiskKind::MixedScriptDomain, RiskKind::LookalikeDomain]
        );
        for real in [
            "a@paypal.com",
            "a@service.paypal.com",
            "a@mail.com",
            "a@gmail.com",
            "a@example.org",
            "a@paypal.de",
        ] {
            assert!(kinds(&from(real)).is_empty(), "{real}");
        }
        let contacts = [("Ann".to_owned(), "ann@acmecorp.com".to_owned())];
        let input = RiskInput {
            contacts: &contacts,
            ..from("boss@acrnecorp.com")
        };
        assert_eq!(assess(&input)[0].other, "acmecorp.com");
    }

    #[test]
    fn a_display_name_that_claims_someone_else_is_reported() {
        let input = RiskInput {
            from_name: "support@paypal.com",
            ..from("x@evil.test")
        };
        assert_eq!(kinds(&input), [RiskKind::NameShowsOtherAddress]);
        let contacts = [("Ann Lee".to_owned(), "ann@acme.example".to_owned())];
        let input = RiskInput {
            from_name: "ann  lee",
            contacts: &contacts,
            ..from("ann.lee@evil.test")
        };
        assert_eq!(kinds(&input), [RiskKind::ContactNameOtherAddress]);
        let input = RiskInput {
            from_name: "Ann Lee",
            contacts: &contacts,
            ..from("ann@acme.example")
        };
        assert!(kinds(&input).is_empty());
    }

    #[test]
    fn a_tagged_address_used_by_someone_else_is_reported() {
        let alias = Some(("me+shop@x.org", "shop.example"));
        let input = RiskInput {
            alias,
            ..from("deals@spam.test")
        };
        assert_eq!(kinds(&input), [RiskKind::AliasLeak]);
        for own in ["orders@shop.example", "news@myshop-mail.com"] {
            let input = RiskInput { alias, ..from(own) };
            assert!(kinds(&input).is_empty(), "{own}");
        }
    }

    #[test]
    fn link_text_naming_another_site_is_reported() {
        let html = r#"<a href="https://evil.test/login"><b>www.paypal.com</b></a>
            <a href="https://paypal.com@evil.test/">https://paypal.com/</a>
            <a href="https://www.example.org/a">example.org</a>
            <a href="https://evil.test/">Click here</a>
            <a href="https://evil.test/r">report.pdf</a>"#;
        assert_eq!(
            mismatched_links(html),
            [
                ("www.paypal.com".to_owned(), "evil.test".to_owned()),
                ("paypal.com".to_owned(), "evil.test".to_owned()),
            ]
        );
    }

    #[test]
    fn reply_to_and_first_time_are_reported_except_for_lists() {
        let mut input = RiskInput {
            reply_to: Some("x@other.test"),
            first_time: true,
            ..from("a@example.org")
        };
        assert_eq!(
            kinds(&input),
            [RiskKind::ReplyToElsewhere, RiskKind::FirstTimeSender]
        );
        input.mailing_list = true;
        input.first_time = false;
        assert!(kinds(&input).is_empty());
    }

    #[test]
    fn an_alias_is_named_after_the_service() {
        for (service, wanted) in [
            (
                "https://www.shop.example.co.uk/join?x=1",
                "ann+example@x.org",
            ),
            ("Example Shop", "ann+exampleshop@x.org"),
            ("news@shop.example", "ann+shop@x.org"),
        ] {
            assert_eq!(
                alias_for("ann+old@x.org", service).as_deref(),
                Some(wanted),
                "{service}"
            );
        }
        assert_eq!(alias_for("ann@x.org", " -- "), None);
        assert_eq!(alias_for("not an address", "shop"), None);
        assert!(tag_names("ann+shop@x.org", "shop.example"));
    }
}
