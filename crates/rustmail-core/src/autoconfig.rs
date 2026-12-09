//! Finding a mail provider's server settings from the address.
//!
//! Providers publish a small file (the Thunderbird "autoconfig" format) on
//! their own domain. Only that domain is asked, over HTTPS, and only when the
//! person chooses "Detect settings": nothing is looked up while typing, and no
//! central directory is used, so the address is never passed to a third party.
//! The file is untrusted input. Servers without encryption, and servers that
//! only offer sign-in methods the password form cannot use, are left out.

use crate::Core;
use crate::error::{CoreError, Result};
use crate::models::ConnectionSecurity;
use quick_xml::{Reader, events::Event};

/// Larger files are not settings files.
const MAX_BYTES: usize = 64 * 1024;

/// What the file said for an IMAP account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedMailSettings {
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: ConnectionSecurity,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: ConnectionSecurity,
    /// The sign-in name when the file names one: the address or the part
    /// before the `@`. `None` leaves the field as it is.
    pub username: Option<String>,
}

#[derive(Default)]
struct Server {
    kind: String,
    hostname: String,
    port: String,
    socket: String,
    auth: Vec<String>,
    username: String,
}

/// A host name as it may appear in a settings file: letters, digits, dots and
/// hyphens, at most 253 characters.
fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.contains('.')
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

fn security(socket: &str) -> Option<ConnectionSecurity> {
    match socket.to_ascii_uppercase().as_str() {
        "SSL" | "TLS" => Some(ConnectionSecurity::Tls),
        "STARTTLS" => Some(ConnectionSecurity::Starttls),
        // Plain text is never taken, and "default" does not say.
        _ => None,
    }
}

/// Whether the password form can sign in with one of the methods listed.
fn password_sign_in(auth: &[String]) -> bool {
    auth.is_empty()
        || auth.iter().any(|method| {
            matches!(
                method.to_ascii_lowercase().as_str(),
                "password-cleartext" | "plain" | "password-encrypted" | "secure" | "normal"
            )
        })
}

fn usable(server: &Server, domain: &str) -> Option<(String, u16, ConnectionSecurity)> {
    let host = server.hostname.trim().replace("%EMAILDOMAIN%", domain);
    let port: u16 = server.port.trim().parse().ok().filter(|port| *port > 0)?;
    if !valid_host(&host) || !password_sign_in(&server.auth) {
        return None;
    }
    Some((host.to_ascii_lowercase(), port, security(&server.socket)?))
}

/// The IMAP and SMTP settings in a provider's file for `email`, or `None`
/// when it has no usable pair.
pub fn parse(xml: &str, email: &str) -> Option<DetectedMailSettings> {
    let (local, domain) = email.rsplit_once('@')?;
    let domain = domain.to_ascii_lowercase();
    let mut reader = Reader::from_str(xml);
    let mut servers: Vec<Server> = Vec::new();
    let mut current: Option<Server> = None;
    let mut field = String::new();
    let mut text = String::new();
    let mut depth = 0usize;
    let mut buffer = Vec::new();
    while let Ok(event) = reader.read_event_into(&mut buffer) {
        match event {
            Event::Start(tag) => {
                depth += 1;
                // A settings file is a few levels deep.
                if depth > 16 {
                    return None;
                }
                let name = tag.local_name().into_inner().to_owned();
                if name == "incomingServer" || name == "outgoingServer" {
                    let mut server = Server::default();
                    for attribute in tag.attributes().flatten() {
                        if attribute.key.as_ref() == "type" {
                            server.kind = format!(
                                "{}:{}",
                                if name == "incomingServer" {
                                    "in"
                                } else {
                                    "out"
                                },
                                attribute.value.to_ascii_lowercase()
                            );
                        }
                    }
                    current = Some(server);
                } else if current.is_some() {
                    field = name;
                }
                text.clear();
            }
            Event::Text(value) => text.push_str(&value.xml10_content()),
            Event::GeneralRef(reference) => {
                if let Some(character) = reference.resolve_char_ref().ok().flatten() {
                    text.push(character);
                } else if let Some(value) =
                    quick_xml::escape::resolve_predefined_entity(reference.as_ref())
                {
                    text.push_str(value);
                }
            }
            Event::End(tag) => {
                depth = depth.saturating_sub(1);
                let name = tag.local_name().into_inner();
                if name == "incomingServer" || name == "outgoingServer" {
                    servers.extend(current.take());
                } else if let Some(server) = current.as_mut() {
                    let value = text.trim().to_owned();
                    match field.as_str() {
                        "hostname" => server.hostname = value,
                        "port" => server.port = value,
                        "socketType" => server.socket = value,
                        "authentication" => server.auth.push(value),
                        "username" => server.username = value,
                        _ => {}
                    }
                }
                field.clear();
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    let incoming = servers
        .iter()
        .filter(|server| server.kind == "in:imap")
        .find_map(|server| usable(server, &domain).map(|found| (server, found)))?;
    let outgoing = servers
        .iter()
        .filter(|server| server.kind == "out:smtp")
        .find_map(|server| usable(server, &domain))?;
    let username = match incoming.0.username.trim() {
        "%EMAILADDRESS%" => Some(email.to_owned()),
        "%EMAILLOCALPART%" => Some(local.to_owned()),
        _ => None,
    };
    let (imap_host, imap_port, imap_security) = incoming.1;
    let (smtp_host, smtp_port, smtp_security) = outgoing;
    Some(DetectedMailSettings {
        imap_host,
        imap_port,
        imap_security,
        smtp_host,
        smtp_port,
        smtp_security,
        username,
    })
}

/// The mail domain of an address, when it is one a settings file could be
/// asked of: plain ASCII, with a dot, at most 253 characters.
fn mail_domain(email: &str) -> Option<String> {
    let (local, domain) = email.trim().rsplit_once('@')?;
    let domain = domain.to_ascii_lowercase();
    (!local.is_empty() && valid_host(&domain)).then_some(domain)
}

/// The two places a provider publishes the file on its own domain.
fn urls(domain: &str) -> [String; 2] {
    [
        format!("https://autoconfig.{domain}/mail/config-v1.1.xml"),
        format!("https://{domain}/.well-known/autoconfig/mail/config-v1.1.xml"),
    ]
}

impl Core {
    /// Ask the address's own mail domain for its server settings. `Ok(None)`
    /// when it publishes none we can use. The address itself is not sent.
    pub async fn detect_mail_settings(&self, email: &str) -> Result<Option<DetectedMailSettings>> {
        let email = email.trim();
        let domain = mail_domain(email)
            .ok_or_else(|| CoreError::Other("enter a full email address first".into()))?;
        for url in urls(&domain) {
            let Ok(url) = crate::unsubscribe::validated_public_https_url(&url) else {
                continue;
            };
            let Ok(client) = crate::unsubscribe::guarded_https_client(&url).await else {
                continue;
            };
            let Ok(response) = client.get(url).send().await else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            let Ok(text) = crate::http_body::text(response, MAX_BYTES, "mail settings file").await
            else {
                continue;
            };
            if let Some(found) = parse(&text, email) {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"<?xml version="1.0"?>
<clientConfig version="1.1">
  <emailProvider id="example.org">
    <incomingServer type="pop3">
      <hostname>pop.example.org</hostname><port>995</port><socketType>SSL</socketType>
      <username>%EMAILADDRESS%</username><authentication>password-cleartext</authentication>
    </incomingServer>
    <incomingServer type="imap">
      <hostname>imap.%EMAILDOMAIN%</hostname><port>993</port><socketType>SSL</socketType>
      <username>%EMAILLOCALPART%</username><authentication>password-cleartext</authentication>
    </incomingServer>
    <outgoingServer type="smtp">
      <hostname>smtp.example.org</hostname><port>587</port><socketType>STARTTLS</socketType>
      <username>%EMAILADDRESS%</username><authentication>password-cleartext</authentication>
    </outgoingServer>
  </emailProvider>
</clientConfig>"#;

    #[test]
    fn a_providers_file_gives_the_imap_and_smtp_settings() {
        let found = parse(FILE, "Anna@Example.org").unwrap();
        assert_eq!(found.imap_host, "imap.example.org");
        assert_eq!(
            (found.imap_port, found.imap_security),
            (993, ConnectionSecurity::Tls)
        );
        assert_eq!(found.smtp_host, "smtp.example.org");
        assert_eq!(
            (found.smtp_port, found.smtp_security),
            (587, ConnectionSecurity::Starttls)
        );
        // The pop3 entry was passed over; the name is the part before the @.
        assert_eq!(found.username.as_deref(), Some("Anna"));
    }

    #[test]
    fn servers_without_encryption_or_a_password_sign_in_are_left_out() {
        let plain = FILE.replace(
            "<socketType>SSL</socketType>",
            "<socketType>plain</socketType>",
        );
        assert!(parse(&plain, "a@example.org").is_none(), "plain IMAP");
        let oauth = FILE.replace(
            "<authentication>password-cleartext</authentication>",
            "<authentication>OAuth2</authentication>",
        );
        assert!(parse(&oauth, "a@example.org").is_none(), "OAuth2 only");
        let no_smtp = FILE.replace("outgoingServer", "somethingElse");
        assert!(parse(&no_smtp, "a@example.org").is_none());
    }

    #[test]
    fn hostile_or_broken_files_give_nothing_and_never_panic() {
        for bad in [
            "",
            "not xml at all",
            "<clientConfig><incomingServer type=\"imap\"><hostname>a b.example.org</hostname>",
            // A host with characters that could end a command line.
            &FILE.replace("imap.%EMAILDOMAIN%", "imap.example.org\r\nX"),
            &FILE.replace("<port>993</port>", "<port>0</port>"),
            &FILE.replace("<port>993</port>", "<port>99999</port>"),
            &FILE.replace("imap.%EMAILDOMAIN%", "localhost"),
            &format!("<!DOCTYPE x [<!ENTITY a \"b\">]>{FILE}&a;"),
        ] {
            // Either nothing, or a settings pair that passed every check.
            if let Some(found) = parse(bad, "a@example.org") {
                assert!(valid_host(&found.imap_host) && valid_host(&found.smtp_host));
            }
        }
        assert!(parse(FILE, "no-at-sign").is_none());
        assert!(parse(&"<a>".repeat(50_000), "a@example.org").is_none());
    }

    #[test]
    fn only_the_providers_own_domain_is_asked() {
        assert_eq!(mail_domain("a@Example.ORG").as_deref(), Some("example.org"));
        for bad in [
            "",
            "a",
            "@example.org",
            "a@localhost",
            "a@exa mple.org",
            "a@ex/ample.org",
            "a@example.org:25",
            "a@ünï.example",
        ] {
            assert_eq!(mail_domain(bad), None, "{bad:?}");
        }
        let [first, second] = urls("example.org");
        assert_eq!(first, "https://autoconfig.example.org/mail/config-v1.1.xml");
        assert_eq!(
            second,
            "https://example.org/.well-known/autoconfig/mail/config-v1.1.xml"
        );
    }
}
