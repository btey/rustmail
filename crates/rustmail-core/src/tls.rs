//! The TLS crypto provider every connection uses.
//!
//! Rustmail speaks TLS through rustls. Its `ring` backend has no post-quantum
//! key exchange; the `aws-lc-rs` backend has the hybrid group
//! `X25519MLKEM768` (X25519 plus ML-KEM-768, FIPS 203), which protects a
//! recorded session from being opened later by a quantum computer
//! ("harvest now, decrypt later"). This module builds one provider with that
//! group offered first, followed by the classical groups, and installs it as
//! the process default. reqwest (every HTTPS client), lettre (SMTP) and our own
//! IMAP, POP3, NNTP and ManageSieve connections all take the process default,
//! so they negotiate the hybrid group with any server that offers it and
//! quietly fall back to X25519 or P-256 with one that does not.
//!
//! What this does not cover: server certificates and signatures are still
//! classical (RSA or ECDSA, TLS 1.3 only for the protocols that allow it), as
//! no public CA issues post-quantum certificates yet.
//!
//! `RUSTMAIL_TLS_NO_POST_QUANTUM=1`, or the switch in Settings > Preferences
//! (a marker file, read at the next start), offers only the classical groups.
//! It exists for a server or a middlebox that drops the larger ClientHello a
//! post-quantum key share makes.

use rustls::crypto::{CryptoProvider, SupportedKxGroup, aws_lc_rs};
use std::sync::{Arc, OnceLock};

/// The file whose presence turns the post-quantum group off for the next
/// start (Settings > Preferences). It is a file, not a setting in the
/// database, because the provider is installed before the database opens.
const OFF_MARKER: &str = "tls-no-post-quantum";

fn marker_dir() -> Option<std::path::PathBuf> {
    dirs::data_dir().map(|dir| dir.join("rustmail"))
}

/// The choice for the next start: the environment variable or the marker file
/// switch the group off.
fn wanted_from(env: Option<&str>, marker_exists: bool) -> bool {
    env != Some("1") && !marker_exists
}

fn post_quantum_wanted() -> bool {
    post_quantum_preferred()
}

/// Whether the next start will offer the post-quantum group first.
pub fn post_quantum_preferred() -> bool {
    let marker = marker_dir().is_some_and(|dir| dir.join(OFF_MARKER).exists());
    wanted_from(
        std::env::var("RUSTMAIL_TLS_NO_POST_QUANTUM")
            .ok()
            .as_deref(),
        marker,
    )
}

/// Whether this run offers the post-quantum group first (what is in use now).
pub fn post_quantum_active() -> bool {
    provider()
        .kx_groups
        .first()
        .is_some_and(|group| format!("{:?}", group.name()) == "X25519MLKEM768")
}

/// Remembers the choice for the next start: no marker means on.
pub fn set_post_quantum_preferred(on: bool) -> std::io::Result<()> {
    let dir = marker_dir().ok_or_else(|| std::io::Error::other("no data folder"))?;
    set_marker(&dir, on)
}

fn set_marker(dir: &std::path::Path, on: bool) -> std::io::Result<()> {
    let marker = dir.join(OFF_MARKER);
    if on {
        match std::fs::remove_file(&marker) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    } else {
        std::fs::create_dir_all(dir)?;
        std::fs::write(&marker, b"off\n")
    }
}

/// The key exchange groups in the order they are offered.
fn kx_groups(post_quantum: bool) -> Vec<&'static dyn SupportedKxGroup> {
    let mut groups: Vec<&'static dyn SupportedKxGroup> = Vec::new();
    if post_quantum {
        groups.push(aws_lc_rs::kx_group::X25519MLKEM768);
    }
    groups.extend_from_slice(&[
        aws_lc_rs::kx_group::X25519,
        aws_lc_rs::kx_group::SECP256R1,
        aws_lc_rs::kx_group::SECP384R1,
    ]);
    groups
}

fn build(post_quantum: bool) -> CryptoProvider {
    CryptoProvider {
        kx_groups: kx_groups(post_quantum),
        ..aws_lc_rs::default_provider()
    }
}

/// The provider for connections this crate builds itself.
pub fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(build(post_quantum_wanted()))))
}

/// Make [`provider`] the process default, so libraries that ask rustls for
/// "the" provider (reqwest, lettre) get it too. Safe to call many times; it
/// must run before the first TLS client is built.
pub fn install_default() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // Fails when something installed a provider first; the first one wins.
        let _ = CryptoProvider::install_default((*provider()).clone());
    });
}

/// Names of the key exchange groups offered, in order (for diagnostics).
pub fn offered_groups() -> Vec<String> {
    provider()
        .kx_groups
        .iter()
        .map(|group| format!("{:?}", group.name()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_and_the_variable_switch_the_group_off_and_back_on() {
        assert!(wanted_from(None, false));
        assert!(!wanted_from(Some("1"), false));
        assert!(!wanted_from(None, true));
        assert!(wanted_from(Some("0"), false));
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("rustmail");
        set_marker(&folder, true).unwrap();
        assert!(!folder.join(OFF_MARKER).exists());
        set_marker(&folder, false).unwrap();
        assert!(folder.join(OFF_MARKER).exists());
        set_marker(&folder, false).unwrap();
        set_marker(&folder, true).unwrap();
        assert!(!folder.join(OFF_MARKER).exists());
    }

    #[test]
    fn the_hybrid_group_comes_first_unless_it_is_switched_off() {
        let with = kx_groups(true);
        assert_eq!(format!("{:?}", with[0].name()), "X25519MLKEM768");
        assert!(with.len() > 1, "classical groups stay as the fallback");
        let without = kx_groups(false);
        assert!(
            without
                .iter()
                .all(|g| format!("{:?}", g.name()) != "X25519MLKEM768")
        );
        assert_eq!(without.len(), with.len() - 1);
    }

    /// Accepts any certificate: this test is about the key exchange, not about
    /// who the server is.
    #[derive(Debug)]
    struct AcceptAny(Arc<CryptoProvider>);

    impl rustls::client::danger::ServerCertVerifier for AcceptAny {
        fn verify_server_cert(
            &self,
            _end_entity: &rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[rustls::pki_types::CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp_response: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    /// Both ends use these providers: the handshake must settle on the hybrid
    /// group, and a classical-only server must still be reachable.
    #[tokio::test]
    async fn a_handshake_with_a_server_that_offers_it_uses_the_hybrid_group() {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_rustls::{TlsAcceptor, TlsConnector};

        const CERT: &str = include_str!("../tests/fixtures/tls/server.pem");
        const KEY: &str = include_str!("../tests/fixtures/tls/server-key.pem");

        async fn negotiated(server_groups: Vec<&'static dyn SupportedKxGroup>) -> String {
            let server_provider = Arc::new(CryptoProvider {
                kx_groups: server_groups,
                ..aws_lc_rs::default_provider()
            });
            let server_config = rustls::ServerConfig::builder_with_provider(server_provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap()],
                    PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap(),
                )
                .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let acceptor = TlsAcceptor::from(Arc::new(server_config));
            tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    let _ = tls.write_all(b"hi").await;
                    let _ = tls.shutdown().await;
                }
            });
            let client_config = rustls::ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAny(provider())))
                .with_no_client_auth();
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let mut tls = TlsConnector::from(Arc::new(client_config))
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await
                .unwrap();
            let mut buffer = [0u8; 2];
            let _ = tls.read_exact(&mut buffer).await;
            let (_, connection) = tls.get_ref();
            format!(
                "{:?}",
                connection.negotiated_key_exchange_group().unwrap().name()
            )
        }

        // A server with the hybrid group (the aws-lc-rs defaults include it).
        assert_eq!(negotiated(kx_groups(true)).await, "X25519MLKEM768");
        // A server without it still connects, over a classical group.
        let classical = negotiated(kx_groups(false)).await;
        assert!(
            classical == "X25519" || classical == "secp256r1",
            "{classical}"
        );
    }

    #[test]
    fn the_process_default_is_the_post_quantum_provider() {
        install_default();
        let default = CryptoProvider::get_default().expect("a provider is installed");
        // reqwest, lettre and the JMAP websocket ask rustls for this one.
        assert_eq!(
            format!("{:?}", default.kx_groups[0].name()),
            "X25519MLKEM768"
        );
        assert_eq!(
            offered_groups().first().map(String::as_str),
            Some("X25519MLKEM768")
        );
    }

    /// The connector the IMAP, POP3, NNTP and ManageSieve clients use.
    #[tokio::test]
    async fn the_mail_connector_negotiates_the_hybrid_group() {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
        use tokio::io::AsyncWriteExt;
        use tokio_rustls::TlsAcceptor;

        const CERT: &str = include_str!("../tests/fixtures/tls/server.pem");
        const KEY: &str = include_str!("../tests/fixtures/tls/server-key.pem");

        let server_config =
            rustls::ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap()],
                    PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap(),
                )
                .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            if let Ok(mut tls) = acceptor.accept(tcp).await {
                let _ = tls.shutdown().await;
            }
        });
        let settings = crate::models::MailConnectionSettings {
            accept_invalid_certs: true,
            ..Default::default()
        };
        let connector = crate::imap::account_tls_connector(&settings).unwrap();
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let (_, connection) = tls.get_ref();
        assert_eq!(
            format!(
                "{:?}",
                connection.negotiated_key_exchange_group().unwrap().name()
            ),
            "X25519MLKEM768"
        );
    }

    /// Servers that know nothing of post-quantum key exchange must keep
    /// working through the real mail connector: an older `ring` based server,
    /// a TLS 1.2 only server, and one that only has P-256.
    #[tokio::test]
    async fn servers_without_post_quantum_support_still_connect() {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
        use tokio::io::AsyncWriteExt;
        use tokio_rustls::TlsAcceptor;

        const CERT: &str = include_str!("../tests/fixtures/tls/server.pem");
        const KEY: &str = include_str!("../tests/fixtures/tls/server-key.pem");

        async fn connect_to(config: rustls::ServerConfig) -> (String, String) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let acceptor = TlsAcceptor::from(Arc::new(config));
            tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    let _ = tls.shutdown().await;
                }
            });
            let settings = crate::models::MailConnectionSettings {
                accept_invalid_certs: true,
                ..Default::default()
            };
            let connector = crate::imap::account_tls_connector(&settings).unwrap();
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let tls = connector
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await
                .expect("the handshake with a classical server must succeed");
            let (_, connection) = tls.get_ref();
            (
                format!("{:?}", connection.protocol_version().unwrap()),
                format!(
                    "{:?}",
                    connection.negotiated_key_exchange_group().unwrap().name()
                ),
            )
        }

        fn identity() -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
            (
                vec![CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap()],
                PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap(),
            )
        }

        // An older server built on the `ring` backend (no ML-KEM at all).
        let (chain, key) = identity();
        let ring_server = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
        let (version, group) = connect_to(ring_server).await;
        assert_eq!(version, "TLSv1_3");
        assert!(!group.contains("MLKEM"), "{group}");

        // A server that only speaks TLS 1.2.
        let (chain, key) = identity();
        let tls12_server =
            rustls::ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS12])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(chain, key)
                .unwrap();
        let (version, group) = connect_to(tls12_server).await;
        assert_eq!(version, "TLSv1_2");
        assert!(!group.contains("MLKEM"), "{group}");

        // A server whose only key exchange group is P-256.
        let (chain, key) = identity();
        let p256_server = rustls::ServerConfig::builder_with_provider(Arc::new(CryptoProvider {
            kx_groups: vec![aws_lc_rs::kx_group::SECP256R1],
            ..aws_lc_rs::default_provider()
        }))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
        let (_, group) = connect_to(p256_server).await;
        assert_eq!(group, "secp256r1");
    }

    /// HTTPS goes through reqwest, which takes the process default provider:
    /// an older `ring` server and a post-quantum capable one must both answer.
    #[tokio::test]
    async fn https_requests_work_against_old_and_new_servers() {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_rustls::TlsAcceptor;

        const CERT: &str = include_str!("../tests/fixtures/tls/server.pem");
        const KEY: &str = include_str!("../tests/fixtures/tls/server-key.pem");

        async fn get(provider: CryptoProvider) -> String {
            let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap()],
                    PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap(),
                )
                .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let acceptor = TlsAcceptor::from(Arc::new(config));
            tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    let mut request = [0u8; 1024];
                    let _ = tls.read(&mut request).await;
                    let _ = tls
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                        )
                        .await;
                    let _ = tls.shutdown().await;
                }
            });
            install_default();
            // The certificate is not the point here, the handshake is.
            let client = reqwest::Client::builder()
                .danger_accept_invalid_certs(true)
                .build()
                .unwrap();
            client
                .get(format!("https://localhost:{port}/"))
                .send()
                .await
                .expect("the HTTPS request must succeed")
                .text()
                .await
                .unwrap()
        }

        assert_eq!(get(rustls::crypto::ring::default_provider()).await, "ok");
        assert_eq!(get(aws_lc_rs::default_provider()).await, "ok");
    }
}
