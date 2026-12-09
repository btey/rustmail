//! Autodiscover (MS-OXDSCLI, the POX "mobilesync" flavour): find the
//! ActiveSync address of a mailbox from its e-mail address.
//!
//! The password is sent only to `autodiscover.<domain>` and `<domain>` of the
//! user's own address, over https, and a redirect (an HTTP one, or the
//! `Redirect` action naming another mailbox) is followed only inside that
//! domain, at most four times. A server cannot talk the client into sending
//! the password to an unrelated host; in that case the user is asked to type
//! the address.

use super::settings::{is_loopback, normalize_server};
use crate::error::{CoreError, Result};
use crate::models::SecretString;
use quick_xml::Reader;
use quick_xml::events::Event;
use std::time::Duration;

const MAX_ANSWER: usize = 256 * 1024;
const MAX_HOPS: usize = 4;
const MAX_XML_DEPTH: usize = 32;

/// What Autodiscover found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered {
    /// The ActiveSync address, normalized (see [`normalize_server`]).
    pub server: String,
    pub display_name: Option<String>,
}

pub struct DiscoverParams<'a> {
    pub email: &'a str,
    pub login: &'a str,
    pub password: &'a SecretString,
    pub proxy: Option<&'a str>,
    pub accept_invalid_certs: bool,
    /// Addresses to try instead of the two the e-mail domain gives (tests).
    pub candidates: Option<Vec<url::Url>>,
}

fn domain_of(email: &str) -> Result<String> {
    let (local, domain) = email
        .trim()
        .rsplit_once('@')
        .filter(|(local, domain)| !local.is_empty() && domain.contains('.'))
        .ok_or_else(|| CoreError::Other("Enter a valid e-mail address.".into()))?;
    let _ = local;
    let domain = domain.trim().to_ascii_lowercase();
    if domain
        .chars()
        .any(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '.'))
    {
        return Err(CoreError::Other("The e-mail domain is not valid.".into()));
    }
    Ok(domain)
}

/// The two standard places for `email`.
pub fn candidate_urls(email: &str) -> Result<Vec<url::Url>> {
    let domain = domain_of(email)?;
    ["autodiscover.", ""]
        .iter()
        .map(|prefix| {
            url::Url::parse(&format!(
                "https://{prefix}{domain}/autodiscover/autodiscover.xml"
            ))
            .map_err(|_| CoreError::Other("The e-mail domain is not valid.".into()))
        })
        .collect()
}

fn request_body(email: &str) -> String {
    let email = email
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/mobilesync/requestschema/2006\">\
         <Request><EMailAddress>{email}</EMailAddress>\
         <AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema>\
         </Request></Autodiscover>"
    )
}

/// What the XML answer says.
#[derive(Debug, Default, PartialEq, Eq)]
struct Answer {
    server_url: Option<String>,
    display_name: Option<String>,
    redirect_email: Option<String>,
    error: Option<String>,
}

fn parse_answer(xml: &str) -> Result<Answer> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut answer = Answer::default();
    let mut path: Vec<String> = Vec::new();
    let mut text = String::new();
    let mut server_type = String::new();
    let mut server_url = String::new();
    let mut buffer = Vec::new();
    let bad = |error: quick_xml::Error| {
        CoreError::Network(format!("The Autodiscover answer is not valid XML: {error}"))
    };
    loop {
        match reader.read_event_into(&mut buffer).map_err(bad)? {
            Event::Start(element) => {
                if path.len() >= MAX_XML_DEPTH {
                    return Err(CoreError::Network(
                        "The Autodiscover answer is too deep.".into(),
                    ));
                }
                let name = element.local_name().into_inner().to_owned();
                if name == "Server" {
                    server_type.clear();
                    server_url.clear();
                }
                path.push(name);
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
            Event::End(_) => {
                let Some(name) = path.pop() else { continue };
                let value = text.trim().to_owned();
                let parent = path.last().map(String::as_str).unwrap_or("");
                match (name.as_str(), parent) {
                    ("Type", "Server") => server_type = value,
                    ("Url", "Server") => server_url = value,
                    ("Server", _) => {
                        if server_type.eq_ignore_ascii_case("MobileSync")
                            && !server_url.is_empty()
                            && answer.server_url.is_none()
                        {
                            answer.server_url = Some(std::mem::take(&mut server_url));
                        }
                    }
                    ("DisplayName", "User") if !value.is_empty() => {
                        answer.display_name = Some(value);
                    }
                    ("Redirect", _) if !value.is_empty() => answer.redirect_email = Some(value),
                    ("Message", "Error") if !value.is_empty() => answer.error = Some(value),
                    _ => {}
                }
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    Ok(answer)
}

/// Is `host` the domain itself or inside it (`autodiscover.example.com` for
/// `example.com`)?
fn inside(host: &str, domain: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

enum Step {
    Found(Discovered),
    /// This address has nothing; try the next one.
    Nothing,
}

async fn try_candidate(
    http: &reqwest::Client,
    start: &url::Url,
    email: &str,
    params: &DiscoverParams<'_>,
    scope: &str,
) -> Result<Step> {
    let mut url = start.clone();
    let mut email = email.to_owned();
    let mut scope = scope.to_owned();
    for _ in 0..=MAX_HOPS {
        if url.scheme() != "https" && !is_loopback(&url) {
            return Ok(Step::Nothing);
        }
        let response = http
            .post(url.clone())
            .basic_auth(params.login, Some(params.password.expose()))
            .header("Content-Type", "text/xml; charset=utf-8")
            .body(request_body(&email))
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(_) => return Ok(Step::Nothing),
        };
        let status = response.status().as_u16();
        match status {
            200 => {}
            401 => return Err(CoreError::NeedsReauth),
            301 | 302 | 307 | 308 => {
                let next = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| url.join(value).ok());
                match next {
                    Some(next)
                        if next.host_str().is_some_and(|host| {
                            inside(host, &scope) || next.host() == start.host()
                        }) =>
                    {
                        url = next;
                        continue;
                    }
                    _ => return Ok(Step::Nothing),
                }
            }
            _ => return Ok(Step::Nothing),
        }
        let body = crate::http_body::text(response, MAX_ANSWER, "Autodiscover answer").await?;
        let answer = parse_answer(&body)?;
        if let Some(error) = answer.error {
            return Err(CoreError::Network(format!(
                "Autodiscover reported an error: {error}"
            )));
        }
        if let Some(server) = answer.server_url {
            // The answer's own address may be anywhere (hosted Exchange);
            // only credentials are scoped, and `normalize_server` insists on
            // https.
            let server = normalize_server(&server)?;
            return Ok(Step::Found(Discovered {
                server: server.to_string(),
                display_name: answer.display_name,
            }));
        }
        if let Some(redirect) = answer.redirect_email {
            let domain = domain_of(&redirect)?;
            if !inside(&domain, &scope) && !inside(&scope, &domain) {
                return Err(CoreError::Network(format!(
                    "Autodiscover points to another domain ({domain}). Rustmail does not send \
                     the password there; enter the server address by hand."
                )));
            }
            email = redirect;
            scope = domain.clone();
            let mut next = url.clone();
            if next
                .host_str()
                .is_some_and(|host| host.starts_with("autodiscover."))
            {
                let _ = next.set_host(Some(&format!("autodiscover.{domain}")));
            } else {
                let _ = next.set_host(Some(&domain));
            }
            url = next;
            continue;
        }
        return Ok(Step::Nothing);
    }
    Ok(Step::Nothing)
}

/// Find the ActiveSync address of `params.email`.
pub async fn discover(params: &DiscoverParams<'_>) -> Result<Discovered> {
    let scope = domain_of(params.email).unwrap_or_default();
    let candidates = match &params.candidates {
        Some(candidates) => candidates.clone(),
        None => candidate_urls(params.email)?,
    };
    let mut builder = reqwest::Client::builder()
        .user_agent("Rustmail")
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(25))
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(params.accept_invalid_certs);
    if let Some(proxy) = params.proxy {
        builder = builder.proxy(
            reqwest::Proxy::all(proxy)
                .map_err(|_| CoreError::Other("The proxy setting is not valid.".into()))?,
        );
    }
    let http = builder
        .build()
        .map_err(|error| CoreError::Network(format!("http client: {}", error.without_url())))?;
    for candidate in &candidates {
        match try_candidate(&http, candidate, params.email, params, &scope).await? {
            Step::Found(found) => return Ok(found),
            Step::Nothing => {}
        }
    }
    Err(CoreError::NotFound(
        "Autodiscover found no ActiveSync server for this address. Enter the server address by hand."
            .into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_standard_places_come_from_the_email_domain() {
        let urls = candidate_urls("Ann@Example.COM").unwrap();
        assert_eq!(
            urls.iter().map(url::Url::as_str).collect::<Vec<_>>(),
            [
                "https://autodiscover.example.com/autodiscover/autodiscover.xml",
                "https://example.com/autodiscover/autodiscover.xml"
            ]
        );
        for bad in [
            "",
            "ann",
            "ann@",
            "@example.com",
            "ann@localhost",
            "a@b/c.d",
        ] {
            assert!(candidate_urls(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_answer_with_a_mobilesync_server_is_read_and_others_are_skipped() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006">
 <Response><Culture>en:us</Culture>
  <User><DisplayName>Ann &amp; Co</DisplayName><EMailAddress>ann@example.com</EMailAddress></User>
  <Action><Settings>
   <Server><Type>CertEnroll</Type><Url>https://other.example.com/cert</Url></Server>
   <Server><Type>MobileSync</Type><Url>https://eas.example.com/Microsoft-Server-ActiveSync?x=1&amp;y=2</Url><Name>https://eas.example.com/Microsoft-Server-ActiveSync</Name></Server>
  </Settings></Action></Response></Autodiscover>"#;
        let answer = parse_answer(xml).unwrap();
        assert_eq!(
            answer.server_url.as_deref(),
            Some("https://eas.example.com/Microsoft-Server-ActiveSync?x=1&y=2")
        );
        assert_eq!(answer.display_name.as_deref(), Some("Ann & Co"));
        assert!(answer.redirect_email.is_none() && answer.error.is_none());
    }

    #[test]
    fn redirects_and_errors_are_read() {
        let redirect = "<Autodiscover><Response><Action><Redirect>ann@mail.example.com</Redirect></Action></Response></Autodiscover>";
        assert_eq!(
            parse_answer(redirect).unwrap().redirect_email.as_deref(),
            Some("ann@mail.example.com")
        );
        let error = "<Autodiscover><Response><Error><ErrorCode>600</ErrorCode><Message>Invalid Request</Message></Error></Response></Autodiscover>";
        assert_eq!(
            parse_answer(error).unwrap().error.as_deref(),
            Some("Invalid Request")
        );
        assert!(parse_answer("<a><b></a>").is_err());
        assert!(parse_answer(&format!("{}x{}", "<a>".repeat(100), "</a>".repeat(100))).is_err());
    }

    #[test]
    fn credentials_stay_inside_the_users_domain() {
        assert!(inside("autodiscover.example.com", "example.com"));
        assert!(inside("example.com", "example.com"));
        assert!(!inside("evil-example.com", "example.com"));
        assert!(!inside("example.com.evil.net", "example.com"));
    }

    #[test]
    fn the_request_escapes_the_address() {
        assert!(request_body("a&b@example.com").contains("a&amp;b@example.com"));
    }
}
