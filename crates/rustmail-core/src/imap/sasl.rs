//! SASL CRAM-MD5 (RFC 2195) and DIGEST-MD5 (RFC 2831) for IMAP `AUTHENTICATE`.
//!
//! MD5 is cryptographically weak. It is used here only because these two
//! mechanisms are defined in terms of it, for servers that offer nothing
//! better. They are never chosen automatically: the account's IMAP
//! authentication setting must name them. The password is never sent, but
//! neither mechanism protects the rest of the session, so use TLS.
//!
//! The challenges come from the server and are untrusted: they are bounded
//! and a malformed one makes the exchange fail instead of guessing.

use crate::pop3::md5::md5;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Longest server challenge accepted (the RFCs allow far less in practice).
const MAX_CHALLENGE: usize = 2048;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// HMAC-MD5 (RFC 2104).
pub(crate) fn hmac_md5(key: &[u8], message: &[u8]) -> [u8; 16] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..16].copy_from_slice(&md5(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner: Vec<u8> = block.iter().map(|b| b ^ 0x36).collect();
    inner.extend_from_slice(message);
    let mut outer: Vec<u8> = block.iter().map(|b| b ^ 0x5c).collect();
    outer.extend_from_slice(&md5(&inner));
    md5(&outer)
}

/// The CRAM-MD5 client response: `user SP hex(HMAC-MD5(password, challenge))`.
pub(crate) fn cram_md5_response(user: &str, password: &str, challenge: &[u8]) -> Vec<u8> {
    format!("{user} {}", hex(&hmac_md5(password.as_bytes(), challenge))).into_bytes()
}

/// CRAM-MD5: one challenge, one response.
pub(super) struct CramMd5Authenticator {
    pub user: String,
    pub password: String,
    pub failed: Arc<AtomicBool>,
}

impl async_imap::Authenticator for CramMd5Authenticator {
    type Response = Vec<u8>;
    fn process(&mut self, challenge: &[u8]) -> Self::Response {
        if challenge.is_empty() || challenge.len() > MAX_CHALLENGE {
            self.failed.store(true, Ordering::SeqCst);
            return Vec::new();
        }
        cram_md5_response(&self.user, &self.password, challenge)
    }
}

/// The directives of a DIGEST-MD5 server challenge that we use.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DigestChallenge {
    pub realm: String,
    pub nonce: String,
    pub utf8: bool,
    pub md5_sess: bool,
    pub qop_auth: bool,
}

/// Parse `key=value,key="quoted \"value\""` directives. Anything malformed is
/// an error; unknown directives are ignored.
pub(crate) fn parse_digest_challenge(challenge: &[u8]) -> Option<DigestChallenge> {
    if challenge.is_empty() || challenge.len() > MAX_CHALLENGE {
        return None;
    }
    let text = std::str::from_utf8(challenge).ok()?;
    let mut out = DigestChallenge {
        qop_auth: true, // no qop directive means "auth"
        ..Default::default()
    };
    let mut have_realm = false;
    let mut chars = text.chars().peekable();
    loop {
        while matches!(chars.peek(), Some(',') | Some(' ')) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' {
                break;
            }
            key.push(c);
            chars.next();
        }
        chars.next()?; // the '='
        let mut value = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => value.push(chars.next()?),
                    c => value.push(c),
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == ',' {
                    break;
                }
                value.push(c);
                chars.next();
            }
        }
        match key.trim().to_ascii_lowercase().as_str() {
            "realm" if !have_realm => {
                out.realm = value;
                have_realm = true;
            }
            "nonce" => out.nonce = value,
            "charset" => out.utf8 = value.eq_ignore_ascii_case("utf-8"),
            "algorithm" => out.md5_sess = value.eq_ignore_ascii_case("md5-sess"),
            "qop" => {
                out.qop_auth = value
                    .split(',')
                    .any(|q| q.trim().eq_ignore_ascii_case("auth"))
            }
            _ => {}
        }
    }
    (!out.nonce.is_empty()).then_some(out)
}

/// `response` (or, with `server == true`, the `rspauth`) value of RFC 2831
/// for qop=auth and no authorization identity.
#[allow(clippy::too_many_arguments)]
pub(crate) fn digest_value(
    user: &[u8],
    realm: &[u8],
    password: &[u8],
    nonce: &str,
    cnonce: &str,
    nc: &str,
    digest_uri: &str,
    server: bool,
) -> String {
    let mut a1_inner = Vec::new();
    a1_inner.extend_from_slice(user);
    a1_inner.push(b':');
    a1_inner.extend_from_slice(realm);
    a1_inner.push(b':');
    a1_inner.extend_from_slice(password);
    let mut a1 = md5(&a1_inner).to_vec();
    a1.extend_from_slice(format!(":{nonce}:{cnonce}").as_bytes());
    let a2 = if server {
        format!(":{digest_uri}")
    } else {
        format!("AUTHENTICATE:{digest_uri}")
    };
    let kd = format!(
        "{}:{nonce}:{nc}:{cnonce}:auth:{}",
        hex(&md5(&a1)),
        hex(&md5(a2.as_bytes()))
    );
    hex(&md5(kd.as_bytes()))
}

fn quote(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Encode text for the wire: UTF-8 when the server said `charset=utf-8`,
/// otherwise ISO 8859-1 (None when a character does not fit).
fn encode(text: &str, utf8: bool) -> Option<Vec<u8>> {
    if utf8 || text.is_ascii() {
        Some(text.as_bytes().to_vec())
    } else {
        text.chars()
            .map(|c| u8::try_from(u32::from(c)).ok())
            .collect()
    }
}

enum DigestState {
    Start,
    AwaitingRspauth { expected: String },
    Done,
}

/// DIGEST-MD5: the server challenge, our response, the server's `rspauth`
/// (which proves it knew the password) and an empty last response. `ok` is
/// set only when `rspauth` matched; the caller must check it.
pub(super) struct DigestMd5Authenticator {
    user: String,
    password: String,
    host: String,
    ok: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    state: DigestState,
}

impl DigestMd5Authenticator {
    pub fn new(
        user: String,
        password: String,
        host: String,
        ok: Arc<AtomicBool>,
        failed: Arc<AtomicBool>,
    ) -> Self {
        Self {
            user,
            password,
            host,
            ok,
            failed,
            state: DigestState::Start,
        }
    }

    fn respond(&mut self, challenge: &[u8], cnonce: &str) -> Vec<u8> {
        let Some(c) = parse_digest_challenge(challenge) else {
            return self.fail();
        };
        if !c.md5_sess || !c.qop_auth {
            return self.fail();
        }
        let (Some(user), Some(realm), Some(password)) = (
            encode(&self.user, c.utf8),
            encode(&c.realm, c.utf8),
            encode(&self.password, c.utf8),
        ) else {
            return self.fail();
        };
        let uri = format!("imap/{}", self.host);
        let nc = "00000001";
        let response = digest_value(&user, &realm, &password, &c.nonce, cnonce, nc, &uri, false);
        let expected = digest_value(&user, &realm, &password, &c.nonce, cnonce, nc, &uri, true);
        self.state = DigestState::AwaitingRspauth { expected };
        let mut out = format!(
            "username=\"{}\",realm=\"{}\",nonce=\"{}\",cnonce=\"{cnonce}\",nc={nc},qop=auth,digest-uri=\"{uri}\",response={response}",
            quote(&self.user),
            quote(&c.realm),
            quote(&c.nonce),
        );
        if c.utf8 {
            out.push_str(",charset=utf-8");
        }
        out.into_bytes()
    }

    fn fail(&mut self) -> Vec<u8> {
        self.failed.store(true, Ordering::SeqCst);
        self.state = DigestState::Done;
        Vec::new()
    }
}

impl async_imap::Authenticator for DigestMd5Authenticator {
    type Response = Vec<u8>;
    fn process(&mut self, challenge: &[u8]) -> Self::Response {
        match std::mem::replace(&mut self.state, DigestState::Done) {
            DigestState::Start => {
                let cnonce = hex(&rand::random::<[u8; 16]>());
                self.respond(challenge, &cnonce)
            }
            DigestState::AwaitingRspauth { expected } => {
                let got = std::str::from_utf8(challenge)
                    .ok()
                    .filter(|t| t.len() <= MAX_CHALLENGE)
                    .and_then(|t| t.trim().strip_prefix("rspauth="));
                match got {
                    Some(v) if ct_eq(v.as_bytes(), expected.as_bytes()) => {
                        self.ok.store(true, Ordering::SeqCst);
                    }
                    _ => self.failed.store(true, Ordering::SeqCst),
                }
                Vec::new()
            }
            DigestState::Done => Vec::new(),
        }
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CoreError;
    use crate::imap::{ImapCredentials, connect_with_settings};
    use crate::models::{ConnectionSecurity, ImapAuthMethod, MailConnectionSettings};
    use async_imap::Authenticator;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as B64;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[test]
    fn hmac_md5_matches_rfc_2202() {
        assert_eq!(
            hex(&hmac_md5(&[0x0b; 16], b"Hi There")),
            "9294727a3638bb1c13f48ef8158bfc9d"
        );
        assert_eq!(
            hex(&hmac_md5(b"Jefe", b"what do ya want for nothing?")),
            "750c783e6ab0b503eaa86e310a5db738"
        );
        // A key longer than the block size is hashed first.
        assert_eq!(
            hex(&hmac_md5(
                &[0xaa; 80],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "6b1ab7fe4bd7bf8f0b62e6ce61b9d0cd"
        );
    }

    #[test]
    fn cram_md5_matches_the_rfc_2195_example() {
        let r = cram_md5_response(
            "tim",
            "tanstaaftanstaaf",
            b"<1896.697170952@postoffice.reston.mci.net>",
        );
        assert_eq!(
            String::from_utf8(r).unwrap(),
            "tim b913a602c7eda7a495b4e6e7334d3890"
        );
    }

    #[test]
    fn digest_md5_matches_the_rfc_2831_example() {
        let args = |server| {
            digest_value(
                b"chris",
                b"elwood.innosoft.com",
                b"secret",
                "OA6MG9tEQGm2hh",
                "OA6MHXh6VqTrRk",
                "00000001",
                "imap/elwood.innosoft.com",
                server,
            )
        };
        assert_eq!(args(false), "d388dad90d4bbd760a152321f2143af7");
        assert_eq!(args(true), "ea40f60335c427b5527b84dbabcdfffd");
    }

    #[test]
    fn challenge_parsing_handles_quotes_and_rejects_junk() {
        let c = parse_digest_challenge(
            br#"realm="a\"b",nonce="OA6MG9tEQGm2hh",qop="auth,auth-int",charset=utf-8,algorithm=md5-sess"#,
        )
        .unwrap();
        assert_eq!(c.realm, "a\"b");
        assert_eq!(c.nonce, "OA6MG9tEQGm2hh");
        assert!(c.utf8 && c.md5_sess && c.qop_auth);
        assert!(parse_digest_challenge(b"realm=\"x\"").is_none(), "no nonce");
        assert!(parse_digest_challenge(b"nonce=\"unterminated").is_none());
        assert!(parse_digest_challenge(&vec![b'a'; MAX_CHALLENGE + 1]).is_none());
        let only_int =
            parse_digest_challenge(b"nonce=\"n\",qop=\"auth-int\",algorithm=md5-sess").unwrap();
        assert!(!only_int.qop_auth);
    }

    #[test]
    fn digest_response_has_the_documented_fields() {
        let mut auth = DigestMd5Authenticator::new(
            "chris".into(),
            "secret".into(),
            "elwood.innosoft.com".into(),
            Default::default(),
            Default::default(),
        );
        let out = auth.respond(
            b"realm=\"elwood.innosoft.com\",nonce=\"OA6MG9tEQGm2hh\",qop=\"auth\",algorithm=md5-sess,charset=utf-8",
            "OA6MHXh6VqTrRk",
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "username=\"chris\",realm=\"elwood.innosoft.com\",nonce=\"OA6MG9tEQGm2hh\",cnonce=\"OA6MHXh6VqTrRk\",nc=00000001,qop=auth,digest-uri=\"imap/elwood.innosoft.com\",response=d388dad90d4bbd760a152321f2143af7,charset=utf-8"
        );
        // A challenge without md5-sess is refused.
        let mut auth = DigestMd5Authenticator::new(
            "u".into(),
            "p".into(),
            "h".into(),
            Default::default(),
            Default::default(),
        );
        assert!(auth.process(b"nonce=\"n\"").is_empty());
        assert!(auth.failed.load(Ordering::SeqCst));
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Mech {
        Cram,
        Digest { good_rspauth: bool },
    }

    /// A one-connection fake IMAP server that runs `AUTHENTICATE` for the
    /// mechanism, checking the client's response against `password`.
    async fn serve(mech: Mech, password: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut r = BufReader::new(r);
            w.write_all(b"* OK ready\r\n").await.unwrap();
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut parts = line.split_whitespace();
                let tag = parts.next().unwrap_or("").to_string();
                let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
                match cmd.as_str() {
                    "AUTHENTICATE" => {
                        let ok = match mech {
                            Mech::Cram => {
                                let challenge = b"<1896.697170952@postoffice.reston.mci.net>";
                                w.write_all(format!("+ {}\r\n", B64.encode(challenge)).as_bytes())
                                    .await
                                    .unwrap();
                                line.clear();
                                r.read_line(&mut line).await.unwrap();
                                let got =
                                    String::from_utf8(B64.decode(line.trim()).unwrap()).unwrap();
                                got == String::from_utf8(cram_md5_response(
                                    "tim", password, challenge,
                                ))
                                .unwrap()
                            }
                            Mech::Digest { good_rspauth } => {
                                let c = "realm=\"mail.test\",nonce=\"OA6MG9tEQGm2hh\",qop=\"auth\",charset=utf-8,algorithm=md5-sess";
                                w.write_all(format!("+ {}\r\n", B64.encode(c)).as_bytes())
                                    .await
                                    .unwrap();
                                line.clear();
                                r.read_line(&mut line).await.unwrap();
                                let got =
                                    String::from_utf8(B64.decode(line.trim()).unwrap()).unwrap();
                                let field = |k: &str| {
                                    got.split(',')
                                        .find_map(|p| p.strip_prefix(&format!("{k}=")))
                                        .map(|v| v.trim_matches('"').to_string())
                                        .unwrap_or_default()
                                };
                                let cnonce = field("cnonce");
                                let uri = field("digest-uri");
                                let value = |server| {
                                    digest_value(
                                        b"tim",
                                        b"mail.test",
                                        password.as_bytes(),
                                        "OA6MG9tEQGm2hh",
                                        &cnonce,
                                        "00000001",
                                        &uri,
                                        server,
                                    )
                                };
                                let ok =
                                    uri == "imap/127.0.0.1" && field("response") == value(false);
                                if ok {
                                    let mut rspauth = value(true);
                                    if !good_rspauth {
                                        rspauth = "0".repeat(rspauth.len());
                                    }
                                    w.write_all(
                                        format!(
                                            "+ {}\r\n",
                                            B64.encode(format!("rspauth={rspauth}"))
                                        )
                                        .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                                    line.clear();
                                    r.read_line(&mut line).await.unwrap();
                                }
                                ok
                            }
                        };
                        let reply = if ok {
                            format!("{tag} OK authenticated\r\n")
                        } else {
                            format!("{tag} NO authentication failed\r\n")
                        };
                        w.write_all(reply.as_bytes()).await.unwrap();
                    }
                    "CAPABILITY" => {
                        w.write_all(
                            format!("* CAPABILITY IMAP4rev1\r\n{tag} OK done\r\n").as_bytes(),
                        )
                        .await
                        .unwrap();
                    }
                    _ => {
                        w.write_all(format!("{tag} OK\r\n").as_bytes())
                            .await
                            .unwrap();
                    }
                }
            }
        });
        port
    }

    async fn run(
        mech: Mech,
        method: ImapAuthMethod,
        password: &str,
        server_password: &'static str,
    ) -> Result<(), CoreError> {
        let port = serve(mech, server_password).await;
        let settings = MailConnectionSettings {
            imap_security: ConnectionSecurity::None,
            imap_auth: method,
            ..Default::default()
        };
        connect_with_settings(
            "127.0.0.1",
            port,
            ImapCredentials::Password {
                user: "tim".into(),
                password: password.into(),
            },
            &settings,
        )
        .await
        .map(|_| ())
    }

    #[tokio::test]
    async fn cram_md5_signs_in_and_a_wrong_password_is_an_auth_error() {
        run(
            Mech::Cram,
            ImapAuthMethod::CramMd5,
            "tanstaaftanstaaf",
            "tanstaaftanstaaf",
        )
        .await
        .unwrap();
        let e = run(
            Mech::Cram,
            ImapAuthMethod::CramMd5,
            "wrong",
            "tanstaaftanstaaf",
        )
        .await
        .unwrap_err();
        assert!(matches!(e, CoreError::Auth(_)), "{e:?}");
    }

    #[tokio::test]
    async fn digest_md5_signs_in_and_checks_the_server_proof() {
        let good = Mech::Digest { good_rspauth: true };
        run(good, ImapAuthMethod::DigestMd5, "secret", "secret")
            .await
            .unwrap();
        let e = run(good, ImapAuthMethod::DigestMd5, "wrong", "secret")
            .await
            .unwrap_err();
        assert!(matches!(e, CoreError::Auth(_)), "{e:?}");
        // The server accepts, but its rspauth is wrong: it did not prove the password.
        let bad = Mech::Digest {
            good_rspauth: false,
        };
        let e = run(bad, ImapAuthMethod::DigestMd5, "secret", "secret")
            .await
            .unwrap_err();
        assert!(
            matches!(&e, CoreError::Auth(m) if m.contains("did not prove")),
            "{e:?}"
        );
    }
}
