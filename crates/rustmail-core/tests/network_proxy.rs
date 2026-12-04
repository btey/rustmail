//! One-click unsubscribe and the profile proxy: the name is never given to the
//! proxy, only an address the local checks accepted. One test, because the
//! proxy setting is process-wide.

use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn recording_upstream() -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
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
                // A tunnel that is not TLS: the client's handshake fails.
                let _ = stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nnot tls")
                    .await;
            });
        }
    });
    (port, seen)
}

#[tokio::test]
async fn unsubscribe_reaches_the_proxy_only_as_a_vetted_address() {
    let (port, seen) = recording_upstream().await;
    rustmail_core::network_proxy::set(&format!("http://127.0.0.1:{port}"));

    // A public address literal: the proxy is asked for that address.
    let result = rustmail_core::unsubscribe::post_one_click("https://93.184.216.34/u?t=1").await;
    assert!(result.is_err(), "the fake tunnel is not TLS");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(
            seen[0].starts_with("CONNECT 93.184.216.34:443 HTTP/1.1"),
            "{seen:?}"
        );
    }

    // A private address is refused before any proxy is contacted.
    let result = rustmail_core::unsubscribe::post_one_click("https://10.1.2.3/u").await;
    assert!(result.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);

    // A name that resolves to loopback is refused by the local check too.
    let result = rustmail_core::unsubscribe::post_one_click("https://localhost/u").await;
    assert!(result.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);

    rustmail_core::network_proxy::set("");
}
