//! The listener: HTTP/1.1 on `127.0.0.1`, one POST to `/mcp` per message.

use super::{Grants, PORT_FILE, TOKEN_FILE};
use crate::Core;
use crate::error::{CoreError, Result};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MAX_HEADERS: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 16;
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A running server; dropping it stops it.
pub struct McpHandle {
    pub port: u16,
    port_file: std::path::PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for McpHandle {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.port_file);
    }
}

/// At most this many tool calls in a minute, over all agents.
const MOST_CALLS_A_MINUTE: usize = 120;

/// A sliding window of the last minute's calls.
#[derive(Default)]
struct Limiter(std::sync::Mutex<std::collections::VecDeque<std::time::Instant>>);

impl Limiter {
    fn allow(&self, now: std::time::Instant) -> bool {
        let mut calls = self.0.lock().unwrap_or_else(|e| e.into_inner());
        while calls
            .front()
            .is_some_and(|at| now.duration_since(*at) >= std::time::Duration::from_secs(60))
        {
            calls.pop_front();
        }
        if calls.len() >= MOST_CALLS_A_MINUTE {
            return false;
        }
        calls.push_back(now);
        true
    }
}

pub(super) fn token(data_dir: &Path) -> Result<String> {
    let path = data_dir.join(TOKEN_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        let text = text.trim();
        if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(text.to_owned());
        }
    }
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let fail = |error: std::io::Error| CoreError::Other(format!("access token: {error}"));
    std::fs::create_dir_all(data_dir).map_err(fail)?;
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(fail)?;
        file.write_all(token.as_bytes()).map_err(fail)?;
    }
    #[cfg(not(unix))]
    std::fs::write(&path, &token).map_err(fail)?;
    Ok(token)
}

pub(super) async fn start(core: Core, port: u16) -> Result<McpHandle> {
    // Fails early when the token cannot be kept; each request reads it again,
    // so a reset takes effect at once.
    token(&core.paths.data_dir)?;
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .map_err(|error| {
            CoreError::Other(format!(
                "The agent server cannot listen on port {port}: {error}"
            ))
        })?;
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    let port_file = core.paths.data_dir.join(PORT_FILE);
    std::fs::write(&port_file, port.to_string())
        .map_err(|error| CoreError::Other(format!("agent port: {error}")))?;
    let open = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let limiter = std::sync::Arc::new(Limiter::default());
    let task = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            if !peer.ip().is_loopback() {
                continue;
            }
            let Ok(permit) = open.clone().try_acquire_owned() else {
                continue;
            };
            let core = core.clone();
            let limiter = limiter.clone();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(60),
                    serve(stream, port, &core, &limiter),
                )
                .await;
                drop(permit);
            });
        }
    });
    Ok(McpHandle {
        port,
        port_file,
        task,
    })
}

struct Head {
    method: String,
    path: String,
    host: Option<String>,
    origin: Option<String>,
    authorization: Option<String>,
    length: usize,
}

fn parse_head(text: &str) -> Option<Head> {
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, path) = (first.next()?.to_owned(), first.next()?.to_owned());
    let mut head = Head {
        method,
        path,
        host: None,
        origin: None,
        authorization: None,
        length: 0,
    };
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let value = value.trim().to_owned();
        match name.to_ascii_lowercase().as_str() {
            "host" => head.host = Some(value),
            "origin" => head.origin = Some(value),
            "authorization" => head.authorization = Some(value),
            "content-length" => head.length = value.parse().ok()?,
            _ => {}
        }
    }
    Some(head)
}

fn local_host(host: &str, port: u16) -> bool {
    [format!("127.0.0.1:{port}"), format!("localhost:{port}")]
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

fn local_origin(origin: &str) -> bool {
    ["http://127.0.0.1", "http://localhost"]
        .iter()
        .any(|allowed| {
            origin == *allowed
                || origin.strip_prefix(allowed).is_some_and(|rest| {
                    rest.starts_with(':') && rest[1..].bytes().all(|b| b.is_ascii_digit())
                })
        })
}

/// Equal without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

async fn reply(stream: &mut TcpStream, status: &str, body: &str) {
    let text = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(text.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn serve(mut stream: TcpStream, port: u16, core: &Core, limiter: &Limiter) {
    let mut buffer = Vec::new();
    let end = loop {
        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if buffer.len() > MAX_HEADERS {
            return reply(&mut stream, "431 Request Header Fields Too Large", "{}").await;
        }
        let mut chunk = [0u8; 2048];
        match tokio::time::timeout(READ_TIMEOUT, stream.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => buffer.extend_from_slice(&chunk[..n]),
            _ => return,
        }
    };
    let Some(head) = std::str::from_utf8(&buffer[..end])
        .ok()
        .and_then(parse_head)
    else {
        return reply(&mut stream, "400 Bad Request", "{}").await;
    };
    // A web page in the user's browser must not get in: a name that is not
    // local, or an Origin from elsewhere, is refused before the token counts.
    if !head
        .host
        .as_deref()
        .is_some_and(|host| local_host(host, port))
        || head.origin.as_deref().is_some_and(|o| !local_origin(o))
    {
        return reply(&mut stream, "403 Forbidden", "{}").await;
    }
    let sent = head
        .authorization
        .as_deref()
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    let Ok(token) = token(&core.paths.data_dir) else {
        return reply(&mut stream, "500 Internal Server Error", "{}").await;
    };
    if !same(sent, &token) {
        return reply(&mut stream, "401 Unauthorized", "{}").await;
    }
    if head.path != "/mcp" {
        return reply(&mut stream, "404 Not Found", "{}").await;
    }
    if head.method != "POST" {
        return reply(&mut stream, "405 Method Not Allowed", "{}").await;
    }
    if head.length == 0 || head.length > MAX_BODY {
        return reply(&mut stream, "413 Content Too Large", "{}").await;
    }
    let mut body = buffer[end + 4..].to_vec();
    while body.len() < head.length {
        let mut chunk = [0u8; 4096];
        match tokio::time::timeout(READ_TIMEOUT, stream.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => body.extend_from_slice(&chunk[..n]),
            _ => return,
        }
    }
    body.truncate(head.length);
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        let answer =
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "not JSON"}});
        return reply(&mut stream, "400 Bad Request", &answer.to_string()).await;
    };
    if message.get("method").and_then(Value::as_str) == Some("tools/call")
        && !limiter.allow(std::time::Instant::now())
    {
        super::activity::record(&core.paths.data_dir, "(refused)", "", "too many calls");
        let answer = json!({"jsonrpc": "2.0", "id": message.get("id"),
            "error": {"code": -32000, "message": "Too many requests. Wait a minute and try again."}});
        return reply(&mut stream, "200 OK", &answer.to_string()).await;
    }
    // The grants are read for every message, so a change in Settings counts
    // at once.
    let grants = core
        .get_settings()
        .await
        .map(|settings| Grants(settings.mcp_grants))
        .unwrap_or_default();
    match super::handle(core, &grants, &message).await {
        Some(answer) => reply(&mut stream, "200 OK", &answer.to_string()).await,
        None => reply(&mut stream, "202 Accepted", "").await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_minute_allows_so_many_calls_and_then_the_window_slides() {
        let limiter = Limiter::default();
        let start = Instant::now();
        for _ in 0..MOST_CALLS_A_MINUTE {
            assert!(limiter.allow(start));
        }
        assert!(!limiter.allow(start + Duration::from_secs(30)));
        assert!(limiter.allow(start + Duration::from_secs(61)));
    }
}
