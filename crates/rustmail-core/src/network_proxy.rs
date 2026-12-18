//! The profile-wide proxy for traffic that belongs to no account: AI
//! requests, file storage (WebDAV), sender icons, remote images and link
//! previews, and one-click unsubscribe. Accounts keep their own proxy
//! (`proxy_url`); the sign-in proxy is a separate setting.
//!
//! The setting is one URL without a login (`http://host:port` or
//! `socks5://host:port`, `socks5` read as `socks5h`). Loopback addresses
//! (`localhost`, `127.0.0.1`, `::1`) always stay direct, so a local AI server
//! keeps working.
//!
//! **Remote content and unsubscribe never reach the proxy by name.** Those
//! requests refuse non-public addresses and used to pin the answer of the
//! local resolver. A proxy that resolves names itself would bypass that, so
//! they go through [`guarded_proxy_url`]: a relay on a random loopback port
//! that accepts only `CONNECT <name>:443` from this process (a random token
//! is the relay's login), resolves the name locally, refuses any answer with a
//! non-public address and then asks the real proxy for the validated address
//! itself. The TLS session still runs from the client to the site with the
//! host name, so certificate and SNI checks are unchanged.

use crate::error::{CoreError, Result};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, RwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static NETWORK_PROXY: RwLock<Option<String>> = RwLock::new(None);
/// The login for the typed proxy (not for the computer's own, `system`).
static LOGIN: RwLock<Option<(String, String)>> = RwLock::new(None);

/// Set or clear the proxy login. An empty name clears it. The name may not
/// hold `:` (HTTP basic) or control characters and is at most 255 bytes; the
/// password at most 255 bytes.
pub fn validate_login(username: &str, password: &str) -> Result<()> {
    let bad = |text: &str| text.len() > 255 || text.chars().any(char::is_control);
    if username.contains(':') || bad(username) || bad(password) {
        return Err(CoreError::Other(
            "The proxy login is not valid (no colon or control characters in the name, at most 255 characters).".into(),
        ));
    }
    Ok(())
}

/// Use `username` and `password` for the typed proxy (`""` clears the login).
pub fn set_login(username: &str, password: &str) {
    let login = (!username.is_empty() && validate_login(username, password).is_ok())
        .then(|| (username.to_owned(), password.to_owned()));
    if let Ok(mut slot) = LOGIN.write() {
        *slot = login;
    }
}

/// The typed proxy URL with its login in the user info (percent-encoded), the
/// form the HTTP clients take. Without a login it is the plain URL.
fn with_login(url: String) -> String {
    let login = LOGIN.read().ok().and_then(|slot| slot.clone());
    login_url(url, login.as_ref())
}

/// `url` with `login` in its user info; unchanged without one.
fn login_url(url: String, login: Option<&(String, String)>) -> String {
    let Some((user, password)) = login else {
        return url;
    };
    let Ok(mut parsed) = url::Url::parse(&url) else {
        return url;
    };
    if parsed.set_username(user).is_ok() && parsed.set_password(Some(password)).is_ok() {
        parsed.to_string()
    } else {
        url
    }
}

/// The setting that means "use the proxy the environment names".
pub const SYSTEM: &str = "system";

/// Check the setting and return it in the form the HTTP clients take: empty
/// for none, [`SYSTEM`] to follow the environment, otherwise
/// `http://host:port` or `socks5h://host:port`.
pub fn validate(value: &str) -> Result<String> {
    if value.trim().eq_ignore_ascii_case(SYSTEM) {
        return Ok(SYSTEM.to_owned());
    }
    crate::proxy_url::validate_proxy_setting(value, "The proxy")
}

/// The proxy the environment names (`HTTPS_PROXY`, `ALL_PROXY`, `HTTP_PROXY`,
/// either case), the first one that is a proxy this program can use. `get`
/// reads a variable.
pub fn environment_proxy(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ]
    .into_iter()
    .filter_map(get)
    .filter_map(|value| validate(&value).ok())
    .find(|url| !url.is_empty() && url != SYSTEM)
}

/// Set the proxy from the saved setting (a bad value means none).
pub fn set(value: &str) {
    let validated = validate(value).ok();
    let system = validated.as_deref() == Some(SYSTEM);
    let proxy = if system {
        None
    } else {
        validated.filter(|url| !url.is_empty())
    };
    if let Ok(mut slot) = NETWORK_PROXY.write() {
        *slot = proxy;
    }
    SYSTEM_MODE.store(system, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut cache) = SYSTEM_CACHE.lock() {
        *cache = None;
    }
}

static SYSTEM_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// What the computer said last, and when: asking the desktop runs a command,
/// so the answer is kept for a short time.
static SYSTEM_CACHE: Mutex<Option<(std::time::Instant, crate::network_proxy_system::Found)>> =
    Mutex::new(None);
const SYSTEM_CACHE_FOR: Duration = Duration::from_secs(30);

/// What the computer "says" in a test, and the lock the tests that set it
/// hold so they do not change it under each other.
#[cfg(test)]
static TEST_SYSTEM: Mutex<Option<crate::network_proxy_system::Found>> = Mutex::new(None);
#[cfg(test)]
pub(crate) static SYSTEM_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
pub(crate) fn set_system_for_tests(found: crate::network_proxy_system::Found) {
    if let Ok(mut slot) = TEST_SYSTEM.lock() {
        *slot = Some(found);
    }
}

fn system_found() -> crate::network_proxy_system::Found {
    #[cfg(test)]
    if let Ok(slot) = TEST_SYSTEM.lock()
        && let Some(found) = slot.as_ref()
    {
        return found.clone();
    }
    if let Ok(cache) = SYSTEM_CACHE.lock()
        && let Some((at, found)) = cache.as_ref()
        && at.elapsed() < SYSTEM_CACHE_FOR
    {
        return found.clone();
    }
    let found = crate::network_proxy_system::read(
        &|name| std::env::var(name).ok(),
        crate::network_proxy_system::desktop,
    );
    // `NO_PROXY=*` says nothing goes through a proxy.
    let found = if crate::network_proxy_system::no_proxy_means_all(&found.no_proxy) {
        crate::network_proxy_system::Found { url: None, ..found }
    } else {
        found
    };
    if let Ok(mut cache) = SYSTEM_CACHE.lock() {
        *cache = Some((std::time::Instant::now(), found.clone()));
    }
    found
}

/// The proxy URL, when one is set (typed, or what the computer names when the
/// setting is `system`).
pub fn url() -> Option<String> {
    if SYSTEM_MODE.load(std::sync::atomic::Ordering::Relaxed) {
        return system_found().url;
    }
    NETWORK_PROXY
        .read()
        .ok()
        .and_then(|slot| slot.clone())
        .map(with_login)
}

/// Where the computer's proxy is, for an account that uses "System": the kind
/// (HTTP CONNECT or SOCKS5), host and port. `None` when the computer names no
/// proxy that can be used.
pub fn system_endpoint() -> Option<(crate::models::ProxyKind, String, u16)> {
    let url = url::Url::parse(&system_found().url?).ok()?;
    let kind = match url.scheme() {
        "http" => crate::models::ProxyKind::Http,
        "socks5" | "socks5h" => crate::models::ProxyKind::Socks5,
        _ => return None,
    };
    let host = url.host_str()?.trim_matches(['[', ']']).to_owned();
    Some((kind, host, url.port()?))
}

/// The computer's proxy as a URL for an account's HTTP clients.
pub fn system_url() -> Option<String> {
    system_found().url
}

/// Whether `host` is one the computer's `NO_PROXY` list reaches directly: a
/// listed name or address, a name under a listed domain, or everything (`*`).
/// Address ranges (`10.0.0.0/8`) are matched for IPv4 and IPv6 literals.
pub fn system_bypass(host: &str) -> bool {
    let found = system_found();
    bypass_matches(&found.no_proxy, host)
}

pub(crate) fn bypass_matches(entries: &[String], host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    let address: Option<std::net::IpAddr> = host.parse().ok();
    entries.iter().any(|entry| {
        let entry = entry.trim().to_ascii_lowercase();
        if entry == "*" || entry == host {
            return true;
        }
        if entry == "<local>" {
            return !host.contains('.') && address.is_none();
        }
        if let Some((net, bits)) = entry.split_once('/') {
            return match (net.parse::<std::net::IpAddr>(), bits.parse::<u8>(), address) {
                (Ok(net), Ok(bits), Some(address)) => in_network(net, bits, address),
                _ => false,
            };
        }
        // A name matches itself and everything under it; an address only itself.
        let domain = entry.trim_start_matches("*.").trim_start_matches('.');
        address.is_none()
            && !domain.is_empty()
            && (host == domain || host.ends_with(&format!(".{domain}")))
    })
}

fn in_network(net: std::net::IpAddr, bits: u8, address: std::net::IpAddr) -> bool {
    match (net, address) {
        (std::net::IpAddr::V4(net), std::net::IpAddr::V4(address)) if bits <= 32 => {
            let mask = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
            u32::from(net) & mask == u32::from(address) & mask
        }
        (std::net::IpAddr::V6(net), std::net::IpAddr::V6(address)) if bits <= 128 => {
            let mask = u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0);
            u128::from(net) & mask == u128::from(address) & mask
        }
        _ => false,
    }
}

/// Hosts that go direct besides loopback: the computer's `NO_PROXY` list in
/// `system` mode, as the HTTP client reads it (leading comma included).
fn extra_no_proxy() -> String {
    if !SYSTEM_MODE.load(std::sync::atomic::Ordering::Relaxed) {
        return String::new();
    }
    let list = crate::network_proxy_system::no_proxy_list(&system_found().no_proxy);
    if list.is_empty() || list == "*" {
        String::new()
    } else {
        format!(",{list}")
    }
}

/// `builder` with the proxy applied to everything except loopback.
pub fn apply(builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder> {
    match url() {
        Some(url) => apply_url(builder, &url),
        None => Ok(builder),
    }
}

fn apply_url(builder: reqwest::ClientBuilder, url: &str) -> Result<reqwest::ClientBuilder> {
    let proxy = reqwest::Proxy::all(url)
        .map_err(|error| CoreError::Network(format!("proxy setting: {error}")))?
        .no_proxy(reqwest::NoProxy::from_string(&format!(
            "localhost,127.0.0.1,::1{}",
            extra_no_proxy()
        )));
    Ok(builder.proxy(proxy))
}

/// A proxy URL for clients that must keep refusing non-public addresses
/// (remote images, link previews, unsubscribe): `None` without a proxy, else
/// the loopback relay described in the module text. `Some(Err)` when the relay
/// cannot start.
pub async fn guarded_proxy_url() -> Option<Result<String>> {
    let upstream = url()?;
    Some(relay_for(&upstream).await)
}

struct Relay {
    upstream: String,
    url: String,
    task: tokio::task::JoinHandle<()>,
}

static RELAY: Mutex<Option<Relay>> = Mutex::new(None);

async fn relay_for(upstream: &str) -> Result<String> {
    if let Some(relay) = RELAY.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
        && relay.upstream == upstream
        && !relay.task.is_finished()
    {
        return Ok(relay.url.clone());
    }
    let relay = start_relay(upstream).await?;
    let url = relay.url.clone();
    let mut slot = RELAY.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(old) = slot.replace(relay) {
        old.task.abort();
    }
    Ok(url)
}

/// Bind a relay on a random loopback port for `upstream`.
async fn start_relay(upstream: &str) -> Result<Relay> {
    let target = Upstream::parse(upstream)?;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|error| CoreError::Network(format!("local proxy relay: {error}")))?;
    let port = listener
        .local_addr()
        .map_err(|error| CoreError::Network(format!("local proxy relay: {error}")))?
        .port();
    let token = random_token();
    let url = format!("http://rustmail:{token}@127.0.0.1:{port}");
    let task = tokio::spawn(serve(listener, target, token));
    Ok(Relay {
        upstream: upstream.to_owned(),
        url,
        task,
    })
}

fn random_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 18];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Debug)]
struct Upstream {
    socks: bool,
    host: String,
    port: u16,
    /// The proxy login, when it has one.
    login: Option<(String, String)>,
}

impl Upstream {
    fn parse(value: &str) -> Result<Self> {
        let url = url::Url::parse(value)
            .map_err(|_| CoreError::Network("The proxy setting is not valid.".into()))?;
        let socks = match url.scheme() {
            "http" => false,
            "socks5" | "socks5h" => true,
            _ => return Err(CoreError::Network("The proxy setting is not valid.".into())),
        };
        let host = url
            .host_str()
            .ok_or_else(|| CoreError::Network("The proxy setting is not valid.".into()))?
            .trim_matches(['[', ']'])
            .to_owned();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| CoreError::Network("The proxy setting is not valid.".into()))?;
        let decode = |text: &str| {
            percent_encoding::percent_decode_str(text)
                .decode_utf8()
                .map(|text| text.into_owned())
                .map_err(|_| CoreError::Network("The proxy setting is not valid.".into()))
        };
        let login = if url.username().is_empty() {
            None
        } else {
            Some((
                decode(url.username())?,
                decode(url.password().unwrap_or_default())?,
            ))
        };
        Ok(Self {
            socks,
            host,
            port,
            login,
        })
    }
}

const MAX_HEAD: usize = 8 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ADDRESSES: usize = 4;

async fn serve(listener: TcpListener, upstream: Upstream, token: String) {
    let limit = std::sync::Arc::new(tokio::sync::Semaphore::new(64));
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            return;
        };
        if !peer.ip().is_loopback() {
            continue;
        }
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            continue;
        };
        let upstream = upstream.clone();
        let token = token.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = handle(stream, &upstream, &token).await;
        });
    }
}

async fn handle(mut client: TcpStream, upstream: &Upstream, token: &str) -> std::io::Result<()> {
    let head = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client)).await {
        Ok(Ok(head)) => head,
        _ => return reply(&mut client, "400 Bad Request").await,
    };
    let mut lines = head.split("\r\n");
    let request = lines.next().unwrap_or_default();
    let mut parts = request.split(' ');
    if parts.next() != Some("CONNECT") {
        return reply(&mut client, "405 Method Not Allowed").await;
    }
    let authority = parts.next().unwrap_or_default();
    let authorized = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("proxy-authorization")
                && basic_password(value.trim()).is_some_and(|given| constant_eq(&given, token))
        })
    });
    if !authorized {
        return reply(&mut client, "407 Proxy Authentication Required").await;
    }
    let Some((host, port)) = split_authority(authority) else {
        return reply(&mut client, "400 Bad Request").await;
    };
    if port != 443 {
        return reply(&mut client, "403 Forbidden").await;
    }
    let addresses = match resolve_public(&host, port).await {
        Some(addresses) => addresses,
        None => return reply(&mut client, "403 Forbidden").await,
    };
    let mut remote = None;
    for address in addresses.into_iter().take(MAX_ADDRESSES) {
        if let Ok(Ok(stream)) = tokio::time::timeout(DIAL_TIMEOUT, dial(upstream, address)).await {
            remote = Some(stream);
            break;
        }
    }
    let Some(mut remote) = remote else {
        return reply(&mut client, "502 Bad Gateway").await;
    };
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    tokio::io::copy_bidirectional(&mut client, &mut remote)
        .await
        .map(|_| ())
}

async fn reply(client: &mut TcpStream, status: &str) -> std::io::Result<()> {
    let text = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    client.write_all(text.as_bytes()).await
}

/// Read up to the blank line that ends the request head, never beyond
/// [`MAX_HEAD`]. A `CONNECT` request has no body, and the client sends nothing
/// before the answer, so no byte of the tunnel is consumed here.
async fn read_head(client: &mut TcpStream) -> std::io::Result<String> {
    let mut seen = Vec::new();
    let mut byte = [0u8; 1];
    while !seen.ends_with(b"\r\n\r\n") {
        if seen.len() >= MAX_HEAD || client.read(&mut byte).await? == 0 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        seen.push(byte[0]);
    }
    String::from_utf8(seen).map_err(|_| std::io::ErrorKind::InvalidData.into())
}

fn basic_password(value: &str) -> Option<String> {
    use base64::Engine;
    let encoded = value
        .strip_prefix("Basic ")
        .or_else(|| value.strip_prefix("basic "))?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    text.split_once(':')
        .map(|(_, password)| password.to_owned())
}

fn constant_eq(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left
            .bytes()
            .zip(right.bytes())
            .fold(0u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

fn split_authority(authority: &str) -> Option<(String, u16)> {
    let (host, port) = authority.rsplit_once(':')?;
    let host = host.trim_matches(['[', ']']);
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    Some((host.to_owned(), port.parse().ok()?))
}

/// Every address of `host` when all of them are public, otherwise `None`.
async fn resolve_public(host: &str, port: u16) -> Option<Vec<SocketAddr>> {
    let mut addresses: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(address) => vec![SocketAddr::new(address, port)],
        Err(_) => tokio::net::lookup_host((host, port)).await.ok()?.collect(),
    };
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|a| !crate::unsubscribe::is_public_ip(a.ip()))
    {
        return None;
    }
    addresses.sort_unstable();
    addresses.dedup();
    Some(addresses)
}

/// A tunnel to `target` (an address, never a name) through the proxy.
async fn dial(upstream: &Upstream, target: SocketAddr) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect((upstream.host.as_str(), upstream.port)).await?;
    stream.set_nodelay(true).ok();
    let refused = |what: &str| std::io::Error::other(format!("proxy {what}"));
    if upstream.socks {
        // Offer the password method (RFC 1929) only when there is a login.
        let method: u8 = if upstream.login.is_some() { 2 } else { 0 };
        stream.write_all(&[5, 1, method]).await?;
        let mut reply = [0u8; 2];
        stream.read_exact(&mut reply).await?;
        if reply != [5, method] {
            return Err(refused("needs a login method this setting cannot give"));
        }
        if let Some((user, password)) = &upstream.login {
            let (Ok(user_len), Ok(password_len)) =
                (u8::try_from(user.len()), u8::try_from(password.len()))
            else {
                return Err(refused("login is too long"));
            };
            let mut auth = vec![1, user_len];
            auth.extend_from_slice(user.as_bytes());
            auth.push(password_len);
            auth.extend_from_slice(password.as_bytes());
            stream.write_all(&auth).await?;
            let mut verdict = [0u8; 2];
            stream.read_exact(&mut verdict).await?;
            if verdict != [1, 0] {
                return Err(refused("did not accept the login"));
            }
        }
        let mut request = vec![5, 1, 0];
        match target.ip() {
            IpAddr::V4(address) => {
                request.push(1);
                request.extend_from_slice(&address.octets());
            }
            IpAddr::V6(address) => {
                request.push(4);
                request.extend_from_slice(&address.octets());
            }
        }
        request.extend_from_slice(&target.port().to_be_bytes());
        stream.write_all(&request).await?;
        let mut head = [0u8; 4];
        stream.read_exact(&mut head).await?;
        if head[0] != 5 || head[1] != 0 {
            return Err(refused("refused the connection"));
        }
        let skip = match head[3] {
            1 => 6,
            4 => 18,
            3 => {
                let mut length = [0u8; 1];
                stream.read_exact(&mut length).await?;
                usize::from(length[0]) + 2
            }
            _ => return Err(refused("answer is malformed")),
        };
        let mut rest = vec![0u8; skip];
        stream.read_exact(&mut rest).await?;
    } else {
        let authority = match target.ip() {
            IpAddr::V4(address) => format!("{address}:{}", target.port()),
            IpAddr::V6(address) => format!("[{address}]:{}", target.port()),
        };
        let authorization = upstream
            .login
            .as_ref()
            .map(|(user, password)| {
                use base64::Engine;
                format!(
                    "Proxy-Authorization: Basic {}\r\n",
                    base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
                )
            })
            .unwrap_or_default();
        let request =
            format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{authorization}\r\n");
        stream.write_all(request.as_bytes()).await?;
        let mut answer = Vec::new();
        let mut byte = [0u8; 1];
        while !answer.ends_with(b"\r\n\r\n") {
            if answer.len() >= MAX_HEAD || stream.read(&mut byte).await? == 0 {
                return Err(refused("answer is malformed"));
            }
            answer.push(byte[0]);
        }
        let status = String::from_utf8_lossy(&answer);
        if !status
            .lines()
            .next()
            .is_some_and(|line| line.split(' ').nth(1) == Some("200"))
        {
            return Err(refused("refused the CONNECT request"));
        }
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_computers_no_proxy_list_says_which_hosts_are_reached_directly() {
        let list = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let entries = list(&[
            "localhost",
            ".corp.example",
            "*.lan",
            "10.0.0.0/8",
            "fd00::/8",
            "mail.partner.example",
        ]);
        for direct in [
            "localhost",
            "corp.example",
            "imap.corp.example",
            "printer.lan",
            "10.2.3.4",
            "fd12::1",
            "mail.partner.example",
            "IMAP.Corp.Example",
        ] {
            assert!(bypass_matches(&entries, direct), "{direct}");
        }
        for proxied in [
            "example.org",
            "notcorp.example",
            "11.0.0.1",
            "fe80::1",
            "partner.example",
            "192.168.1.1",
        ] {
            assert!(!bypass_matches(&entries, proxied), "{proxied}");
        }
        assert!(bypass_matches(&list(&["*"]), "anything.example"));
        assert!(bypass_matches(&list(&["<local>"]), "intranet"));
        assert!(!bypass_matches(&list(&["<local>"]), "host.example"));
        assert!(!bypass_matches(&[], "host.example"));
        // A bad range matches nothing instead of everything.
        assert!(!bypass_matches(&list(&["10.0.0.0/99", "x/8"]), "10.1.1.1"));
    }

    #[test]
    fn the_system_setting_follows_the_environment_and_ignores_what_it_cannot_use() {
        assert_eq!(validate(" System ").unwrap(), SYSTEM);
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(environment_proxy(env(&[])), None);
        assert_eq!(
            environment_proxy(env(&[("https_proxy", "http://proxy.example:3128")])).as_deref(),
            Some("http://proxy.example:3128")
        );
        // HTTPS_PROXY comes first; a value that is not a proxy is skipped.
        assert_eq!(
            environment_proxy(env(&[
                ("HTTPS_PROXY", "not a proxy at all"),
                ("ALL_PROXY", "socks5://10.0.0.2:1080"),
                ("HTTP_PROXY", "http://other.example:80"),
            ]))
            .as_deref(),
            Some("socks5h://10.0.0.2:1080")
        );
        // A login in the address is refused like in the typed setting.
        assert_eq!(
            environment_proxy(env(&[("HTTPS_PROXY", "http://user:pw@proxy.example:3128")])),
            None
        );
        // The word itself in the environment does not loop.
        assert_eq!(environment_proxy(env(&[("HTTPS_PROXY", "system")])), None);
    }

    use super::*;
    use std::sync::Arc;

    #[test]
    fn the_setting_is_checked_like_the_sign_in_proxy_and_loopback_stays_direct() {
        assert_eq!(validate("").unwrap(), "");
        assert_eq!(
            validate("socks5://127.0.0.1:9050").unwrap(),
            "socks5h://127.0.0.1:9050"
        );
        assert!(validate("http://user:pw@host:3128").is_err());
        assert!(validate("ftp://host").is_err());
        assert!(validate("http://host:3128").is_ok());
    }

    /// A proxy that records the first line it receives and answers `answer`.
    async fn recording_http_upstream(
        answer: &'static str,
    ) -> (u16, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let record = Arc::clone(&record);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    record
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&head).into_owned());
                    let _ = stream.write_all(answer.as_bytes()).await;
                    let _ = stream.write_all(b"tunnel-open").await;
                });
            }
        });
        (port, seen, task)
    }

    async fn connect_through(relay_url: &str, authority: &str, login: &str) -> String {
        let url = url::Url::parse(relay_url).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", url.port().unwrap()))
            .await
            .unwrap();
        use base64::Engine;
        let auth = base64::engine::general_purpose::STANDARD.encode(format!("rustmail:{login}"));
        let request = format!(
            "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            let mut chunk = [0u8; 256];
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        answer.extend_from_slice(&chunk[..read]);
                        if answer.ends_with(b"tunnel-open") || answer.ends_with(b"\r\n\r\n") {
                            if answer.starts_with(b"HTTP/1.1 200")
                                && !answer.ends_with(b"tunnel-open")
                            {
                                continue;
                            }
                            break;
                        }
                    }
                }
            }
        })
        .await;
        String::from_utf8_lossy(&answer).into_owned()
    }

    fn token_of(relay_url: &str) -> String {
        url::Url::parse(relay_url)
            .unwrap()
            .password()
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn the_relay_asks_the_proxy_for_the_validated_address_and_refuses_the_rest() {
        let (port, seen, upstream) =
            recording_http_upstream("HTTP/1.1 200 Connection Established\r\n\r\n").await;
        let relay = start_relay(&format!("http://127.0.0.1:{port}"))
            .await
            .unwrap()
            .url;
        let token = token_of(&relay);

        // A public address is asked of the proxy as an address.
        let answer = connect_through(&relay, "93.184.216.34:443", &token).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.ends_with("tunnel-open"), "{answer}");
        assert!(
            seen.lock().unwrap()[0].starts_with("CONNECT 93.184.216.34:443 HTTP/1.1"),
            "{:?}",
            seen.lock().unwrap()
        );

        // Private, loopback and name-resolves-to-loopback targets, a wrong
        // port and a wrong login never reach the proxy.
        let before = seen.lock().unwrap().len();
        for authority in [
            "10.0.0.5:443",
            "127.0.0.1:443",
            "[::1]:443",
            "localhost:443",
        ] {
            let answer = connect_through(&relay, authority, &token).await;
            assert!(answer.starts_with("HTTP/1.1 403"), "{authority}: {answer}");
        }
        assert!(
            connect_through(&relay, "93.184.216.34:80", &token)
                .await
                .starts_with("HTTP/1.1 403")
        );
        assert!(
            connect_through(&relay, "93.184.216.34:443", "wrong")
                .await
                .starts_with("HTTP/1.1 407")
        );
        assert_eq!(seen.lock().unwrap().len(), before);
        upstream.abort();
    }

    #[tokio::test]
    async fn a_socks5_proxy_gets_an_address_not_a_name() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            s.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            s.write_all(&[5, 0]).await.unwrap();
            let mut request = [0u8; 10];
            s.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[..4], &[5, 1, 0, 1], "address type must be IPv4");
            assert_eq!(&request[4..8], &[93, 184, 216, 34]);
            assert_eq!(u16::from_be_bytes([request[8], request[9]]), 443);
            s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            s.write_all(b"tunnel-open").await.unwrap();
        });
        let relay = start_relay(&format!("socks5h://127.0.0.1:{port}"))
            .await
            .unwrap()
            .url;
        let answer = connect_through(&relay, "93.184.216.34:443", &token_of(&relay)).await;
        assert!(answer.ends_with("tunnel-open"), "{answer}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_proxy_login_reaches_an_http_and_a_socks5_proxy_through_the_relay() {
        // HTTP: the CONNECT carries Proxy-Authorization with the login.
        let (port, seen, upstream) =
            recording_http_upstream("HTTP/1.1 200 Connection Established\r\n\r\n").await;
        let relay = start_relay(&format!("http://ann:p%40ss%3Aword@127.0.0.1:{port}"))
            .await
            .unwrap()
            .url;
        let answer = connect_through(&relay, "93.184.216.34:443", &token_of(&relay)).await;
        assert!(answer.ends_with("tunnel-open"), "{answer}");
        let head = seen.lock().unwrap()[0].clone();
        use base64::Engine;
        let expected = base64::engine::general_purpose::STANDARD.encode("ann:p@ss:word");
        assert!(
            head.contains(&format!("Proxy-Authorization: Basic {expected}")),
            "{head}"
        );
        upstream.abort();

        // SOCKS5: the password method (RFC 1929) with the same login.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            s.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 2], "the password method is offered");
            s.write_all(&[5, 2]).await.unwrap();
            let mut auth = vec![0u8; 2 + 3 + 1 + 4];
            s.read_exact(&mut auth).await.unwrap();
            assert_eq!(auth, [&[1u8, 3][..], b"ann", &[4], b"s3-x"].concat());
            s.write_all(&[1, 0]).await.unwrap();
            let mut request = [0u8; 10];
            s.read_exact(&mut request).await.unwrap();
            s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            s.write_all(b"tunnel-open").await.unwrap();
        });
        let relay = start_relay(&format!("socks5h://ann:s3-x@127.0.0.1:{socks_port}"))
            .await
            .unwrap()
            .url;
        let answer = connect_through(&relay, "93.184.216.34:443", &token_of(&relay)).await;
        assert!(answer.ends_with("tunnel-open"), "{answer}");
        server.await.unwrap();

        // A SOCKS5 proxy that refuses the login gives a failed tunnel, not a hang.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let refusing_port = listener.local_addr().unwrap().port();
        let refusing = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            s.read_exact(&mut greeting).await.unwrap();
            s.write_all(&[5, 2]).await.unwrap();
            let mut auth = [0u8; 64];
            let _ = s.read(&mut auth).await;
            s.write_all(&[1, 1]).await.unwrap();
        });
        let relay = start_relay(&format!("socks5h://ann:wrong@127.0.0.1:{refusing_port}"))
            .await
            .unwrap()
            .url;
        let answer = connect_through(&relay, "93.184.216.34:443", &token_of(&relay)).await;
        assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
        refusing.await.unwrap();
    }

    #[test]
    fn the_login_goes_into_the_url_the_clients_take_and_never_into_the_setting() {
        let plain = "http://proxy.example:3128".to_owned();
        assert_eq!(login_url(plain.clone(), None), plain);
        let with = login_url(plain.clone(), Some(&("ann".into(), "p@ss:w/rd".into())));
        let parsed = url::Url::parse(&with).unwrap();
        assert_eq!(parsed.username(), "ann");
        assert_eq!(
            percent_encoding::percent_decode_str(parsed.password().unwrap())
                .decode_utf8()
                .unwrap(),
            "p@ss:w/rd"
        );
        // The typed setting itself still refuses a login in the URL.
        assert!(validate("http://ann:x@proxy.example:3128").is_err());
        // Bad logins are refused.
        assert!(validate_login("a:b", "x").is_err());
        assert!(validate_login("a\nb", "x").is_err());
        assert!(validate_login("ann", &"x".repeat(256)).is_err());
        assert!(validate_login("ann", "ok").is_ok());
    }

    #[tokio::test]
    async fn clients_built_with_the_setting_skip_loopback() {
        // Not through the relay: the plain setting. A recording proxy sees a
        // request for a made-up host but never one for the loopback server.
        let (proxy_port, seen) = crate::proxy_url::test_proxy::http_proxy("proxied").await;
        let client = apply_url(
            reqwest::Client::builder(),
            &format!("http://127.0.0.1:{proxy_port}"),
        )
        .unwrap()
        .build()
        .unwrap();
        let direct = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_port = direct.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = direct.accept().await.unwrap();
            let mut chunk = [0u8; 1024];
            let _ = s.read(&mut chunk).await;
            let _ = s
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect",
                )
                .await;
        });
        let body = client
            .get(format!("http://127.0.0.1:{direct_port}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "direct");
        let body = client
            .get("http://ai.example.test/v1")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "proxied");
        let heads = seen.lock().unwrap().clone();
        assert_eq!(heads.len(), 1);
        assert!(heads[0].starts_with("GET http://ai.example.test/v1"));
    }
}
