//! The HTTP side of ActiveSync (MS-ASHTTP): `OPTIONS`, protocol version
//! negotiation and one WBXML command per `POST`.
//!
//! The password goes only to the account's own server address, in a Basic
//! `Authorization` header over TLS (plain http is accepted for this computer
//! only, which is what the tests use). Redirects are never followed: a
//! redirect would carry the password elsewhere. Responses are read through the
//! bounded readers, then decoded under the WBXML limits. Nothing here logs a
//! header, a query or a body.

use super::settings::is_loopback;
use super::wbxml::{self, Node};
use crate::error::{CoreError, Result};
use crate::models::SecretString;
use std::time::Duration;

/// Sent as `DeviceType`. Servers keep a list of devices per user under it.
pub const DEVICE_TYPE: &str = "RustMail";
/// Protocol versions the client can speak, best first. 14.1 is preferred
/// because the folder, mail and calendar mappings are written against it;
/// 16.x is used only when a server does not offer 14.x, and 12.1 as the
/// oldest.
pub const PREFERRED_VERSIONS: &[&str] = &["14.1", "16.1", "16.0", "14.0", "12.1"];
const WBXML_TYPE: &str = "application/vnd.ms-sync.wbxml";
/// Most a response may weigh (a message with attachments comes through
/// `ItemOperations`).
const DEFAULT_MAX_RESPONSE: usize = 48 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// What the server said to `OPTIONS`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerInfo {
    /// `MS-ASProtocolVersions`.
    pub versions: Vec<String>,
    /// `MS-ASProtocolCommands`.
    pub commands: Vec<String>,
    /// `MS-Server-ActiveSync`, the server's own version string.
    pub server_version: String,
}

impl ServerInfo {
    /// The best version both sides speak.
    pub fn best_version(&self) -> Option<&'static str> {
        PREFERRED_VERSIONS
            .iter()
            .copied()
            .find(|wanted| self.versions.iter().any(|offered| offered == wanted))
    }

    pub fn supports(&self, command: &str) -> bool {
        self.commands.iter().any(|known| known == command)
    }
}

/// How one command is sent.
#[derive(Debug, Clone, Copy)]
pub struct CommandOptions {
    pub timeout: Duration,
    pub max_response: usize,
    /// A command that must never be repeated by itself (`SendMail`): once the
    /// request may have reached the server, a timeout, a broken connection or
    /// a server error is reported as [`CoreError::SendUncertain`], not as an
    /// error that a retry would answer.
    pub uncertain: bool,
}

impl Default for CommandOptions {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            max_response: DEFAULT_MAX_RESPONSE,
            uncertain: false,
        }
    }
}

/// The answer to a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// `200`; the document, or `None` for an empty body (a `Sync` or `Ping`
    /// with nothing to report).
    Ok(Option<Node>),
    /// `449`: the server wants the device provisioned (again).
    NeedsProvision,
}

/// Everything needed to talk to one account's server.
#[derive(Clone)]
pub struct ClientParams {
    pub endpoint: url::Url,
    /// The name sent with the password (`DOMAIN\user` or the plain login).
    pub login: String,
    pub password: SecretString,
    pub device_id: String,
    pub accept_invalid_certs: bool,
    /// Certificate chain and private key (PEM) for servers that want mutual
    /// TLS; both or none.
    pub client_certificate_pem: String,
    pub client_key_pem: SecretString,
    /// Extra trusted root certificates (PEM, one or several) for a server
    /// with a privately issued certificate; the name and expiry checks stay.
    pub trusted_certificate_pem: String,
    /// `http://…` or `socks5h://…` from [`crate::proxy_url`].
    pub proxy: Option<String>,
}

impl std::fmt::Debug for ClientParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientParams")
            .field("host", &self.endpoint.host_str())
            .field("login", &"<hidden>")
            .field("password", &self.password)
            .field("proxy", &self.proxy.as_ref().map(|_| "<set>"))
            .finish_non_exhaustive()
    }
}

/// An ActiveSync HTTP client for one account.
#[derive(Clone)]
pub struct EasClient {
    http: reqwest::Client,
    params: ClientParams,
    version: String,
    policy_key: String,
}

impl std::fmt::Debug for EasClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EasClient")
            .field("params", &self.params)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// A transport failure without the URL (its query holds the login name).
fn transport_error(error: reqwest::Error) -> CoreError {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(next) = source {
        text.push_str(": ");
        text.push_str(&next.to_string());
        source = next.source();
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("certificate")
        || lower.contains("unknownissuer")
        || lower.contains("handshake")
    {
        return CoreError::Tls(format!(
            "The server's certificate could not be verified ({text}). For a server with a \
             self-signed or private certificate, allow untrusted certificates for this account."
        ));
    }
    if error.is_timeout() || error.is_connect() {
        return CoreError::Offline;
    }
    CoreError::Network(format!("ActiveSync request failed: {text}"))
}

impl EasClient {
    pub fn new(params: ClientParams) -> Result<Self> {
        if params.endpoint.scheme() != "https" && !is_loopback(&params.endpoint) {
            return Err(CoreError::Tls(
                "ActiveSync needs https; the password is sent to the server.".into(),
            ));
        }
        let mut builder = reqwest::Client::builder()
            .user_agent("Rustmail")
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(params.accept_invalid_certs);
        if let Some(proxy) = &params.proxy {
            builder = builder.proxy(
                reqwest::Proxy::all(proxy)
                    .map_err(|_| CoreError::Other("The proxy setting is not valid.".into()))?,
            );
        }
        if !params.trusted_certificate_pem.trim().is_empty() {
            let certificates =
                reqwest::Certificate::from_pem_bundle(params.trusted_certificate_pem.as_bytes())
                    .map_err(|_| {
                        CoreError::Tls("The trusted server certificate is not valid PEM.".into())
                    })?;
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        if !params.client_certificate_pem.trim().is_empty() && !params.client_key_pem.is_empty() {
            let mut pem = params.client_certificate_pem.clone().into_bytes();
            pem.push(b'\n');
            pem.extend_from_slice(params.client_key_pem.expose().as_bytes());
            let identity = reqwest::Identity::from_pem(&pem).map_err(|_| {
                CoreError::Tls("The client certificate or its key is not valid.".into())
            })?;
            builder = builder.identity(identity);
        }
        let http = builder
            .build()
            .map_err(|error| CoreError::Network(format!("http client: {}", error.without_url())))?;
        Ok(Self {
            http,
            params,
            version: PREFERRED_VERSIONS[0].to_owned(),
            policy_key: "0".into(),
        })
    }

    pub fn params(&self) -> &ClientParams {
        &self.params
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// Use `version` from now on (one `OPTIONS` negotiated it, or the saved
    /// setting says so).
    pub fn set_version(&mut self, version: &str) {
        self.version = version.to_owned();
    }

    pub fn policy_key(&self) -> &str {
        &self.policy_key
    }

    /// The policy key the server granted (`"0"` while the device is not
    /// provisioned).
    pub fn set_policy_key(&mut self, key: &str) {
        self.policy_key = key.to_owned();
    }

    fn command_url(&self, command: &str) -> url::Url {
        let mut url = self.params.endpoint.clone();
        url.query_pairs_mut()
            .append_pair("Cmd", command)
            .append_pair("User", &self.params.login)
            .append_pair("DeviceId", &self.params.device_id)
            .append_pair("DeviceType", DEVICE_TYPE);
        url
    }

    fn request(&self, method: reqwest::Method, url: url::Url) -> reqwest::RequestBuilder {
        self.http
            .request(method, url)
            .basic_auth(&self.params.login, Some(self.params.password.expose()))
            .header("MS-ASProtocolVersion", &self.version)
    }

    /// `OPTIONS`: the versions and commands the server offers.
    pub async fn options(&self) -> Result<ServerInfo> {
        let response = self
            .request(reqwest::Method::OPTIONS, self.params.endpoint.clone())
            .timeout(DEFAULT_TIMEOUT)
            .send()
            .await
            .map_err(transport_error)?;
        check_status(response.status().as_u16(), response.headers())?;
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_owned()
        };
        let list = |value: String| {
            value
                .split(',')
                .map(|item| item.trim().to_owned())
                .filter(|item| !item.is_empty())
                .collect::<Vec<_>>()
        };
        let info = ServerInfo {
            versions: list(header("MS-ASProtocolVersions")),
            commands: list(header("MS-ASProtocolCommands")),
            server_version: header("MS-Server-ActiveSync"),
        };
        if info.versions.is_empty() {
            return Err(CoreError::Network(
                "The server did not say which ActiveSync versions it speaks. Check the address."
                    .into(),
            ));
        }
        Ok(info)
    }

    /// Ask the server what it offers and settle on one version.
    pub async fn negotiate(&mut self) -> Result<ServerInfo> {
        let info = self.options().await?;
        let version = info.best_version().ok_or_else(|| {
            CoreError::Network(format!(
                "The server offers ActiveSync versions {} but Rustmail needs 12.1, 14.0, 14.1 or 16.x.",
                info.versions.join(", ")
            ))
        })?;
        self.version = version.to_owned();
        Ok(info)
    }

    /// Send `request` as `command` and decode the answer.
    pub async fn command(&self, command: &str, request: Option<&Node>) -> Result<Reply> {
        self.command_with(command, request, &CommandOptions::default())
            .await
    }

    pub async fn command_with(
        &self,
        command: &str,
        request: Option<&Node>,
        options: &CommandOptions,
    ) -> Result<Reply> {
        let trace = std::env::var_os("RUSTMAIL_EAS_TRACE").is_some();
        if trace && let Some(request) = request {
            eprintln!("EAS {command} request\n{}", wbxml::outline(request));
        }
        let body = match request {
            Some(request) => Some(wbxml::encode(request)?),
            None => None,
        };
        let mut retries = 0u32;
        loop {
            let mut builder = self
                .request(reqwest::Method::POST, self.command_url(command))
                .timeout(options.timeout)
                .header("Content-Type", WBXML_TYPE)
                .header("Accept", WBXML_TYPE);
            if self.policy_key != "0" {
                builder = builder.header("X-MS-PolicyKey", &self.policy_key);
            }
            if let Some(body) = &body {
                builder = builder.body(body.clone());
            }
            let response = builder.send().await.map_err(|error| {
                // A refused connection means nothing went out; anything later
                // (a timeout, a reset) says nothing about what the server did.
                if options.uncertain && !error.is_connect() {
                    return CoreError::SendUncertain(format!(
                        "the answer to the send was lost ({})",
                        transport_error(error)
                    ));
                }
                transport_error(error)
            })?;
            let status = response.status().as_u16();
            if status == 449 {
                return Ok(Reply::NeedsProvision);
            }
            if options.uncertain && (500..=599).contains(&status) {
                return Err(CoreError::SendUncertain(format!(
                    "the server answered HTTP {status} to the send"
                )));
            }
            // A busy or failing server: wait as it asks (or back off with
            // some jitter) and try again a bounded number of times. A send
            // is never repeated by itself.
            if !options.uncertain
                && let Some(wait) = retry_wait(status, response.headers(), retries)
            {
                retries += 1;
                tracing::debug!(status, retries, "activesync request retried");
                tokio::time::sleep(wait).await;
                continue;
            }
            check_status(status, response.headers())?;
            let body =
                crate::http_body::bytes(response, options.max_response, "ActiveSync response")
                    .await?;
            if body.is_empty() {
                return Ok(Reply::Ok(None));
            }
            let answer = wbxml::decode(&body)?;
            if trace {
                eprintln!("EAS {command} answer\n{}", wbxml::outline(&answer));
            }
            return Ok(Reply::Ok(Some(answer)));
        }
    }
}

/// How many times one request is repeated after a busy or failing answer.
const MAX_RETRIES: u32 = 3;
/// The longest `Retry-After` that is waited out inside a request, in units of
/// [`backoff_unit_ms`] (seconds in production). A longer one is reported and the
/// sync loop backs off instead.
const MAX_RETRY_AFTER_UNITS: u64 = 60;

static BACKOFF_UNIT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1000);

/// The length of one "second" of waiting between retries; tests make it
/// short. Not for production use.
#[doc(hidden)]
pub fn set_backoff_unit_ms(unit: u64) {
    BACKOFF_UNIT_MS.store(unit.max(1), std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn backoff_unit_ms() -> u64 {
    BACKOFF_UNIT_MS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The `Retry-After` header in seconds (a number; dates are not used).
fn retry_after_units(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// How long to wait before repeating a request that got `status`, or `None`
/// when it is not repeated (not a busy/failing answer, too many tries, or a
/// `Retry-After` longer than is worth holding the request for).
fn retry_wait(status: u16, headers: &reqwest::header::HeaderMap, retries: u32) -> Option<Duration> {
    if retries >= MAX_RETRIES || !matches!(status, 429 | 500 | 502 | 503 | 504) {
        return None;
    }
    // A plain 500 is usually a bug on the server: one more try only.
    if status == 500 && retries >= 1 {
        return None;
    }
    let unit = backoff_unit_ms();
    let units = match retry_after_units(headers) {
        Some(asked) if asked > MAX_RETRY_AFTER_UNITS => return None,
        Some(asked) => asked.max(1),
        // 1, 2, 4 ... seconds.
        None => 1u64 << retries.min(5),
    };
    let jitter = rand::random::<u64>() % (unit / 4 + 1);
    Some(Duration::from_millis(units.saturating_mul(unit) + jitter))
}

/// What a non-success HTTP status means for the user.
fn check_status(status: u16, headers: &reqwest::header::HeaderMap) -> Result<()> {
    match status {
        200..=299 => Ok(()),
        401 => Err(CoreError::NeedsReauth),
        403 => Err(CoreError::Auth(
            "The server refused access. ActiveSync may be switched off for this user.".into(),
        )),
        404 => Err(CoreError::Network(
            "There is no ActiveSync service at this address.".into(),
        )),
        451 => Err(CoreError::Network(
            match headers
                .get("X-MS-Location")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| url::Url::parse(value).ok())
                .and_then(|url| url.host_str().map(str::to_owned))
            {
                Some(host) => format!(
                    "The server says this mailbox is on another server ({host}). Enter that address."
                ),
                None => {
                    "The server says this mailbox is on another server. Enter that address.".into()
                }
            },
        )),
        300..=399 => Err(CoreError::Network(
            "The server redirected the request. Rustmail does not follow redirects with a \
             password; enter the final address."
                .into(),
        )),
        429 | 503 => Err(CoreError::Network(
            "The server is busy; try again in a few minutes.".into(),
        )),
        500..=599 => Err(CoreError::Network(format!(
            "The server failed to answer (HTTP {status})."
        ))),
        _ => Err(CoreError::Network(format!(
            "The server answered HTTP {status}."
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_version_prefers_14_1_then_16_then_older() {
        let info = |versions: &str| ServerInfo {
            versions: versions.split(',').map(str::to_owned).collect(),
            ..Default::default()
        };
        assert_eq!(
            info("2.5,12.0,12.1,14.0,14.1,16.0,16.1").best_version(),
            Some("14.1")
        );
        assert_eq!(info("2.5,14.0,16.0,16.1").best_version(), Some("16.1"));
        assert_eq!(info("2.5,12.0,12.1").best_version(), Some("12.1"));
        assert_eq!(info("2.5,12.0").best_version(), None);
    }

    #[test]
    fn busy_answers_are_retried_a_bounded_number_of_times() {
        set_backoff_unit_ms(1000);
        let mut headers = reqwest::header::HeaderMap::new();
        // Not a busy answer.
        assert!(retry_wait(200, &headers, 0).is_none());
        assert!(retry_wait(401, &headers, 0).is_none());
        // 1 s, 2 s, 4 s (plus a quarter at most), then no more.
        for (retries, units) in [(0u32, 1u64), (1, 2), (2, 4)] {
            let wait = retry_wait(503, &headers, retries).unwrap();
            assert!(wait >= Duration::from_secs(units));
            assert!(wait <= Duration::from_secs(units) + Duration::from_millis(250));
        }
        assert!(retry_wait(503, &headers, 3).is_none());
        // A plain 500 is tried once more only.
        assert!(retry_wait(500, &headers, 0).is_some());
        assert!(retry_wait(500, &headers, 1).is_none());
        // Retry-After is obeyed when it is short and left to the caller
        // when it is long.
        headers.insert(reqwest::header::RETRY_AFTER, "7".parse().unwrap());
        let wait = retry_wait(429, &headers, 0).unwrap();
        assert!(wait >= Duration::from_secs(7) && wait < Duration::from_secs(8));
        headers.insert(reqwest::header::RETRY_AFTER, "3600".parse().unwrap());
        assert!(retry_wait(429, &headers, 0).is_none());
    }

    #[test]
    fn statuses_map_to_messages_and_never_follow_redirects() {
        let headers = reqwest::header::HeaderMap::new();
        assert!(check_status(200, &headers).is_ok());
        assert!(matches!(
            check_status(401, &headers),
            Err(CoreError::NeedsReauth)
        ));
        assert!(matches!(
            check_status(403, &headers),
            Err(CoreError::Auth(_))
        ));
        for status in [301, 302, 404, 451, 500, 503] {
            assert!(matches!(
                check_status(status, &headers),
                Err(CoreError::Network(_))
            ));
        }
    }

    #[test]
    fn the_client_refuses_plain_http_off_this_computer_and_hides_the_password() {
        let params = |endpoint: &str| ClientParams {
            endpoint: url::Url::parse(endpoint).unwrap(),
            login: "ann".into(),
            password: SecretString::new("hunter2"),
            device_id: "ABC".into(),
            accept_invalid_certs: false,
            client_certificate_pem: String::new(),
            client_key_pem: SecretString::default(),
            trusted_certificate_pem: String::new(),
            proxy: None,
        };
        assert!(
            EasClient::new(params(
                "http://mail.example.com/Microsoft-Server-ActiveSync"
            ))
            .is_err()
        );
        let client =
            EasClient::new(params("http://127.0.0.1:9/Microsoft-Server-ActiveSync")).unwrap();
        let debug = format!("{client:?}");
        assert!(!debug.contains("hunter2") && !debug.contains("ann"));
        let url = client.command_url("FolderSync");
        assert_eq!(
            url.query(),
            Some("Cmd=FolderSync&User=ann&DeviceId=ABC&DeviceType=RustMail")
        );
    }
}
