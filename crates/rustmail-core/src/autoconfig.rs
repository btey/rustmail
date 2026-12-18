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
    parse_incoming(xml, email, false)
}

/// Like [`parse`]; with `pop3` the incoming server is the file's POP3 one
/// (its settings are in the `imap_*` fields, which the form uses for POP3).
pub fn parse_incoming(xml: &str, email: &str, pop3: bool) -> Option<DetectedMailSettings> {
    let incoming_kind = if pop3 { "in:pop3" } else { "in:imap" };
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
        .filter(|server| server.kind == incoming_kind)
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

/// Which calendar or contacts service to look for (RFC 6764).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavKind {
    Calendar,
    Contacts,
}

impl DavKind {
    fn well_known(self) -> &'static str {
        match self {
            DavKind::Calendar => "caldav",
            DavKind::Contacts => "carddav",
        }
    }
}

/// The server address an answer to `GET /.well-known/caldav` (or carddav)
/// points to: where a redirect leads, or the address itself when the server
/// answers there in WebDAV (207) or asks for a password (401). Anything else,
/// such as a web page, is not a calendar or contacts server.
fn dav_address(status: u16, location: Option<&str>, asked: &url::Url) -> Option<String> {
    match status {
        301 | 302 | 303 | 307 | 308 => {
            let target = asked.join(location?.trim()).ok()?;
            crate::unsubscribe::validated_public_https_url(target.as_str())
                .ok()
                .map(|url| url.to_string())
        }
        207 | 401 => Some(asked.to_string()),
        _ => None,
    }
}

impl Core {
    /// Asks the address's own domain where its calendar or contacts server
    /// is, by the well-known address of RFC 6764. `Ok(None)` when it names
    /// none. Only the domain is asked, over HTTPS to a public address, with no
    /// redirect followed (the answer is the address, not a visit to it); the
    /// address itself is not sent. Then the domain's SRV records, then, for a
    /// domain hosted by a provider, the provider's well-known address and SRV
    /// records (found through the domain's MX records).
    pub async fn detect_dav_address(&self, email: &str, kind: DavKind) -> Result<Option<String>> {
        let domain = mail_domain(email)
            .ok_or_else(|| CoreError::Other("enter a full email address first".into()))?;
        if let Some(found) = well_known_dav(&domain, kind).await {
            return Ok(Some(found));
        }
        // Nothing at the well-known address: the domain's SRV record names the
        // server (RFC 6764 section 3).
        if let Some(found) = srv_dav_address(&domain, kind, &[]).await {
            return Ok(Some(found));
        }
        // A domain hosted by a provider: the provider's own server, found
        // through the domain's mail exchanger, as for mail settings. Only the
        // provider's domain is asked, never the address.
        for provider in mx_provider_domains(&domain, &[]).await {
            if let Some(found) = well_known_dav(&provider, kind).await {
                return Ok(Some(found));
            }
            if let Some(found) = srv_dav_address(&provider, kind, &[]).await {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Ask the address's own mail domain for its server settings. `Ok(None)`
    /// when it publishes none we can use. The address itself is not sent.
    pub async fn detect_mail_settings(&self, email: &str) -> Result<Option<DetectedMailSettings>> {
        self.detect_mail_settings_for(email, false).await
    }

    /// The same for a POP3 account (`pop3`): the incoming server is the
    /// provider's POP3 one, where it publishes one.
    pub async fn detect_mail_settings_for(
        &self,
        email: &str,
        pop3: bool,
    ) -> Result<Option<DetectedMailSettings>> {
        let email = email.trim();
        let domain = mail_domain(email)
            .ok_or_else(|| CoreError::Other("enter a full email address first".into()))?;
        if let Some(found) = published_file(&domain, email, pop3).await {
            return Ok(Some(found));
        }
        // No published file: the domain's SRV records (RFC 6186).
        if let Some(found) = srv_settings(&domain, &[], pop3).await {
            return Ok(Some(found));
        }
        // A domain hosted by a provider: the provider's own file, found
        // through the domain's mail exchanger (the way Thunderbird guesses).
        for provider in mx_provider_domains(&domain, &[]).await {
            if let Some(found) = published_file(&provider, email, pop3).await {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }
}

/// What `https://<domain>/.well-known/caldav` (or carddav) says, by the rules
/// of [`dav_address`]; no redirect is followed.
async fn well_known_dav(domain: &str, kind: DavKind) -> Option<String> {
    let asked = crate::unsubscribe::validated_public_https_url(&format!(
        "https://{domain}/.well-known/{}",
        kind.well_known()
    ))
    .ok()?;
    let client = crate::unsubscribe::guarded_https_client(&asked)
        .await
        .ok()?;
    let response = client.get(asked.clone()).send().await.ok()?;
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    dav_address(response.status().as_u16(), location.as_deref(), &asked)
}

/// The settings file a domain publishes in the two usual places, if any.
async fn published_file(domain: &str, email: &str, pop3: bool) -> Option<DetectedMailSettings> {
    for url in urls(domain) {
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
        if let Some(found) = parse_incoming(&text, email, pop3) {
            return Some(found);
        }
    }
    None
}

/// Second-level labels that sit under a country code (`co.uk`, `com.au`).
const COUNTRY_SECOND_LEVELS: [&str; 8] = ["co", "com", "org", "net", "ac", "gov", "edu", "ne"];

/// The registered part of a host name: its last two labels, or three under
/// `co.uk` and the like. There is no public-suffix list here, so a few
/// unusual names come out too short; the file is then simply not found.
pub(crate) fn base_domain(host: &str) -> Option<String> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if !valid_host(&host) {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let keep = match labels.as_slice() {
        [.., second, tld] if tld.len() == 2 && COUNTRY_SECOND_LEVELS.contains(second) => 3,
        _ => 2,
    };
    (labels.len() >= keep).then(|| labels[labels.len() - keep..].join("."))
}

/// The domains of the first two mail exchangers of `domain`, other than the
/// domain itself, without repeats.
async fn mx_provider_domains(domain: &str, resolvers: &[std::net::SocketAddr]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for host in crate::dns_srv::lookup_mx(domain, resolvers)
        .await
        .iter()
        .take(2)
    {
        if let Some(base) = base_domain(host).filter(|base| base != domain && !found.contains(base))
        {
            found.push(base);
        }
    }
    found
}

/// The address a domain's SRV record names for a calendar or contacts server
/// (`_caldavs._tcp`, `_carddavs._tcp`; secure services only), with the `path=`
/// of its TXT record, or the well-known path when it has none. The path must
/// start with `/` and hold no control characters or spaces; the address must
/// pass the same public-HTTPS rules as one read from a redirect.
pub async fn srv_dav_address(
    domain: &str,
    kind: DavKind,
    resolvers: &[std::net::SocketAddr],
) -> Option<String> {
    let name = format!("_{}s._tcp.{domain}", kind.well_known());
    let record = crate::dns_srv::lookup_srv(&name, resolvers)
        .await
        .into_iter()
        .find(|record| record.port > 0 && valid_host(&record.target))?;
    let path = crate::dns_srv::lookup_txt_path(&name, resolvers)
        .await
        .filter(|path| {
            path.starts_with('/')
                && path.len() <= 200
                && !path.chars().any(|c| c.is_control() || c == ' ')
        })
        .unwrap_or_else(|| format!("/.well-known/{}", kind.well_known()));
    let port = if record.port == 443 {
        String::new()
    } else {
        format!(":{}", record.port)
    };
    crate::unsubscribe::validated_public_https_url(&format!(
        "https://{}{port}{path}",
        record.target
    ))
    .ok()
    .map(|url| url.to_string())
}

/// The settings a domain's SRV records name: IMAP over TLS before IMAP with
/// STARTTLS, and the same for submission. A record with the target "." says
/// the service is not offered, and a name that is not a plain host name is
/// left out. `resolvers` empty means the system's. No sign-in name is given.
pub async fn srv_settings(
    domain: &str,
    resolvers: &[std::net::SocketAddr],
    pop3: bool,
) -> Option<DetectedMailSettings> {
    async fn first(
        domain: &str,
        resolvers: &[std::net::SocketAddr],
        services: [(&str, ConnectionSecurity); 2],
    ) -> Option<(String, u16, ConnectionSecurity)> {
        for (service, security) in services {
            let name = format!("{service}._tcp.{domain}");
            for record in crate::dns_srv::lookup_srv(&name, resolvers).await {
                if record.port > 0 && valid_host(&record.target) {
                    return Some((record.target, record.port, security));
                }
            }
        }
        None
    }
    let (imap_host, imap_port, imap_security) = first(
        domain,
        resolvers,
        if pop3 {
            [
                ("_pop3s", ConnectionSecurity::Tls),
                ("_pop3", ConnectionSecurity::Starttls),
            ]
        } else {
            [
                ("_imaps", ConnectionSecurity::Tls),
                ("_imap", ConnectionSecurity::Starttls),
            ]
        },
    )
    .await?;
    let (smtp_host, smtp_port, smtp_security) = first(
        domain,
        resolvers,
        [
            ("_submissions", ConnectionSecurity::Tls),
            ("_submission", ConnectionSecurity::Starttls),
        ],
    )
    .await?;
    Some(DetectedMailSettings {
        imap_host,
        imap_port,
        imap_security,
        smtp_host,
        smtp_port,
        smtp_security,
        username: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn srv_records_give_secure_servers_with_the_better_service_first() {
        // A resolver that answers by the service asked.
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 512];
            loop {
                let Ok((size, from)) = server.recv_from(&mut buffer).await else {
                    return;
                };
                let query = buffer[..size].to_vec();
                let (name, _) = crate::dns_srv::read_name_for_tests(&query, 12);
                let answers: &[(u16, &str)] = if name.starts_with("_imaps.") {
                    &[(993, "imap.example.org")]
                } else if name.starts_with("_submission.") {
                    &[(587, "smtp.example.org")]
                } else {
                    &[]
                };
                let packet = crate::dns_srv::answer_for_tests(&query, answers);
                let _ = server.send_to(&packet, from).await;
            }
        });
        let found = srv_settings("example.org", &[address], false)
            .await
            .unwrap();
        assert_eq!(found.imap_host, "imap.example.org");
        assert_eq!(found.imap_security, ConnectionSecurity::Tls);
        assert_eq!(found.smtp_host, "smtp.example.org");
        assert_eq!(found.smtp_port, 587);
        assert_eq!(found.smtp_security, ConnectionSecurity::Starttls);
        assert!(found.username.is_none());
    }

    #[test]
    fn a_provider_domain_is_the_registered_part_of_a_host() {
        assert_eq!(
            base_domain("in1-smtp.messagingengine.com.").as_deref(),
            Some("messagingengine.com")
        );
        assert_eq!(
            base_domain("mx.example.co.uk").as_deref(),
            Some("example.co.uk")
        );
        assert_eq!(base_domain("example.org").as_deref(), Some("example.org"));
        assert_eq!(base_domain("localhost"), None);
        assert_eq!(base_domain("bad host.example.org"), None);
    }

    #[tokio::test]
    async fn the_mail_exchangers_name_the_provider_to_ask() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 512];
            loop {
                let Ok((size, from)) = server.recv_from(&mut buffer).await else {
                    return;
                };
                let packet = crate::dns_srv::mx_answer_for_tests(
                    &buffer[..size],
                    &[
                        (20, "in2-smtp.messagingengine.com"),
                        (10, "in1-smtp.messagingengine.com"),
                        (30, "mail.example.org"),
                    ],
                );
                let _ = server.send_to(&packet, from).await;
            }
        });
        // Both exchangers of the provider give one domain; the domain's own
        // name is never asked again.
        assert_eq!(
            mx_provider_domains("example.org", &[address]).await,
            vec!["messagingengine.com".to_owned()]
        );
        assert!(
            mx_provider_domains("messagingengine.com", &[address])
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn an_srv_and_txt_record_name_the_calendar_server_and_its_path() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 512];
            loop {
                let Ok((size, from)) = server.recv_from(&mut buffer).await else {
                    return;
                };
                let query = buffer[..size].to_vec();
                // The type is the two bytes before the class at the end.
                let is_txt = query[size - 4..size - 2] == [0, 16];
                let packet = if is_txt {
                    crate::dns_srv::txt_answer_for_tests(&query, &["path=/dav/cal/"])
                } else {
                    crate::dns_srv::answer_for_tests(&query, &[(8443, "dav.example.org")])
                };
                let _ = server.send_to(&packet, from).await;
            }
        });
        // A public name cannot be resolved here, so only the rules before
        // that step are checked: the record is read and the URL is built.
        let name = "_caldavs._tcp.example.org";
        let records = crate::dns_srv::lookup_srv(name, &[address]).await;
        assert_eq!(records[0].port, 8443);
        assert_eq!(
            crate::dns_srv::lookup_txt_path(name, &[address])
                .await
                .as_deref(),
            Some("/dav/cal/")
        );
    }

    #[test]
    fn a_well_known_answer_names_the_server_or_nothing() {
        let asked = url::Url::parse("https://example.org/.well-known/caldav").unwrap();
        assert_eq!(
            dav_address(301, Some("/dav/"), &asked).as_deref(),
            Some("https://example.org/dav/")
        );
        assert_eq!(
            dav_address(308, Some("https://cal.example.net/x/"), &asked).as_deref(),
            Some("https://cal.example.net/x/")
        );
        assert_eq!(dav_address(401, None, &asked), Some(asked.to_string()));
        assert_eq!(dav_address(207, None, &asked), Some(asked.to_string()));
        // A web page, a missing file, a redirect with nowhere to go, and
        // redirects to plain HTTP, a private address or a name with a login.
        assert_eq!(dav_address(200, None, &asked), None);
        assert_eq!(dav_address(404, None, &asked), None);
        assert_eq!(dav_address(301, None, &asked), None);
        for bad in [
            "http://example.org/dav/",
            "https://127.0.0.1/dav/",
            "https://192.168.1.5/dav/",
            "https://user:pw@example.org/dav/",
        ] {
            assert_eq!(dav_address(301, Some(bad), &asked), None, "{bad}");
        }
    }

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
    fn a_pop3_account_gets_the_providers_pop3_server_and_the_same_smtp() {
        let found = parse_incoming(FILE, "Anna@Example.org", true).unwrap();
        assert_eq!(found.imap_host, "pop.example.org");
        assert_eq!(
            (found.imap_port, found.imap_security),
            (995, ConnectionSecurity::Tls)
        );
        assert_eq!(found.smtp_host, "smtp.example.org");
        // The sign-in name is the pop3 entry's: the whole address.
        assert_eq!(found.username.as_deref(), Some("Anna@Example.org"));
        // A file with no POP3 server gives nothing for POP3.
        let imap_only = FILE.replace("type=\"pop3\"", "type=\"other\"");
        assert!(parse_incoming(&imap_only, "a@example.org", true).is_none());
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
