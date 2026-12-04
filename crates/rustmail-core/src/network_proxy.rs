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

/// Check the setting and return it in the form the HTTP clients take: empty
/// for none, otherwise `http://host:port` or `socks5h://host:port`.
pub fn validate(value: &str) -> Result<String> {
    crate::proxy_url::validate_proxy_setting(value, "The proxy")
}

/// Set the proxy from the saved setting (a bad value means none).
pub fn set(value: &str) {
    let proxy = validate(value).ok().filter(|url| !url.is_empty());
    if let Ok(mut slot) = NETWORK_PROXY.write() {
        *slot = proxy;
    }
}

/// The proxy URL, when one is set.
pub fn url() -> Option<String> {
    NETWORK_PROXY.read().ok().and_then(|slot| slot.clone())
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
        .no_proxy(reqwest::NoProxy::from_string("localhost,127.0.0.1,::1"));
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
        Ok(Self { socks, host, port })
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
        stream.write_all(&[5, 1, 0]).await?;
        let mut reply = [0u8; 2];
        stream.read_exact(&mut reply).await?;
        if reply != [5, 0] {
            return Err(refused("needs a login method this setting cannot give"));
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
        let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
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
