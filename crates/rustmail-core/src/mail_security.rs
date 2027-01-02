//! OpenPGP/MIME via the installed GnuPG 2.x engine, and S/MIME via its `gpgsm`
//! (see `smime`). Private keys and passphrases stay with gpg-agent; account
//! settings contain only public fingerprints.
use crate::{
    Core,
    db::{Db, repo},
    error::{CoreError, Result},
    models::Address,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, process::Stdio, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod keys;
mod smime;
pub mod split_gpg;

/// Most descriptors GnuPG needs; far more than it uses.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const GNUPG_OPEN_FILES: u64 = 1024;

/// Lowers the child's open-file limit before `gpg`/`gpgsm` start.
///
/// When they have to start `gpg-agent`, libgpg-error closes every descriptor
/// up to the limit one by one. A shell with a limit of a million (the macOS
/// and many Linux defaults) made that take seconds per start, and minutes
/// when several ran at once, so the operation hit its timeout although
/// nothing was wrong. The agent is started from the child, so it inherits
/// the lower limit too.
pub(crate) fn limit_open_files(cmd: &mut tokio::process::Command) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        // SAFETY: the closure only calls getrlimit/setrlimit, which are
        // async-signal-safe and allocate nothing.
        unsafe {
            cmd.pre_exec(|| {
                let mut limit = getrlimit(Resource::Nofile);
                if limit.current.is_none_or(|n| n > GNUPG_OPEN_FILES) {
                    limit.current = Some(GNUPG_OPEN_FILES);
                    let _ = setrlimit(
                        Resource::Nofile,
                        Rlimit {
                            current: limit.current,
                            maximum: limit.maximum,
                        },
                    );
                }
                Ok(())
            });
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = cmd;
}
/// One line on standard input: a line break would end the passphrase early.
fn check_passphrase(passphrase: &str) -> Result<()> {
    if passphrase.len() > 1024 || passphrase.contains(['\n', '\r', '\0']) {
        return Err(error(
            "The passphrase must be one line of at most 1024 bytes",
        ));
    }
    Ok(())
}

/// GnuPG reports `GPG_ERR_BAD_PASSPHRASE` (11) in the low bits of its code.
fn wrong_passphrase(status: &str) -> bool {
    status.lines().any(|line| {
        line.starts_with("[GNUPG:] BAD_PASSPHRASE")
            || line.starts_with("[GNUPG:] ERROR ")
                && line
                    .rsplit(' ')
                    .next()
                    .and_then(|code| code.parse::<u32>().ok())
                    .is_some_and(|code| code & 0xffff == 11)
    })
}

/// The last reason GnuPG gives is the key server's; an earlier WKD one may
/// differ.
fn keyserver_failure(diagnostics: &str) -> &'static str {
    let not_found = diagnostics
        .lines()
        .rev()
        .find(|line| line.starts_with("gpg: "))
        .is_some_and(|line| line.ends_with(": No data"));
    if not_found {
        "No key was found. The owner may not have published it, or the key server does not list that address"
    } else {
        "The key server request failed. Check the server address and your network connection"
    }
}

fn terminal_pinentry_failed(status: &str) -> bool {
    status.lines().any(|line| {
        line.strip_prefix("[GNUPG:] PINENTRY_LAUNCHED ")
            .and_then(|rest| rest.split(' ').nth(1))
            .is_some_and(|kind| matches!(kind, "curses" | "tty"))
    })
}

pub use keys::{
    DEFAULT_KEYSERVER, GpgInfo, KeyAlgorithm, KeyCreationOptions, KeyCreationOutcome, KeyIdentity,
    KeyKind, KeyRow, KeyUsage, Lifetime, OwnerTrust, SubKey, key_identity, keyserver,
    merge_listings, parse_listing, parse_version, user_id,
};
pub use smime::Smime;

const MAX_CRYPTO_BYTES: usize = 100 * 1024 * 1024;
const MAX_STATUS_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MailSecurity {
    pub signing_fingerprint: String,
    pub sign_by_default: bool,
    pub require_encryption: bool,
    /// Send PGP inline (armored text in a plain-text body) instead of PGP/MIME.
    pub inline: bool,
    /// Use S/MIME certificates (`gpgsm`) instead of OpenPGP keys. The
    /// fingerprints below are then certificate SHA-1 fingerprints.
    pub smime: bool,
    /// When replying to a signed message, sign the reply.
    pub sign_replies: bool,
    /// When replying to an encrypted message, encrypt the reply.
    pub encrypt_replies: bool,
    /// Decrypt and verify OpenPGP mail when it is opened, but only when GnuPG
    /// needs no passphrase prompt (a key without passphrase, or one the agent
    /// has cached). Off by default; the result stays in memory.
    pub auto_decrypt: bool,
    /// Send the signing key's public half in an `Autocrypt` header, so others
    /// can encrypt to this account. Off by default.
    pub autocrypt: bool,
    /// Explicitly verified email -> full primary fingerprint bindings.
    pub recipient_keys: BTreeMap<String, String>,
}
impl MailSecurity {
    pub fn enabled(&self) -> bool {
        self.sign_by_default || self.require_encryption
    }
    /// The policy for a reply to a message that was `signed` and/or
    /// `encrypted`: the account defaults, raised by the reply rules.
    pub fn for_reply(&self, signed: bool, encrypted: bool) -> MailSecurity {
        let mut policy = self.clone();
        if self.encrypt_replies && encrypted {
            policy.require_encryption = true;
        }
        if self.sign_replies && (signed || encrypted) {
            policy.sign_by_default = true;
        }
        policy
    }
    pub fn validate(&mut self) -> Result<()> {
        let needs_key = self.enabled()
            || self.sign_replies
            || self.encrypt_replies
            || (self.autocrypt && !self.smime);
        self.signing_fingerprint = fingerprint(&self.signing_fingerprint, !needs_key)?;
        if self.recipient_keys.len() > 500 {
            return Err(error("Too many recipient keys"));
        }
        let mut keys = BTreeMap::new();
        for (email, key) in &self.recipient_keys {
            let email = email.trim().to_lowercase();
            if email.parse::<lettre::Address>().is_err() {
                return Err(error("Invalid recipient email address"));
            }
            if keys.insert(email, fingerprint(key, false)?).is_some() {
                return Err(error("Duplicate recipient address"));
            }
        }
        self.recipient_keys = keys;
        Ok(())
    }
}
fn error(message: &str) -> CoreError {
    CoreError::Other(format!("OpenPGP: {message}"))
}
fn fingerprint(value: &str, allow_empty: bool) -> Result<String> {
    let value: String = value.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if (allow_empty && value.is_empty())
        || (matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        Ok(value.to_ascii_uppercase())
    } else {
        Err(error("Use the full 40- or 64-digit key fingerprint"))
    }
}

#[derive(Clone, Default)]
pub struct Gpg {
    // Test engines use isolated keyrings. Production uses the user's GnuPG home.
    home: Option<PathBuf>,
    /// Never let GnuPG open a pinentry dialog: an operation that needs a
    /// passphrase fails instead. Used by the automatic decrypt on open.
    no_prompt: bool,
    /// Typed in Rustmail for key management; `None` leaves it to pinentry.
    passphrase: Option<std::sync::Arc<zeroize::Zeroizing<String>>>,
}
impl Gpg {
    /// The same engine, but key operations take this passphrase over standard
    /// input instead of opening pinentry.
    pub fn with_passphrase(&self, passphrase: zeroize::Zeroizing<String>) -> Gpg {
        Gpg {
            passphrase: Some(std::sync::Arc::new(passphrase)),
            ..self.clone()
        }
    }
    /// GnuPG with its keys in `home` instead of the default folder (a Split
    /// GPG backend may keep them elsewhere).
    pub fn with_home(home: PathBuf) -> Self {
        Self {
            home: Some(home),
            ..Self::default()
        }
    }

    /// The same engine, but a passphrase prompt is an error, not a dialog.
    pub fn without_prompts(&self) -> Gpg {
        Gpg {
            no_prompt: true,
            ..self.clone()
        }
    }
    async fn run(&self, args: &[String], input: Option<&[u8]>) -> Result<(Vec<u8>, String)> {
        self.run_to(args, input, None).await
    }

    async fn run_to(
        &self,
        args: &[String],
        input: Option<&[u8]>,
        output: Option<std::fs::File>,
    ) -> Result<(Vec<u8>, String)> {
        if input.is_some_and(|data| data.len() > MAX_CRYPTO_BYTES) {
            return Err(error("Message exceeds the 100 MiB OpenPGP limit"));
        }
        let status_file = tempfile::NamedTempFile::new()?;
        let mut cmd = tokio::process::Command::new("gpg");
        limit_open_files(&mut cmd);
        #[cfg(unix)]
        if output.is_some() {
            // SAFETY: only async-signal-safe resource-limit calls run after fork.
            unsafe {
                cmd.pre_exec(|| {
                    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
                    let limit = getrlimit(Resource::Fsize);
                    setrlimit(
                        Resource::Fsize,
                        Rlimit {
                            current: Some(
                                limit
                                    .current
                                    .unwrap_or(u64::MAX)
                                    .min(MAX_CRYPTO_BYTES as u64),
                            ),
                            maximum: limit.maximum,
                        },
                    )?;
                    Ok(())
                });
            }
        }
        cmd.args([
            "--no-options",
            "--batch",
            "--yes",
            "--no-auto-key-retrieve",
            "--auto-key-locate",
            "clear",
            "--status-file",
        ]);
        cmd.arg(status_file.path());
        if self.no_prompt {
            cmd.args(["--pinentry-mode", "error"]);
        }
        if let Some(home) = &self.home {
            cmd.arg("--homedir").arg(home);
        }
        let network = args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "--locate-keys" | "--recv-keys" | "--refresh-keys" | "--send-keys"
            )
        });
        if network {
            // Their failure reasons are only in the message text.
            cmd.env_remove("LC_ALL")
                .env_remove("LANGUAGE")
                .env("LC_MESSAGES", "C");
        }
        let capture = output.is_none();
        let mut args = args.to_vec();
        let mut secret_input = None;
        if let Some(passphrase) = &self.passphrase
            && let Some(at) = args
                .windows(2)
                .position(|w| w[0] == "--pinentry-mode" && w[1] == "ask")
        {
            check_passphrase(passphrase)?;
            args[at + 1] = "loopback".into();
            args.splice(at + 2..at + 2, ["--passphrase-fd".into(), "0".into()]);
            // GnuPG reads the first line as the passphrase; commands follow.
            let rest = input.unwrap_or_default();
            let mut bytes =
                zeroize::Zeroizing::new(Vec::with_capacity(passphrase.len() + 1 + rest.len()));
            bytes.extend_from_slice(passphrase.as_bytes());
            bytes.push(b'\n');
            bytes.extend_from_slice(rest);
            secret_input = Some(bytes);
        }
        let input = secret_input.as_ref().map(|s| s.as_slice()).or(input);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(match output {
                Some(file) => Stdio::from(file),
                None => Stdio::piped(),
            })
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|_| error("Install GnuPG 2.x and make gpg available on PATH"))?;
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take().unwrap();
        let task = async {
            let write = async {
                if let Some(input) = input {
                    stdin.write_all(input).await?;
                }
                drop(stdin);
                Ok::<_, std::io::Error>(())
            };
            let read = async {
                let mut data = Vec::new();
                if let Some(stdout) = stdout {
                    stdout
                        .take((MAX_CRYPTO_BYTES + 1) as u64)
                        .read_to_end(&mut data)
                        .await?;
                } else if capture {
                    return Err(std::io::Error::other("GnuPG output pipe is unavailable"));
                }
                Ok::<_, std::io::Error>(data)
            };
            let status = async {
                let mut data = Vec::new();
                stderr.take(1024 * 1024).read_to_end(&mut data).await?;
                Ok::<_, std::io::Error>(data)
            };
            let (_, data, diagnostics) = tokio::try_join!(write, read, status)?;
            if data.len() > MAX_CRYPTO_BYTES {
                return Err(error("OpenPGP output exceeds the size limit"));
            }
            let exit = child.wait().await?;
            let mut status_bytes = Vec::new();
            tokio::fs::File::open(status_file.path())
                .await?
                .take((MAX_STATUS_BYTES + 1) as u64)
                .read_to_end(&mut status_bytes)
                .await?;
            if status_bytes.len() > MAX_STATUS_BYTES {
                return Err(error("GnuPG status exceeds the size limit"));
            }
            let status = String::from_utf8_lossy(&status_bytes).into_owned();
            // Expired/revoked signatures can accompany a successful GnuPG
            // exit. Never downgrade a failed signature to unsigned plaintext.
            if invalid_signature(&status) {
                return Err(error(
                    "The digital signature is invalid, expired, or revoked",
                ));
            }
            let partial_recipient_success = exit.code() == Some(2)
                && args == ["--decrypt"]
                && partial_recipient_decryption(&status);
            if !exit.success() && !partial_recipient_success {
                // Do not expose arbitrary GPG diagnostics (UIDs, filenames, user data).
                return Err(error(if network {
                    keyserver_failure(&String::from_utf8_lossy(&diagnostics))
                } else if wrong_passphrase(&status) {
                    "Wrong passphrase for the private key"
                } else if terminal_pinentry_failed(&status) {
                    "GnuPG could not ask for the passphrase: its pinentry needs a terminal. Set a graphical pinentry-program in gpg-agent.conf"
                } else if status.contains("NO_SECKEY") {
                    "The private key is unavailable"
                } else if status.contains("NO_PUBKEY") {
                    "The sender's public key is unavailable"
                } else if status.contains("MISSING_PASSPHRASE") {
                    "Unlock the private key using GnuPG's pinentry"
                } else {
                    "GnuPG could not complete the operation. Check key validity and unlock the private key using pinentry"
                }));
            }
            Ok((data, status))
        };
        // Through Split GPG every signature and decryption waits for the
        // person to approve it in the backend qube, so allow longer.
        let management = args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "--quick-generate-key"
                    | "--quick-add-key"
                    | "--quick-set-expire"
                    | "--quick-add-uid"
                    | "--quick-revoke-uid"
                    | "--quick-set-primary-uid"
                    | "--change-passphrase"
                    | "--gen-revoke"
                    | "--export-secret-keys"
            )
        });
        let wait = if management {
            600
        } else if split_gpg::role() == split_gpg::Role::Client {
            300
        } else {
            120
        };
        tokio::time::timeout(Duration::from_secs(wait), task)
            .await
            .map_err(|_| error(if management {
                "GnuPG timed out. Refresh the key list before retrying; changes already made may still be present"
            } else {
                "GnuPG timed out; no message was sent"
            }))?
    }

    /// GnuPG chooses its supported default key algorithms. Its pinentry asks
    /// for the new passphrase; no secret enters our process or settings.
    pub async fn generate_key(&self, email: &str) -> Result<String> {
        if email.parse::<lettre::Address>().is_err() || email.starts_with('-') {
            return Err(error("Choose a valid account email address"));
        }
        let (_, status) = self
            .run(
                &[
                    "--pinentry-mode".into(),
                    "ask".into(),
                    "--quick-generate-key".into(),
                    email.to_owned(),
                    "default".into(),
                    "default".into(),
                    "2y".into(),
                ],
                None,
            )
            .await?;
        let key = status
            .lines()
            .find_map(|s| s.strip_prefix("[GNUPG:] KEY_CREATED "))
            .and_then(|s| s.split_whitespace().nth(1))
            .ok_or_else(|| error("GnuPG did not confirm key creation"))?;
        fingerprint(key, false)
    }

    pub async fn list_keys(&self, secret: bool) -> Result<String> {
        let (data, _) = self
            .run(
                &[
                    "--with-colons".into(),
                    "--fixed-list-mode".into(),
                    "--with-subkey-fingerprint".into(),
                    if secret {
                        "--list-secret-keys"
                    } else {
                        "--list-keys"
                    }
                    .into(),
                ],
                None,
            )
            .await?;
        Ok(String::from_utf8_lossy(&data).into_owned())
    }

    /// The listing of the keys in `data`, without importing them.
    pub(crate) async fn show_keys(&self, data: &[u8]) -> Result<String> {
        let (listing, _) = self
            .run(&["--show-keys".into(), "--with-colons".into()], Some(data))
            .await?;
        Ok(String::from_utf8_lossy(&listing).into_owned())
    }

    pub async fn import_key(&self, data: &[u8]) -> Result<()> {
        if data.len() > 1024 * 1024 {
            return Err(error("Key files must be smaller than 1 MiB"));
        }
        self.run(&["--import".into()], Some(data)).await?;
        Ok(())
    }

    pub async fn export_public_key(&self, key: &str) -> Result<Vec<u8>> {
        let key = fingerprint(key, false)?;
        let (data, _) = self
            .run(&["--armor".into(), "--export".into(), key], None)
            .await?;
        if data.is_empty() {
            return Err(error("Public key not found"));
        }
        Ok(data)
    }

    /// Validate exact primary fingerprints, non-expired/revoked keys, UID email
    /// binding, and usable signing/encryption capability. GPG chooses subkeys.
    async fn check_key(
        &self,
        key: &str,
        email: &str,
        secret: bool,
        capability: char,
    ) -> Result<()> {
        let key = fingerprint(key, false)?;
        let (data, _) = self
            .run(
                &[
                    "--with-colons".into(),
                    "--fixed-list-mode".into(),
                    if secret {
                        "--list-secret-keys"
                    } else {
                        "--list-keys"
                    }
                    .into(),
                    key.clone(),
                ],
                None,
            )
            .await?;
        let listing = String::from_utf8_lossy(&data);
        validate_listing(&listing, &key, email, capability)
    }

    pub async fn preflight(
        &self,
        policy: &MailSecurity,
        sender: &str,
        recipients: &[Address],
    ) -> Result<()> {
        if policy.smime {
            return Smime {
                home: self.home.clone(),
            }
            .preflight(policy, sender, recipients)
            .await;
        }
        let mut checked = policy.clone();
        checked.validate()?;
        if !checked.enabled() {
            return Ok(());
        }
        if checked.sign_by_default {
            self.check_key(&checked.signing_fingerprint, sender, true, 'S')
                .await?;
        }
        if checked.require_encryption {
            self.check_key(&checked.signing_fingerprint, sender, true, 'E')
                .await?;
            for recipient in recipients {
                if recipient.email.eq_ignore_ascii_case(sender) {
                    continue;
                }
                let key = checked
                    .recipient_keys
                    .get(&recipient.email.to_lowercase())
                    .ok_or_else(|| {
                        error(&format!(
                            "Verify a public key for {} before sending. Encryption is required",
                            recipient.email
                        ))
                    })?;
                self.check_key(key, &recipient.email, false, 'E').await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn protect(
        &self,
        raw: &[u8],
        policy: &MailSecurity,
        sender: &str,
        recipients: &[Address],
    ) -> Result<Vec<u8>> {
        if !policy.enabled() {
            return Ok(raw.to_vec());
        }
        if policy.smime {
            return Smime {
                home: self.home.clone(),
            }
            .protect(raw, policy, sender, recipients)
            .await;
        }
        let mut normalized = policy.clone();
        normalized.validate()?;
        let policy = &normalized;
        self.preflight(policy, sender, recipients).await?;
        let (headers, mut entity) = split_entity(raw)?;
        if policy.inline {
            return self.protect_inline(headers, raw, policy, recipients).await;
        }
        if policy.sign_by_default {
            let (signature, status) = self
                .run(
                    &[
                        "--armor".into(),
                        "--digest-algo".into(),
                        "SHA256".into(),
                        "--local-user".into(),
                        policy.signing_fingerprint.clone(),
                        "--detach-sign".into(),
                    ],
                    Some(&entity),
                )
                .await?;
            if !status.contains("[GNUPG:] SIG_CREATED ") {
                return Err(error("GnuPG did not confirm the signature"));
            }
            entity = multipart("signed", "application/pgp-signature", Some("pgp-sha256"), &entity,
                &format!("Content-Type: application/pgp-signature; name=\"signature.asc\"\r\nContent-Disposition: attachment; filename=\"signature.asc\"\r\n\r\n{}", String::from_utf8_lossy(&signature)).into_bytes());
        }
        if policy.require_encryption {
            let mut args = encrypt_args(policy, recipients);
            args.push("--encrypt".into());
            let (ciphertext, status) = self.run(&args, Some(&entity)).await?;
            if !status.contains("[GNUPG:] END_ENCRYPTION") {
                return Err(error("GnuPG did not confirm encryption"));
            }
            entity = multipart("encrypted", "application/pgp-encrypted", None,
                b"Content-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n",
                &format!("Content-Type: application/octet-stream; name=\"encrypted.asc\"\r\nContent-Disposition: inline; filename=\"encrypted.asc\"\r\n\r\n{}", String::from_utf8_lossy(&ciphertext)).into_bytes());
        }
        Ok([headers, entity].concat())
    }
}

fn encrypt_args(policy: &MailSecurity, recipients: &[Address]) -> Vec<String> {
    // Trust is explicit in our email/fingerprint bindings, never inferred
    // from a matching UID. Hidden recipients prevent Bcc key-id leaks.
    let mut args = vec![
        "--armor".into(),
        "--trust-model".into(),
        "always".into(),
        "--throw-keyids".into(),
        "--recipient".into(),
        policy.signing_fingerprint.clone(),
    ];
    for recipient in recipients {
        if let Some(key) = policy.recipient_keys.get(&recipient.email.to_lowercase()) {
            args.extend(["--recipient".into(), key.clone()]);
        }
    }
    args
}

/// Most attachments an inline PGP message protects one by one.
const MAX_INLINE_ATTACHMENTS: usize = 100;

fn file_label(name: Option<&str>) -> String {
    let cleaned: String = name
        .unwrap_or("attachment")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '/' | '\\' | ';'))
        .take(120)
        .collect();
    if cleaned.trim().is_empty() {
        "attachment".into()
    } else {
        cleaned
    }
}

fn base64_lines(data: &[u8]) -> String {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 38);
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push_str("\r\n");
    }
    out
}

/// The plain text an inline PGP message carries and whether it had to be made
/// from HTML (a message with only an HTML body).
fn inline_text(parsed: &mail_parser::Message<'_>) -> Option<(String, bool)> {
    use mail_parser::PartType;
    let first = *parsed.text_body.first()?;
    let part = parsed.parts.get(first as usize)?;
    match &part.body {
        PartType::Html(html) => Some((
            mail_parser::decoders::html::html_to_text(html.as_ref()),
            true,
        )),
        // A flowed body is signed with its paragraphs whole, not cut at 72.
        _ => Some((crate::mime::first_body_text(parsed)?, false)),
    }
}

/// What inline PGP changes about a message, in words for the status line.
/// `html` and `text` are the draft's bodies; empty list = nothing to say.
pub fn inline_notices(
    text: Option<&str>,
    html: Option<&str>,
    attachments: usize,
    encrypt: bool,
) -> Vec<String> {
    let mut notes = Vec::new();
    let has_html = html.is_some_and(|h| !h.trim().is_empty());
    let has_text = text.is_some_and(|t| !t.trim().is_empty());
    if has_html && !has_text {
        notes.push(
            "Inline PGP sends this message as plain text made from its HTML; the formatting is dropped."
                .to_owned(),
        );
    } else if has_html {
        notes.push(
            "Inline PGP sends the plain-text version only; the HTML formatting is dropped."
                .to_owned(),
        );
    }
    if attachments > 0 {
        notes.push(if encrypt {
            format!("Inline PGP encrypts {attachments} attachment(s) one by one; they are sent as .pgp files.")
        } else {
            format!("Inline PGP signs {attachments} attachment(s) one by one; each is sent with a .sig file.")
        });
    }
    notes
}

impl Gpg {
    /// Inline PGP: the armored block is the plain-text body. An HTML-only
    /// body is turned into text first. Attachments follow the usual inline
    /// convention: each is encrypted on its own and sent as `<name>.pgp`
    /// (sign only: sent as it is with a detached `<name>.sig`), so none is
    /// ever sent unprotected. The HTML formatting is always dropped.
    async fn protect_inline(
        &self,
        headers: Vec<u8>,
        raw: &[u8],
        policy: &MailSecurity,
        recipients: &[Address],
    ) -> Result<Vec<u8>> {
        use mail_parser::MimeHeaders;
        let parsed = mail_parser::MessageParser::default()
            .parse(raw)
            .ok_or_else(|| error("Malformed message"))?;
        let (text, _) =
            inline_text(&parsed).ok_or_else(|| error("Inline PGP needs a message body"))?;
        let attachments: Vec<_> = parsed.attachments().collect();
        if attachments.len() > MAX_INLINE_ATTACHMENTS {
            return Err(error("Too many attachments for inline PGP"));
        }
        let mut body = text.replace("\r\n", "\n").replace('\n', "\r\n");
        if !body.ends_with("\r\n") {
            body.push_str("\r\n");
        }
        let out = self
            .inline_seal(body.as_bytes(), policy, recipients, false)
            .await?;
        let mut message = headers;
        if attachments.is_empty() {
            message.extend(
                b"Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n",
            );
            message.extend(quoted_printable(&out));
            return Ok(message);
        }
        let boundary = format!("rustmail-{:032x}", rand::random::<u128>());
        message.extend(
            format!("Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n")
                .into_bytes(),
        );
        message.extend(quoted_printable(&out));
        let mut parts = Vec::new();
        for attachment in attachments {
            let name = file_label(attachment.attachment_name());
            let data = attachment.contents();
            if policy.require_encryption {
                let sealed = self.inline_seal(data, policy, recipients, true).await?;
                parts.push((
                    format!("{name}.pgp"),
                    "application/octet-stream".to_owned(),
                    sealed,
                ));
            } else {
                let kind = attachment
                    .content_type()
                    .map(|ct| {
                        format!(
                            "{}/{}",
                            ct.ctype().to_ascii_lowercase(),
                            ct.subtype().unwrap_or("octet-stream").to_ascii_lowercase()
                        )
                    })
                    .filter(|k| !k.contains(['\r', '\n', ';', '"', ' ']))
                    .unwrap_or_else(|| "application/octet-stream".to_owned());
                let signature = self.inline_detached(data, policy).await?;
                parts.push((name.clone(), kind, data.to_vec()));
                parts.push((
                    format!("{name}.sig"),
                    "application/pgp-signature".to_owned(),
                    signature,
                ));
            }
        }
        for (name, kind, data) in parts {
            message.extend(
                format!("\r\n--{boundary}\r\nContent-Type: {kind}; name=\"{name}\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"{name}\"\r\n\r\n{}", base64_lines(&data))
                    .into_bytes(),
            );
        }
        message.extend(format!("\r\n--{boundary}--\r\n").into_bytes());
        Ok(message)
    }

    /// Clearsign, or encrypt (and sign) one body or attachment. `binary`
    /// leaves out the ASCII armor, for attachments.
    async fn inline_seal(
        &self,
        data: &[u8],
        policy: &MailSecurity,
        recipients: &[Address],
        binary: bool,
    ) -> Result<Vec<u8>> {
        let sign = policy.sign_by_default;
        let mut args: Vec<String> = Vec::new();
        if policy.require_encryption {
            args.extend(encrypt_args(policy, recipients));
            if binary {
                args.retain(|a| a != "--armor");
            }
            args.push("--encrypt".into());
            if sign {
                args.push("--sign".into());
            }
        } else {
            args.push("--armor".into());
            args.push("--clearsign".into());
        }
        if sign {
            args.extend([
                "--digest-algo".into(),
                "SHA256".into(),
                "--local-user".into(),
                policy.signing_fingerprint.clone(),
            ]);
        }
        let (out, status) = self.run(&args, Some(data)).await?;
        if sign && !status.contains("[GNUPG:] SIG_CREATED ") {
            return Err(error("GnuPG did not confirm the signature"));
        }
        if policy.require_encryption && !status.contains("[GNUPG:] END_ENCRYPTION") {
            return Err(error("GnuPG did not confirm encryption"));
        }
        Ok(out)
    }

    /// A detached binary signature of an attachment that is sent as it is.
    async fn inline_detached(&self, data: &[u8], policy: &MailSecurity) -> Result<Vec<u8>> {
        let args = [
            "--detach-sign",
            "--digest-algo",
            "SHA256",
            "--local-user",
            policy.signing_fingerprint.as_str(),
        ]
        .map(str::to_owned);
        let (out, status) = self.run(&args, Some(data)).await?;
        if !status.contains("[GNUPG:] SIG_CREATED ") {
            return Err(error("GnuPG did not confirm the signature"));
        }
        Ok(out)
    }
}

impl Gpg {
    /// Decrypt one attached file: its bytes and what to say about it.
    async fn open_attached(&self, data: &[u8]) -> Result<(Vec<u8>, String)> {
        let (plain, status) = self.run(&["--decrypt".into()], Some(data)).await?;
        if !authenticated_decryption(&status) {
            return Err(error("the integrity of the file could not be verified"));
        }
        let note = match valid_signature(&status) {
            Some(fpr) => format!("Decrypted; valid signature from {fpr}."),
            None => "Decrypted; no verified signature.".to_owned(),
        };
        Ok((plain, note))
    }

    /// Check a detached signature over `data`.
    async fn check_detached(&self, data: &[u8], signature: &[u8]) -> Result<String> {
        let file = tempfile::NamedTempFile::new()?;
        tokio::fs::write(file.path(), signature).await?;
        let args = [
            "--verify".into(),
            file.path().to_string_lossy().into_owned(),
            "-".into(),
        ];
        let (_, status) = self.run(&args, Some(data)).await?;
        valid_signature(&status)
            .map(|fpr| format!("Valid signature from {fpr}."))
            .ok_or_else(|| error("The digital signature could not be verified"))
    }

    /// Open every attached file that is encrypted or signed on its own. A file
    /// that fails is listed with the reason and the others are still opened.
    pub(crate) async fn open_attachment_files(
        &self,
        files: &[(String, Vec<u8>)],
    ) -> Vec<OpenedAttachment> {
        let names: Vec<String> = files.iter().map(|(name, _)| name.clone()).collect();
        let mut opened = Vec::new();
        let mut total = 0usize;
        for (at, kind) in sealed_files(&names) {
            let (name, data) = &files[at];
            let (name, data, note) = match kind {
                SealedFile::Encrypted => {
                    let stem = &name[..name.len() - 4];
                    let stem = file_label(Some(stem).filter(|s| !s.is_empty()));
                    match self.open_attached(data).await {
                        Ok((plain, note)) if total + plain.len() <= MAX_CRYPTO_BYTES => {
                            total += plain.len();
                            (stem, plain, note)
                        }
                        Ok(_) => (
                            stem,
                            Vec::new(),
                            "Not opened: too large together.".to_owned(),
                        ),
                        Err(e) => (name.clone(), Vec::new(), format!("Not opened: {e}")),
                    }
                }
                SealedFile::Signature(file) => {
                    let (signed, bytes) = &files[file];
                    let note = match self.check_detached(bytes, data).await {
                        Ok(note) => note,
                        Err(e) => format!("Warning: {e}"),
                    };
                    (signed.clone(), Vec::new(), note)
                }
            };
            opened.push(OpenedAttachment { name, data, note });
        }
        opened
    }
}

/// RFC 2045 quoted-printable for CRLF text; armor stays readable.
fn quoted_printable(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 8);
    for line in data.split_inclusive(|&b| b == b'\n') {
        let (text, eol) = match line
            .strip_suffix(b"\r\n")
            .or_else(|| line.strip_suffix(b"\n"))
        {
            Some(text) => (text, true),
            None => (line, false),
        };
        let mut column = 0;
        for (i, &b) in text.iter().enumerate() {
            let trailing_space = matches!(b, b' ' | b'\t') && i + 1 == text.len();
            let token = if b == b'=' || b > 126 || (b < 32 && b != b'\t') || trailing_space {
                format!("={b:02X}").into_bytes()
            } else {
                vec![b]
            };
            if column + token.len() > 75 {
                out.extend(b"=\r\n");
                column = 0;
            }
            column += token.len();
            out.extend(token);
        }
        if eol {
            out.extend(b"\r\n");
        }
    }
    out
}

/// What the top level of a received message says about its protection, without
/// decrypting or verifying anything: `(signed, encrypted)`.
pub fn classify_protection(raw: &[u8]) -> (bool, bool) {
    use mail_parser::MimeHeaders;
    let head = &raw[..raw.len().min(4 * 1024 * 1024)];
    let Some(parsed) = mail_parser::MessageParser::default().parse(head) else {
        return (false, false);
    };
    let Some(root) = parsed.parts.first() else {
        return (false, false);
    };
    if let Some(ct) = root.content_type() {
        let kind = format!(
            "{}/{}",
            ct.ctype().to_ascii_lowercase(),
            ct.subtype().unwrap_or_default().to_ascii_lowercase()
        );
        match kind.as_str() {
            "multipart/encrypted" => return (false, true),
            "multipart/signed" => return (true, false),
            "application/pkcs7-mime" | "application/x-pkcs7-mime" => {
                // An opaque signed-data blob is a signature; anything else is sealed.
                let signed = ct
                    .attribute("smime-type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("signed-data"));
                return (signed, !signed);
            }
            _ => {}
        }
    }
    let body = parsed
        .body_text(0)
        .map(|t| t.into_owned())
        .unwrap_or_default();
    let body = body.trim_start();
    (
        body.starts_with("-----BEGIN PGP SIGNED MESSAGE-----"),
        body.starts_with("-----BEGIN PGP MESSAGE-----"),
    )
}

/// Most armored blocks of one message body that are read.
const MAX_INLINE_BLOCKS: usize = 16;
/// Largest armored block that is handed to GnuPG.
const MAX_INLINE_BLOCK_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockKind {
    Sealed,
    Signed,
    PublicKey,
}

#[derive(Clone, Copy, Debug)]
struct InlineBlock {
    start: usize,
    end: usize,
    kind: BlockKind,
}

/// Every armored OpenPGP block of a plain-text body (`\n` line ends), in
/// order, at most `MAX_INLINE_BLOCKS`; the flag says there were more. A block
/// counts only when its marker starts a line and its end marker follows.
fn inline_blocks(text: &str) -> (Vec<InlineBlock>, bool) {
    const KINDS: [(&str, &str, BlockKind); 3] = [
        (
            "-----BEGIN PGP MESSAGE-----",
            "-----END PGP MESSAGE-----",
            BlockKind::Sealed,
        ),
        (
            "-----BEGIN PGP SIGNED MESSAGE-----",
            "-----END PGP SIGNATURE-----",
            BlockKind::Signed,
        ),
        (
            "-----BEGIN PGP PUBLIC KEY BLOCK-----",
            "-----END PGP PUBLIC KEY BLOCK-----",
            BlockKind::PublicKey,
        ),
    ];
    let mut blocks = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let next = KINDS
            .iter()
            .filter_map(|&(begin, end, kind)| {
                let mut from = pos;
                loop {
                    let at = from + text[from..].find(begin)?;
                    if at == 0 || text.as_bytes()[at - 1] == b'\n' {
                        return Some((at, end, kind));
                    }
                    from = at + begin.len();
                }
            })
            .min_by_key(|(at, _, _)| *at);
        let Some((at, end_marker, kind)) = next else {
            break;
        };
        let Some(found) = text[at..].find(end_marker) else {
            // An unterminated block is plain text; look behind its marker.
            pos = at + 5;
            continue;
        };
        let end = at + found + end_marker.len();
        if blocks.len() == MAX_INLINE_BLOCKS {
            return (blocks, true);
        }
        blocks.push(InlineBlock {
            start: at,
            end,
            kind,
        });
        pos = end;
    }
    (blocks, false)
}

/// The result of reading every armored block of a body.
struct InlineOutcome {
    text: String,
    encrypted: bool,
    signature: Option<String>,
    notes: Vec<String>,
}

impl Gpg {
    /// Decrypt or verify one armored block: (text, sealed, signer).
    async fn open_inline_block(&self, block: &[u8]) -> Result<(Vec<u8>, bool, Option<String>)> {
        if block.len() > MAX_INLINE_BLOCK_BYTES {
            return Err(error("An armored block exceeds the size limit"));
        }
        let (data, status) = self.run(&["--decrypt".into()], Some(block)).await?;
        let sealed = block.starts_with(b"-----BEGIN PGP MESSAGE-----");
        if sealed && !authenticated_decryption(&status) {
            return Err(error(
                "Message integrity could not be verified; legacy unauthenticated encryption is not accepted",
            ));
        }
        let signature = valid_signature(&status);
        if !sealed && signature.is_none() {
            return Err(error("The digital signature could not be verified"));
        }
        Ok((data, sealed, signature))
    }

    /// Read every block of a body. With exactly one block an error is the
    /// error of the message; with several, a block that cannot be opened stays
    /// as armored text with a note, and the others are still shown. A block is
    /// never shown as read unless GnuPG verified it.
    async fn open_inline_blocks(
        &self,
        text: &str,
        blocks: &[InlineBlock],
        more: bool,
    ) -> Result<InlineOutcome> {
        let strict = blocks.len() == 1;
        let mut out = String::new();
        let mut cursor = 0;
        let mut encrypted = false;
        let mut signature: Option<String> = None;
        let mut notes = Vec::new();
        let mut opened = 0;
        let mut first_error = None;
        for (index, block) in blocks.iter().enumerate() {
            let n = index + 1;
            out.push_str(&text[cursor..block.start]);
            cursor = block.end;
            let armored = &text[block.start..block.end];
            if block.kind == BlockKind::PublicKey {
                let mut bytes = armored.as_bytes().to_vec();
                bytes.push(b'\n');
                let shown = match self
                    .run(
                        &["--show-keys".into(), "--with-colons".into()],
                        Some(&bytes),
                    )
                    .await
                {
                    Ok((listing, _)) => String::from_utf8_lossy(&listing)
                        .lines()
                        .find_map(|l| l.strip_prefix("fpr:"))
                        .and_then(|l| l.split(':').nth(9))
                        .map(|fpr| format!("Block {n}: public key {fpr} (not imported)."))
                        .unwrap_or_else(|| format!("Block {n}: public key block (unreadable).")),
                    Err(_) => format!("Block {n}: public key block (unreadable)."),
                };
                notes.push(shown);
                out.push_str(armored);
                continue;
            }
            let mut bytes = armored.as_bytes().to_vec();
            bytes.push(b'\n');
            match self.open_inline_block(&bytes).await {
                Ok((data, sealed, signer)) => {
                    opened += 1;
                    out.push_str(&String::from_utf8_lossy(&data));
                    encrypted |= sealed;
                    let mut note = format!(
                        "Block {n}: {}",
                        if sealed {
                            "decrypted; integrity verified"
                        } else {
                            "signed text"
                        }
                    );
                    if let Some(fpr) = &signer {
                        note.push_str(&format!("; valid signature from {fpr}"));
                    }
                    note.push('.');
                    notes.push(note);
                    if signature.is_none() {
                        signature = signer;
                    }
                }
                Err(e) if strict => return Err(e),
                Err(e) => {
                    notes.push(format!("Block {n}: not opened ({e})."));
                    first_error.get_or_insert(e);
                    out.push_str(armored);
                }
            }
        }
        out.push_str(&text[cursor..]);
        if opened == 0 {
            return Err(first_error.unwrap_or_else(|| error("No supported OpenPGP content found")));
        }
        if more {
            notes.push(format!(
                "Only the first {MAX_INLINE_BLOCKS} armored blocks were read."
            ));
        }
        Ok(InlineOutcome {
            text: out,
            encrypted,
            signature,
            notes,
        })
    }
}

/// Whether the plain text of a message holds an armored block that can be
/// decrypted or verified (a public key alone does not count).
pub fn has_inline_openpgp(text: &str) -> bool {
    inline_blocks(&text.replace("\r\n", "\n"))
        .0
        .iter()
        .any(|b| b.kind != BlockKind::PublicKey)
}

fn validate_listing(listing: &str, key: &str, email: &str, capability: char) -> Result<()> {
    let mut primary = false;
    let mut exact = false;
    let mut valid = false;
    let mut uid = false;
    for line in listing.lines() {
        let fields: Vec<_> = line.split(':').collect();
        if fields.len() < 10 {
            continue;
        }
        match fields[0] {
            "pub" | "sec" => {
                primary = true;
                valid = !matches!(fields[1], "r" | "e" | "d" | "i")
                    && fields
                        .get(11)
                        .is_some_and(|value| value.contains(capability) && !value.contains('D'))
                    && fields[6].parse::<i64>().map_or(true, |expiry| {
                        expiry == 0 || expiry > chrono::Utc::now().timestamp()
                    });
            }
            "sub" | "ssb" => primary = false,
            "fpr" if primary => {
                exact = fields[9] == key;
                primary = false;
            }
            "uid" if !matches!(fields[1], "r" | "e" | "i") => {
                let value = decode_colon(fields[9]);
                if value.contains(['\r', '\n', '\0']) {
                    continue;
                }
                let parsed = mail_parser::MessageParser::default()
                    .parse(&format!("From: {value}\r\n\r\n").into_bytes())
                    .and_then(|m| {
                        m.from()
                            .and_then(|a| a.first())
                            .and_then(|a| a.address())
                            .map(str::to_owned)
                    });
                uid |= parsed.is_some_and(|address| address.eq_ignore_ascii_case(email));
            }
            _ => {}
        }
    }
    if exact && valid && uid {
        Ok(())
    } else {
        Err(error(
            "Key must be valid, match the email address, and support the requested operation",
        ))
    }
}

pub fn decode_colon(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut result = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"\\x")
            && i + 3 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 2..i + 4])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            result.push(byte);
            i += 4;
            continue;
        }
        result.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&result).into_owned()
}

/// Split transport headers from the complete canonical MIME entity.
fn split_entity(raw: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let at = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| error("Malformed MIME headers"))?;
    let header = std::str::from_utf8(&raw[..at]).map_err(|_| error("Invalid MIME headers"))?;
    let mut outer = String::new();
    let mut content = String::new();
    let mut is_content = false;
    for line in header.split("\r\n") {
        if !line.starts_with([' ', '\t']) {
            is_content = line.to_ascii_lowercase().starts_with("content-");
        }
        let target = if is_content { &mut content } else { &mut outer };
        target.push_str(line);
        target.push_str("\r\n");
    }
    content.push_str("\r\n");
    let entity = [content.as_bytes(), &raw[at + 4..]].concat();
    Ok((outer.into_bytes(), entity))
}
fn multipart(
    kind: &str,
    protocol: &str,
    micalg: Option<&str>,
    first: &[u8],
    second: &[u8],
) -> Vec<u8> {
    let boundary = format!("rustmail-{:032x}", rand::random::<u128>());
    let alg = micalg
        .map(|s| format!("; micalg=\"{s}\""))
        .unwrap_or_default();
    let mut out = format!("Content-Type: multipart/{kind}; protocol=\"{protocol}\"{alg}; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\n").into_bytes();
    out.extend(first);
    out.extend(format!("\r\n--{boundary}\r\n").as_bytes());
    out.extend(second);
    out.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

/// What applies to the message being sent: the policy kept with its queued
/// send (the account's settings with the composer's choice over them), else the
/// account's settings. Also the account's address.
pub(crate) async fn send_policy(
    db: &Db,
    account_id: i64,
    draft_id: i64,
) -> Result<(MailSecurity, String)> {
    db.read(move |conn| {
        let config = repo::accounts::get_config(conn, account_id)?.ok_or_else(|| error("Account not found"))?;
        use rusqlite::OptionalExtension;
        let payload: Option<String> = conn.query_row("SELECT payload FROM pending_actions WHERE message_id=?1 AND kind='send' AND state IN ('pending','inflight') ORDER BY id DESC LIMIT 1", [draft_id], |r| r.get(0)).optional()?;
        let policy = if let Some(payload) = payload {
            let payload: serde_json::Value = serde_json::from_str(&payload)?;
            match payload.get("mailSecurity") { Some(value) => serde_json::from_value(value.clone())?, None => config.settings.security }
        } else { config.settings.security };
        Ok((policy, config.email))
    }).await
}

/// Every transport calls this immediately before uploading MIME. Queue-time
/// policy survives setting changes and application restarts without downgrade.
pub async fn protect_draft(
    db: &Db,
    account_id: i64,
    draft_id: i64,
    raw: Vec<u8>,
    recipients: Vec<Address>,
) -> Result<Vec<u8>> {
    let (policy, sender) = send_policy(db, account_id, draft_id).await?;
    let gpg = Gpg::default();
    let raw = if policy.enabled() {
        gpg.protect(&raw, &policy, &sender, &recipients).await?
    } else {
        raw
    };
    Ok(gpg.add_autocrypt(raw, &policy, &sender).await)
}

/// Largest key put into an `Autocrypt` header.
const MAX_SENT_AUTOCRYPT_KEY: usize = 64 * 1024;

impl Gpg {
    /// Put the `Autocrypt` header in front of `raw` when the account asks for
    /// it and the message is from the account's own address. A key that cannot
    /// be exported leaves the message as it was: this header is not protection.
    async fn add_autocrypt(&self, raw: Vec<u8>, policy: &MailSecurity, sender: &str) -> Vec<u8> {
        use base64::Engine;
        if !policy.autocrypt || policy.smime || policy.signing_fingerprint.is_empty() {
            return raw;
        }
        let from_sender = mail_parser::MessageParser::default()
            .parse_headers(&raw)
            .and_then(|message| {
                message
                    .from()
                    .and_then(|from| from.first())
                    .and_then(|from| from.address())
                    .map(|address| address.eq_ignore_ascii_case(sender))
            })
            .unwrap_or(false);
        if !from_sender || sender.contains(['\r', '\n', ';', ' ']) {
            return raw;
        }
        let args = [
            "--export-options",
            "export-minimal",
            "--export",
            policy.signing_fingerprint.as_str(),
        ]
        .map(str::to_owned);
        let Ok((key, _)) = self.run(&args, None).await else {
            return raw;
        };
        if key.is_empty() || key.len() > MAX_SENT_AUTOCRYPT_KEY {
            return raw;
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(key);
        let mut header = format!("Autocrypt: addr={sender}; keydata=");
        for chunk in encoded.as_bytes().chunks(72) {
            header.push_str("\r\n ");
            header.push_str(&String::from_utf8_lossy(chunk));
        }
        header.push_str("\r\n");
        [header.into_bytes(), raw].concat()
    }
}

impl Core {
    pub async fn set_mail_security(&self, account_id: i64, mut policy: MailSecurity) -> Result<()> {
        policy.validate()?;
        let config = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| error("Account not found"))?;
        Gpg::default()
            .preflight(&policy, &config.email, &[])
            .await?;
        self.db
            .write(move |conn| {
                let mut config = repo::accounts::get_config(conn, account_id)?
                    .ok_or_else(|| error("Account not found"))?;
                config.settings.security = policy;
                repo::accounts::set_settings(conn, account_id, &config.settings)?;
                Ok(())
            })
            .await
    }
}

pub fn without_bcc(raw: &[u8]) -> Result<Vec<u8>> {
    let at = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| error("Malformed message"))?;
    let mut result = Vec::new();
    let mut skip = false;
    for line in raw[..at].split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if !line.starts_with(b" ") && !line.starts_with(b"\t") {
            skip = line
                .get(..4)
                .is_some_and(|v| v.eq_ignore_ascii_case(b"bcc:"));
        }
        if !skip {
            result.extend(line);
            result.extend(b"\r\n");
        }
    }
    result.extend(b"\r\n");
    result.extend(&raw[at + 4..]);
    Ok(result)
}

/// Borrow the original MIME when no Bcc header needs removal before SMTP.
pub(crate) fn without_bcc_for_delivery(raw: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    let at = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| error("Malformed message"))?;
    if raw[..at].split(|b| *b == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        line.get(..4)
            .is_some_and(|v| v.eq_ignore_ascii_case(b"bcc:"))
    }) {
        Ok(std::borrow::Cow::Owned(without_bcc(raw)?))
    } else {
        Ok(std::borrow::Cow::Borrowed(raw))
    }
}

pub struct OpenedMessage {
    pub text: String,
    pub status: String,
    /// Authenticated inner MIME, retained only in memory until explicit export.
    pub mime: Vec<u8>,
    /// The fingerprint of a valid signature, and whether it is S/MIME.
    pub signer: Option<(String, bool)>,
    /// Attached files that were decrypted or checked, in memory only.
    pub attachments: Vec<OpenedAttachment>,
}

/// One attached `.pgp` file, or a file with a detached signature.
#[derive(Debug, Clone)]
pub struct OpenedAttachment {
    /// The file's name without `.pgp`.
    pub name: String,
    /// The decrypted bytes; empty when there is nothing new to save (a
    /// signature that was only checked, or a file that did not open).
    pub data: Vec<u8>,
    pub note: String,
}

/// What to do with an attached file, judged by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SealedFile {
    /// `<name>.pgp` or `.gpg`.
    Encrypted,
    /// `<name>.sig` or `.asc` next to `<name>`: the index of that file.
    Signature(usize),
}

/// The attachments of `names` that can be opened or checked.
fn sealed_files(names: &[String]) -> Vec<(usize, SealedFile)> {
    names
        .iter()
        .enumerate()
        .filter_map(|(at, name)| {
            let lower = name.to_ascii_lowercase();
            let (stem, end) = lower.rsplit_once('.')?;
            match end {
                "pgp" | "gpg" => Some((at, SealedFile::Encrypted)),
                "sig" | "asc" => names
                    .iter()
                    .position(|other| other.to_ascii_lowercase() == stem)
                    .map(|file| (at, SealedFile::Signature(file))),
                _ => None,
            }
        })
        .take(MAX_INLINE_ATTACHMENTS)
        .collect()
}
impl Gpg {
    pub async fn open_message(
        &self,
        raw: &[u8],
        expected_fingerprint: Option<&str>,
    ) -> Result<OpenedMessage> {
        use mail_parser::MimeHeaders;
        if raw.len() > MAX_CRYPTO_BYTES {
            return Err(error("Message exceeds the 100 MiB OpenPGP limit"));
        }
        if smime::is_smime(raw) {
            return Smime {
                home: self.home.clone(),
            }
            .open_message(raw, expected_fingerprint)
            .await;
        }
        let mut entity = raw.to_vec();
        let mut encrypted = false;
        let mut signature = None;
        let mut block_notes: Vec<String> = Vec::new();
        for _ in 0..8 {
            if entity.starts_with(b"-----BEGIN PGP MESSAGE-----") {
                let (data, status) = self.run(&["--decrypt".into()], Some(&entity)).await?;
                if !authenticated_decryption(&status) {
                    return Err(error(
                        "Message integrity could not be verified; legacy unauthenticated encryption is not accepted",
                    ));
                }
                if let Some(fpr) = valid_signature(&status) {
                    signature = Some(fpr);
                }
                encrypted = true;
                entity = data;
                continue;
            }
            let parsed = mail_parser::MessageParser::default()
                .parse(entity.as_slice())
                .ok_or_else(|| error("Malformed OpenPGP MIME message"))?;
            let root = parsed
                .parts
                .first()
                .ok_or_else(|| error("Missing MIME part"))?;
            let kind = root
                .content_type()
                .and_then(|ct| ct.subtype())
                .unwrap_or_default();
            let protocol = root
                .content_type()
                .and_then(|ct| ct.attribute("protocol"))
                .unwrap_or_default();
            if kind.eq_ignore_ascii_case("encrypted")
                && protocol.eq_ignore_ascii_case("application/pgp-encrypted")
            {
                let parts = root
                    .sub_parts()
                    .filter(|p| p.len() == 2)
                    .ok_or_else(|| error("Encrypted MIME must have two parts"))?;
                let control = &parsed.parts[parts[0] as usize];
                if !String::from_utf8_lossy(control.contents())
                    .lines()
                    .any(|line| line.trim() == "Version: 1")
                {
                    return Err(error("Unsupported encrypted MIME version"));
                }
                entity = parsed.parts[parts[1] as usize].contents().to_vec();
                continue;
            }
            if kind.eq_ignore_ascii_case("signed")
                && protocol.eq_ignore_ascii_case("application/pgp-signature")
            {
                let parts = root
                    .sub_parts()
                    .filter(|p| p.len() == 2)
                    .ok_or_else(|| error("Signed MIME must have two parts"))?;
                let signed = &parsed.parts[parts[0] as usize];
                let data = &entity[signed.offset_header as usize..signed.offset_end as usize];
                let sig = &parsed.parts[parts[1] as usize];
                let file = tempfile::NamedTempFile::new()?;
                tokio::fs::write(file.path(), sig.contents()).await?;
                let (_, status) = self
                    .run(
                        &[
                            "--verify".into(),
                            file.path().to_string_lossy().into_owned(),
                            "-".into(),
                        ],
                        Some(data),
                    )
                    .await?;
                signature = valid_signature(&status);
                if signature.is_none() {
                    return Err(error("The digital signature could not be verified"));
                }
                entity = data.to_vec();
                break;
            }
            // Inline PGP: armored blocks inside the plain-text body.
            if let Some(text) = parsed.body_text(0).map(|t| t.replace("\r\n", "\n")) {
                let (blocks, more) = inline_blocks(&text);
                if blocks.iter().any(|b| b.kind != BlockKind::PublicKey) {
                    let outcome = self.open_inline_blocks(&text, &blocks, more).await?;
                    encrypted = outcome.encrypted;
                    signature = outcome.signature;
                    if blocks.len() > 1 || more {
                        block_notes = outcome.notes;
                    }
                    entity = [
                        b"Content-Type: text/plain; charset=utf-8\r\n\r\n".as_slice(),
                        outcome.text.as_bytes(),
                    ]
                    .concat();
                }
            }
            break;
        }
        if !encrypted && signature.is_none() {
            return Err(error(
                "No supported OpenPGP content found. For signed mail, download the original .eml and open it from OpenPGP settings",
            ));
        }
        let parsed = mail_parser::MessageParser::default()
            .parse(entity.as_slice())
            .ok_or_else(|| error("Decrypted MIME could not be parsed"))?;
        let text = parsed
            .body_text(0)
            .map(|s| s.into_owned())
            .unwrap_or_default();
        let attachment_count = parsed.attachments().count();
        let protection = if encrypted {
            "Decrypted; integrity verified."
        } else {
            "Not encrypted."
        };
        let signer = signature.clone().map(|fpr| (fpr, false));
        let signature_status = match signature {
            Some(fpr)
                if expected_fingerprint
                    .is_some_and(|expected| expected.eq_ignore_ascii_case(&fpr)) =>
            {
                format!("Valid signature from the verified key {fpr}.")
            }
            Some(fpr) => format!(
                "Valid signature from {fpr}. The sender's identity has not been verified against this key."
            ),
            None => "No verified digital signature; sender identity is unverified.".to_owned(),
        };
        let blocks = if block_notes.is_empty() {
            String::new()
        } else {
            format!(" {}", block_notes.join(" "))
        };
        Ok(OpenedMessage {
            text,
            status: format!(
                "{protection} {signature_status} {attachment_count} attachment(s); export the decrypted message to open them. Outer subject and addresses are not authenticated by this signature.{blocks}"
            ),
            mime: entity,
            signer,
            attachments: Vec::new(),
        })
    }
}
fn invalid_signature(status: &str) -> bool {
    status.lines().any(|s| {
        ["BADSIG", "ERRSIG", "EXPKEYSIG", "REVKEYSIG", "EXPSIG"]
            .iter()
            .any(|bad| {
                s.strip_prefix("[GNUPG:] ")
                    .and_then(|s| s.split_whitespace().next())
                    == Some(*bad)
            })
    })
}
fn valid_signature(status: &str) -> Option<String> {
    if invalid_signature(status) {
        return None;
    }
    status
        .lines()
        .find_map(|s| s.strip_prefix("[GNUPG:] VALIDSIG "))
        .and_then(|s| {
            let fields: Vec<_> = s.split_whitespace().collect();
            fingerprint(fields.get(9).or_else(|| fields.first()).copied()?, false).ok()
        })
}
impl Core {
    pub async fn open_openpgp_message(&self, message_id: i64) -> Result<OpenedMessage> {
        self.open_openpgp_with(message_id, &Gpg::default(), false)
            .await
            .map(|opened| opened.expect("a forced open returns a message"))
    }

    /// Open a message when it is opened in the reader, if its account turned
    /// on "decrypt on open" and the message holds OpenPGP content. GnuPG is
    /// not allowed to prompt: when a passphrase is needed this is an error and
    /// the person uses "Decrypt / verify OpenPGP" as before. Nothing is cached
    /// or written; the result lives in memory only. `Ok(None)`: not applicable.
    pub async fn auto_open_openpgp(&self, message_id: i64) -> Result<Option<OpenedMessage>> {
        self.open_openpgp_with(message_id, &Gpg::default().without_prompts(), true)
            .await
    }

    async fn open_openpgp_with(
        &self,
        message_id: i64,
        gpg: &Gpg,
        automatic: bool,
    ) -> Result<Option<OpenedMessage>> {
        // Each decryption through Split GPG asks for approval in the backend
        // qube; opening a folder must not raise a prompt per message.
        if automatic && split_gpg::role() == split_gpg::Role::Client {
            return Ok(None);
        }
        if automatic {
            let wanted = self
                .db
                .read(move |conn| {
                    let Some(row) = repo::messages::get_row(conn, message_id)? else {
                        return Ok(false);
                    };
                    Ok(
                        repo::accounts::get_config(conn, row.account_id)?.is_some_and(|c| {
                            c.settings.security.auto_decrypt && !c.settings.security.smime
                        }),
                    )
                })
                .await?;
            if !wanted {
                return Ok(None);
            }
        }
        let (detail, path, expected) = self
            .db
            .read(move |conn| {
                let detail = repo::messages::detail(conn, message_id)?;
                let path = repo::messages::get_row(conn, message_id)?.and_then(|r| r.raw_path);
                let config = repo::accounts::get_config(conn, detail.account_id)?
                    .ok_or_else(|| error("Account not found"))?;
                let expected = config
                    .settings
                    .security
                    .recipient_keys
                    .get(&detail.from.email.to_lowercase())
                    .cloned();
                Ok((detail, path, expected))
            })
            .await?;
        let detail_from = detail.from.email.clone();
        let listed: Vec<_> = detail
            .attachments
            .iter()
            .filter_map(|a| Some((a.id, a.filename.clone()?, a.size)))
            .collect();
        let local_config = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, detail.account_id))
            .await?
            .filter(|config| config.settings.connection.is_local());
        let raw = if let Some(path) = path {
            crate::file_io::read(path, MAX_CRYPTO_BYTES, "OpenPGP message").await?
        } else if let Some(config) = local_config {
            self.local_original(&config, message_id, MAX_CRYPTO_BYTES)
                .await?
        } else if let Some(attachment) = detail.attachments.iter().find(|a| {
            a.filename
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case("encrypted.asc"))
        }) {
            let path = self.get_attachment(attachment.id).await?;
            crate::file_io::read(path, MAX_CRYPTO_BYTES, "OpenPGP payload").await?
        } else {
            return Err(error(
                "Original MIME is unavailable. Download the original .eml from your provider and use Open message file in OpenPGP settings",
            ));
        };
        if automatic && !protected_content(&raw) {
            return Ok(None);
        }
        // Attached files are only opened when the person asks.
        let attached = if automatic || smime::is_smime(&raw) {
            Vec::new()
        } else {
            gpg.open_attachment_files(&self.sealed_attachments(&listed).await?)
                .await
        };
        let mut opened = match gpg.open_message(&raw, expected.as_deref()).await {
            Ok(opened) => opened,
            Err(_) if !attached.is_empty() => OpenedMessage {
                text: String::new(),
                status: "The message text is not OpenPGP protected.".into(),
                mime: Vec::new(),
                signer: None,
                attachments: Vec::new(),
            },
            Err(e) => return Err(e),
        };
        opened.attachments = attached;
        if let Some((fingerprint, smime)) = opened.signer.clone() {
            let address = detail_from;
            let system = if smime { "smime" } else { "pgp" };
            let earlier = self
                .db
                .write(move |conn| {
                    crate::contact_keys::record(
                        conn,
                        &address,
                        system,
                        &fingerprint,
                        chrono::Utc::now().timestamp_millis(),
                    )
                })
                .await?;
            if let Some(earlier) = earlier {
                opened.status = format!(
                    "Warning: this sender's key changed. Earlier mail was signed with {earlier}. Check with them before you trust it. {}",
                    opened.status
                );
            }
        }
        Ok(Some(opened))
    }
}

impl Core {
    /// The bytes of the attachments that may be encrypted or signed, and of
    /// the files their signatures cover.
    async fn sealed_attachments(
        &self,
        listed: &[(i64, String, Option<i64>)],
    ) -> Result<Vec<(String, Vec<u8>)>> {
        let names: Vec<String> = listed.iter().map(|(_, name, _)| name.clone()).collect();
        let mut wanted = std::collections::BTreeSet::new();
        for (at, kind) in sealed_files(&names) {
            wanted.insert(at);
            if let SealedFile::Signature(file) = kind {
                wanted.insert(file);
            }
        }
        let mut files = Vec::new();
        let mut total = 0usize;
        for at in wanted {
            let (id, name, size) = &listed[at];
            let size = size.and_then(|s| usize::try_from(s).ok()).unwrap_or(0);
            if total.saturating_add(size) > MAX_CRYPTO_BYTES {
                continue;
            }
            let path = self.get_attachment(*id).await?;
            let data = crate::file_io::read(path, MAX_CRYPTO_BYTES - total, "Attachment").await?;
            total += data.len();
            files.push((name.clone(), data));
        }
        Ok(files)
    }
}

/// Whether a received message looks like OpenPGP mail worth opening
/// automatically: PGP/MIME, or an armored block in the plain-text body.
fn protected_content(raw: &[u8]) -> bool {
    if smime::is_smime(raw) {
        return false;
    }
    let (signed, encrypted) = classify_protection(raw);
    if signed || encrypted {
        return true;
    }
    let head = &raw[..raw.len().min(4 * 1024 * 1024)];
    mail_parser::MessageParser::default()
        .parse(head)
        .and_then(|m| m.body_text(0).map(|t| has_inline_openpgp(&t)))
        .unwrap_or(false)
}

fn authenticated_decryption(status: &str) -> bool {
    let has = |tag: &str| status.lines().any(|line| line == format!("[GNUPG:] {tag}"));
    let aead = status
        .lines()
        .filter_map(|s| s.strip_prefix("[GNUPG:] DECRYPTION_INFO "))
        .any(|s| s.split_whitespace().nth(2).is_some_and(|v| v != "0"));
    has("DECRYPTION_OKAY")
        && has("END_DECRYPTION")
        && (has("GOODMDC") || aead)
        && !has("BADMDC")
        && !has("DECRYPTION_FAILED")
}

fn partial_recipient_decryption(status: &str) -> bool {
    // Trying another anonymous recipient's ECDH key can make GnuPG exit 2
    // despite authenticated decryption. Ubuntu's GnuPG 2.4 also appends the
    // generic GPG_ERR_GENERAL exit status (source GPG = 2, code = 1).
    // Accept only this fallback status, never a specific operation failure,
    // and require a single complete, authenticated decryption with no bad
    // signature or malformed input.
    let last = status.lines().last();
    authenticated_decryption(status)
        && !invalid_signature(status)
        && status
            .lines()
            .any(|line| line == "[GNUPG:] NO_SECKEY 0000000000000000")
        && ["[GNUPG:] BEGIN_DECRYPTION", "[GNUPG:] END_DECRYPTION"]
            .iter()
            .all(|tag| status.lines().filter(|line| line == tag).count() == 1)
        && status.lines().all(|line| {
            match line
                .strip_prefix("[GNUPG:] ")
                .and_then(|event| event.split_ascii_whitespace().next())
            {
                Some("FAILURE") => {
                    line == "[GNUPG:] FAILURE gpg-exit 33554433" && last == Some(line)
                }
                Some("ERROR" | "BADARMOR" | "NODATA" | "UNEXPECTED") => false,
                _ => true,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_parser::MimeHeaders;

    /// `gpgsm` spent minutes closing a million descriptors each time it had to
    /// start `gpg-agent`; the child must see a small limit.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn gnupg_children_get_a_small_open_file_limit() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "ulimit -n"]);
        limit_open_files(&mut cmd);
        let out = cmd.output().await.unwrap();
        let limit: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        assert!(limit <= GNUPG_OPEN_FILES, "limit was {limit}");
    }

    const ANONYMOUS_DECRYPTION: &str = "\
[GNUPG:] NO_SECKEY 0000000000000000
[GNUPG:] BEGIN_DECRYPTION
[GNUPG:] DECRYPTION_INFO 2 9 0
[GNUPG:] DECRYPTION_OKAY
[GNUPG:] GOODMDC
[GNUPG:] END_DECRYPTION
";

    #[test]
    fn accepts_authenticated_anonymous_recipient_despite_generic_exit_failure() {
        // GnuPG 2.2 and upstream 2.4 can exit 2 without a FAILURE status.
        assert!(partial_recipient_decryption(ANONYMOUS_DECRYPTION));
        // Ubuntu 24.04 backports the generic exit status to GnuPG 2.4.4.
        let ubuntu = format!("{ANONYMOUS_DECRYPTION}[GNUPG:] FAILURE gpg-exit 33554433\n");
        assert!(partial_recipient_decryption(&ubuntu));
        assert!(partial_recipient_decryption(
            &ubuntu.replace("DECRYPTION_INFO 2 9 0", "DECRYPTION_INFO 0 9 2")
        ));
    }

    #[test]
    fn anonymous_recipient_fallback_rejects_incomplete_or_failed_decryption() {
        for tag in [
            "NO_SECKEY 0000000000000000",
            "BEGIN_DECRYPTION",
            "DECRYPTION_OKAY",
            "GOODMDC",
            "END_DECRYPTION",
        ] {
            let incomplete = ANONYMOUS_DECRYPTION.replace(&format!("[GNUPG:] {tag}\n"), "");
            assert!(
                !partial_recipient_decryption(&format!(
                    "{incomplete}[GNUPG:] FAILURE gpg-exit 33554433\n"
                )),
                "{tag}"
            );
        }
        for failure in [
            "ERROR pkdecrypt_failed 33554449",
            "FAILURE decrypt 33554433",
            "FAILURE gpg-exit 33554449",
            "FAILURE gpg-exit",
            "BADMDC",
            "DECRYPTION_FAILED",
            "BADARMOR",
            "NODATA 3",
            "UNEXPECTED 0",
            "BADSIG key uid",
            "ERRSIG key 22 8 00 0 9",
            "EXPKEYSIG key uid",
            "REVKEYSIG key uid",
            "EXPSIG key uid",
        ] {
            let status = format!(
                "{ANONYMOUS_DECRYPTION}[GNUPG:] {failure}\n[GNUPG:] FAILURE gpg-exit 33554433\n"
            );
            assert!(!partial_recipient_decryption(&status), "{failure}");
        }
        assert!(!partial_recipient_decryption(
            &ANONYMOUS_DECRYPTION.repeat(2)
        ));
        assert!(!partial_recipient_decryption(&format!(
            "[GNUPG:] FAILURE gpg-exit 33554433\n{ANONYMOUS_DECRYPTION}"
        )));
    }

    #[test]
    fn key_server_failures_tell_not_found_from_unreachable() {
        for found_nothing in [
            "gpg: error retrieving 'a@b.c' via WKD: General error\ngpg: error reading key: No data\n",
            "gpg: keyserver receive failed: No data\n",
        ] {
            assert!(keyserver_failure(found_nothing).starts_with("No key was found"));
        }
        for broken in [
            "gpg: error retrieving 'a@b.c' via WKD: No data\ngpg: error reading key: Server indicated a failure\n",
            "gpg: keyserver receive failed: No keyserver available\n",
            "",
        ] {
            assert!(keyserver_failure(broken).starts_with("The key server request failed"));
        }
    }

    #[test]
    fn validates_fingerprints_and_bcc_folding() {
        assert!(!authenticated_decryption(
            "[GNUPG:] DECRYPTION_OKAY\n[GNUPG:] END_DECRYPTION\n"
        ));
        assert!(!authenticated_decryption(
            "[GNUPG:] DECRYPTION_OKAY\n[GNUPG:] GOODMDC\n[GNUPG:] END_DECRYPTION\n[GNUPG:] BADMDC\n"
        ));
        assert!(fingerprint("DEADBEEF", false).is_err());
        assert!(fingerprint(&"a".repeat(40), false).is_ok());
        assert!(fingerprint(&format!("--{}", "a".repeat(38)), false).is_err());
        let raw = b"From: a@example.org\r\nBcc: hidden@example.org,\r\n another@example.org\r\nSubject: x\r\nContent-Type: text/plain\r\n\r\nBcc: body text stays\r\n";
        let stripped = String::from_utf8(without_bcc(raw).unwrap()).unwrap();
        assert!(!stripped.contains("hidden@example.org"));
        assert!(!stripped.contains("another@example.org"));
        assert!(stripped.contains("Bcc: body text stays"));
        let (header, entity) = split_entity(raw).unwrap();
        assert!(!String::from_utf8_lossy(&header).contains("Content-Type"));
        assert!(entity.starts_with(b"Content-Type: text/plain\r\n\r\n"));
    }

    #[test]
    fn smtp_borrows_mime_without_bcc_and_strips_bcc_when_present() {
        let plain = b"From: a@example.org\r\nSubject: x\r\n\r\nBody\r\n";
        assert!(matches!(
            without_bcc_for_delivery(plain).unwrap(),
            std::borrow::Cow::Borrowed(_)
        ));
        let hidden = b"From: a@example.org\r\nBcc: hidden@example.org\r\n\r\nBody\r\n";
        let stripped = without_bcc_for_delivery(hidden).unwrap();
        assert!(matches!(&stripped, std::borrow::Cow::Owned(_)));
        assert!(!stripped.windows(4).any(|window| window == b"Bcc:"));
    }
    #[test]
    fn rejects_revoked_expired_wrong_identity_and_untrusted_bindings() {
        let fpr = "A".repeat(40);
        let listing = format!(
            "pub:u:255:22:KEY:0:0::u:::scESC:\nfpr:::::::::{fpr}:\nuid:u::::::::Alice <alice@example.org>:\n"
        );
        assert!(validate_listing(&listing, &fpr, "alice@example.org", 'E').is_ok());
        assert!(validate_listing(&listing, &fpr, "mallory@example.org", 'E').is_err());
        assert!(
            validate_listing(
                &listing.replace("pub:u", "pub:r"),
                &fpr,
                "alice@example.org",
                'E'
            )
            .is_err()
        );
        assert!(
            validate_listing(
                &listing.replace(":KEY:0:0:", ":KEY:0:1:"),
                &fpr,
                "alice@example.org",
                'E'
            )
            .is_err()
        );
        assert!(
            valid_signature(&format!(
                "[GNUPG:] REVKEYSIG key uid\n[GNUPG:] VALIDSIG {fpr} 0 0 0 0 0 0 0 0 {fpr}\n"
            ))
            .is_none()
        );
    }
    async fn generate(gpg: &Gpg, uid: &str) -> String {
        let args: Vec<String> = [
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--quick-generate-key",
            uid,
            "ed25519",
            "sign",
            "1d",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let (_, status) = gpg.run(&args, None).await.unwrap();
        let fpr = status
            .lines()
            .find_map(|l| l.strip_prefix("[GNUPG:] KEY_CREATED "))
            .and_then(|s| s.split_whitespace().nth(1))
            .unwrap()
            .to_owned();
        let args: Vec<String> = [
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--quick-add-key",
            &fpr,
            "cv25519",
            "encrypt",
            "1d",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        gpg.run(&args, None).await.unwrap();
        fpr
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn generation_uses_pinentry_and_creates_signing_and_encryption_keys() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        // Test-only pinentry implements the Assuan dialog protocol. The app
        // still uses its normal production command, with no passphrase args.
        let pinentry = home.path().join("test-pinentry");
        std::fs::write(&pinentry, "#!/bin/sh\nprintf 'OK ready\\n'\nwhile IFS= read -r line; do\n case \"$line\" in\n GETPIN*) printf 'D test-only-passphrase\\nOK\\n' ;;\n BYE*) printf 'OK\\n'; exit 0 ;;\n *) printf 'OK\\n' ;;\n esac\ndone\n").unwrap();
        std::fs::set_permissions(&pinentry, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            home.path().join("gpg-agent.conf"),
            format!("pinentry-program {}\n", pinentry.display()),
        )
        .unwrap();
        let gpg = Gpg {
            home: Some(home.path().to_owned()),
            ..Default::default()
        };
        let key = gpg.generate_key("generated@example.org").await.unwrap();
        gpg.check_key(&key, "generated@example.org", true, 'S')
            .await
            .unwrap();
        gpg.check_key(&key, "generated@example.org", true, 'E')
            .await
            .unwrap();
        assert!(
            gpg.export_public_key(&key)
                .await
                .unwrap()
                .starts_with(b"-----BEGIN PGP PUBLIC KEY BLOCK-----")
        );
    }

    /// Requires GnuPG, and never touches the developer's normal keyring.
    #[tokio::test]
    async fn reply_rules_follow_the_original() {
        let off = MailSecurity::default();
        assert!(!off.for_reply(true, true).enabled());
        let on = MailSecurity {
            sign_replies: true,
            encrypt_replies: true,
            ..Default::default()
        };
        let plain = on.for_reply(false, false);
        assert!(!plain.sign_by_default && !plain.require_encryption);
        let signed = on.for_reply(true, false);
        assert!(signed.sign_by_default && !signed.require_encryption);
        let sealed = on.for_reply(false, true);
        assert!(sealed.sign_by_default && sealed.require_encryption);
        let only_encrypt = MailSecurity {
            encrypt_replies: true,
            ..Default::default()
        };
        let reply = only_encrypt.for_reply(true, true);
        assert!(reply.require_encryption && !reply.sign_by_default);
    }

    #[test]
    fn classifies_received_protection() {
        let mime = |ct: &str, body: &str| {
            format!("From: a@b.c\r\nContent-Type: {ct}\r\n\r\n{body}").into_bytes()
        };
        assert_eq!(
            classify_protection(&mime("text/plain", "hi")),
            (false, false)
        );
        assert_eq!(
            classify_protection(&mime(
                "multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=x",
                "--x--"
            )),
            (false, true)
        );
        assert_eq!(
            classify_protection(&mime(
                "multipart/signed; protocol=\"application/pgp-signature\"; boundary=x",
                "--x--"
            )),
            (true, false)
        );
        assert_eq!(
            classify_protection(&mime(
                "application/pkcs7-mime; smime-type=enveloped-data",
                "AAAA"
            )),
            (false, true)
        );
        assert_eq!(
            classify_protection(&mime(
                "application/pkcs7-mime; smime-type=signed-data",
                "AAAA"
            )),
            (true, false)
        );
        assert_eq!(
            classify_protection(&mime("text/plain", "-----BEGIN PGP MESSAGE-----\r\nabc")),
            (false, true)
        );
        assert_eq!(
            classify_protection(&mime(
                "text/plain",
                "-----BEGIN PGP SIGNED MESSAGE-----\r\nabc"
            )),
            (true, false)
        );
    }

    #[tokio::test]
    async fn openpgp_mime_roundtrip_and_tampering() {
        let home = tempfile::tempdir().unwrap();
        let gpg = Gpg {
            home: Some(home.path().to_owned()),
            ..Default::default()
        };
        let alice = generate(&gpg, "Alice <alice@example.org>").await;
        let bob = generate(&gpg, "Bob <bob@example.org>").await;
        let recipients = vec![Address {
            name: None,
            email: "bob@example.org".into(),
        }];
        let raw = mail_builder::MessageBuilder::new()
            .from("alice@example.org")
            .to("bob@example.org")
            .subject("Visible subject")
            .text_body("Private message: café")
            .attachment("text/plain", "secret.txt", b"private attachment".to_vec())
            .write_to_vec()
            .unwrap();
        let mut policy = MailSecurity {
            signing_fingerprint: alice.clone(),
            sign_by_default: true,
            require_encryption: true,
            inline: false,
            smime: false,
            recipient_keys: BTreeMap::from([("bob@example.org".into(), bob.clone())]),
            ..Default::default()
        };
        let protected = gpg
            .protect(&raw, &policy, "alice@example.org", &recipients)
            .await
            .unwrap();
        let wire = String::from_utf8_lossy(&protected);
        assert!(wire.contains("multipart/encrypted"));
        assert!(wire.contains("Visible subject"));
        assert!(!wire.contains("Private message"));
        assert!(!wire.contains("private attachment"));
        let mut corrupted = protected.clone();
        let armor = b"-----BEGIN PGP MESSAGE-----";
        let start = corrupted
            .windows(armor.len())
            .position(|w| w == armor)
            .unwrap()
            + armor.len();
        let pos = (start..corrupted.len())
            .find(|&i| corrupted[i].is_ascii_alphanumeric())
            .unwrap();
        corrupted[pos] = if corrupted[pos] == b'A' { b'B' } else { b'A' };
        assert!(gpg.open_message(&corrupted, Some(&alice)).await.is_err());
        let opened = gpg.open_message(&protected, Some(&alice)).await.unwrap();
        assert!(opened.text.contains("café"));
        assert!(opened.status.contains("verified key"));
        let parsed = mail_parser::MessageParser::default()
            .parse(opened.mime.as_slice())
            .unwrap();
        let attachment = parsed.attachments().next().unwrap();
        assert_eq!(attachment.attachment_name(), Some("secret.txt"));
        assert_eq!(attachment.contents(), b"private attachment");
        // An independently imported recipient secret key can decrypt too.
        let (secret, _) = gpg
            .run(
                &["--armor".into(), "--export-secret-keys".into(), bob],
                None,
            )
            .await
            .unwrap();
        let other_home = tempfile::tempdir().unwrap();
        let receiver = Gpg {
            home: Some(other_home.path().to_owned()),
            ..Default::default()
        };
        assert!(receiver.open_message(&protected, None).await.is_err());
        receiver.import_key(&secret).await.unwrap();
        receiver
            .import_key(&gpg.export_public_key(&alice).await.unwrap())
            .await
            .unwrap();
        assert!(
            receiver
                .open_message(&protected, None)
                .await
                .unwrap()
                .status
                .contains("has not been verified")
        );
        policy.require_encryption = false;
        let signed = gpg
            .protect(&raw, &policy, "alice@example.org", &recipients)
            .await
            .unwrap();
        assert!(gpg.open_message(&signed, Some(&alice)).await.is_ok());
        let tampered = String::from_utf8(signed)
            .unwrap()
            .replace("Private message", "Altered message");
        assert!(
            gpg.open_message(tampered.as_bytes(), Some(&alice))
                .await
                .is_err()
        );
        policy.require_encryption = true;
        policy.recipient_keys.clear();
        assert!(
            gpg.protect(&raw, &policy, "alice@example.org", &recipients)
                .await
                .is_err()
        );
        policy
            .recipient_keys
            .insert("bob@example.org".into(), alice);
        assert!(
            gpg.protect(&raw, &policy, "alice@example.org", &recipients)
                .await
                .is_err()
        );
        assert!(gpg.open_message(&raw, None).await.is_err());
    }

    #[test]
    fn quoted_printable_escapes_and_wraps() {
        assert_eq!(
            quoted_printable(b"a=b caf\xc3\xa9 \r\nx\r\n"),
            b"a=3Db caf=C3=A9=20\r\nx\r\n"
        );
        let long = quoted_printable(&[b'a'; 200]);
        assert!(long.split(|&b| b == b'\n').all(|l| l.len() <= 77));
    }

    #[test]
    fn inline_pgp_signs_a_flowed_paragraph_whole_not_cut_at_72() {
        let raw = "From: a@example.org\r\nContent-Type: text/plain; charset=utf-8; format=flowed; delsp=no\r\n\r\nfirst part of a long \r\nparagraph that was cut \r\nwhen it was written\r\n";
        let parsed = mail_parser::MessageParser::default()
            .parse(raw.as_bytes())
            .unwrap();
        let (text, from_html) = inline_text(&parsed).unwrap();
        assert!(!from_html);
        assert_eq!(
            text.trim_end(),
            "first part of a long paragraph that was cut when it was written"
        );
    }

    #[test]
    fn finds_every_inline_block_only_at_line_start() {
        let text = "hi\n-----BEGIN PGP MESSAGE-----\nabc\n-----END PGP MESSAGE-----\nmid\n-----BEGIN PGP SIGNED MESSAGE-----\nx\n-----END PGP SIGNATURE-----\n-----BEGIN PGP PUBLIC KEY BLOCK-----\nk\n-----END PGP PUBLIC KEY BLOCK-----\nbye";
        let (blocks, more) = inline_blocks(text);
        assert!(!more);
        let kinds: Vec<_> = blocks.iter().map(|b| b.kind).collect();
        assert_eq!(
            kinds,
            [BlockKind::Sealed, BlockKind::Signed, BlockKind::PublicKey]
        );
        assert_eq!(
            &text[blocks[0].start..blocks[0].end],
            "-----BEGIN PGP MESSAGE-----\nabc\n-----END PGP MESSAGE-----"
        );
        assert!(
            inline_blocks("x -----BEGIN PGP MESSAGE-----\n-----END PGP MESSAGE-----")
                .0
                .is_empty()
        );
        // Unterminated blocks are text; only the first 16 blocks are read.
        assert!(
            inline_blocks("-----BEGIN PGP MESSAGE-----\nabc")
                .0
                .is_empty()
        );
        let many = "-----BEGIN PGP MESSAGE-----\na\n-----END PGP MESSAGE-----\n".repeat(20);
        let (blocks, more) = inline_blocks(&many);
        assert_eq!((blocks.len(), more), (MAX_INLINE_BLOCKS, true));
        assert!(has_inline_openpgp(text));
        assert!(!has_inline_openpgp(
            "-----BEGIN PGP PUBLIC KEY BLOCK-----\nk\n-----END PGP PUBLIC KEY BLOCK-----\n"
        ));
    }

    #[test]
    fn inline_notices_name_what_inline_pgp_changes() {
        assert!(inline_notices(Some("hi"), None, 0, true).is_empty());
        assert!(inline_notices(None, Some("<p>hi</p>"), 0, true)[0].contains("made from its HTML"));
        assert!(
            inline_notices(Some("hi"), Some("<p>hi</p>"), 0, true)[0]
                .contains("plain-text version only")
        );
        assert!(inline_notices(Some("hi"), None, 2, true)[0].contains(".pgp"));
        assert!(inline_notices(Some("hi"), None, 2, false)[0].contains(".sig"));
    }

    #[tokio::test]
    async fn inline_pgp_roundtrip_and_tampering() {
        let home = tempfile::tempdir().unwrap();
        let gpg = Gpg {
            home: Some(home.path().to_owned()),
            ..Default::default()
        };
        let alice = generate(&gpg, "Alice <alice@example.org>").await;
        let bob = generate(&gpg, "Bob <bob@example.org>").await;
        let recipients = vec![Address {
            name: None,
            email: "bob@example.org".into(),
        }];
        let raw = mail_builder::MessageBuilder::new()
            .from("alice@example.org")
            .to("bob@example.org")
            .subject("Visible subject")
            .text_body("Private message: café\n- dash line")
            .write_to_vec()
            .unwrap();
        let mut policy = MailSecurity {
            signing_fingerprint: alice.clone(),
            sign_by_default: true,
            require_encryption: false,
            inline: true,
            smime: false,
            recipient_keys: BTreeMap::from([("bob@example.org".into(), bob)]),
            ..Default::default()
        };
        // Signed only: clearsigned, still readable on the wire.
        let signed = gpg
            .protect(&raw, &policy, "alice@example.org", &recipients)
            .await
            .unwrap();
        let wire = String::from_utf8_lossy(&signed);
        assert!(!wire.contains("multipart"));
        assert!(wire.contains("BEGIN PGP SIGNED MESSAGE"));
        let opened = gpg.open_message(&signed, Some(&alice)).await.unwrap();
        assert!(opened.text.contains("café") && opened.text.contains("- dash line"));
        assert!(opened.status.contains("verified key"));
        let tampered = wire.replace("Private message", "Altered message");
        assert!(
            gpg.open_message(tampered.as_bytes(), Some(&alice))
                .await
                .is_err()
        );
        // Signed and encrypted.
        policy.require_encryption = true;
        let sealed = gpg
            .protect(&raw, &policy, "alice@example.org", &recipients)
            .await
            .unwrap();
        let wire = String::from_utf8_lossy(&sealed);
        assert!(wire.contains("BEGIN PGP MESSAGE") && !wire.contains("Private message"));
        let opened = gpg.open_message(&sealed, Some(&alice)).await.unwrap();
        assert!(opened.text.contains("café"));
        assert!(opened.status.contains("Decrypted") && opened.status.contains("verified key"));
    }

    fn inline_policy(signer: &str, bob: &str, encrypt: bool) -> MailSecurity {
        MailSecurity {
            signing_fingerprint: signer.to_owned(),
            sign_by_default: true,
            require_encryption: encrypt,
            inline: true,
            recipient_keys: BTreeMap::from([("bob@example.org".into(), bob.to_owned())]),
            ..Default::default()
        }
    }
    fn bob_address() -> Vec<Address> {
        vec![Address {
            name: None,
            email: "bob@example.org".into(),
        }]
    }

    #[tokio::test]
    async fn inline_pgp_protects_html_only_bodies_as_text() {
        let home = tempfile::tempdir().unwrap();
        let gpg = Gpg {
            home: Some(home.path().to_owned()),
            ..Default::default()
        };
        let alice = generate(&gpg, "Alice <alice@example.org>").await;
        let bob = generate(&gpg, "Bob <bob@example.org>").await;
        let raw = mail_builder::MessageBuilder::new()
            .from("alice@example.org")
            .to("bob@example.org")
            .html_body("<p>Hello <b>secret</b> world</p>")
            .write_to_vec()
            .unwrap();
        let sent = gpg
            .protect(
                &raw,
                &inline_policy(&alice, &bob, true),
                "alice@example.org",
                &bob_address(),
            )
            .await
            .unwrap();
        let wire = String::from_utf8_lossy(&sent);
        assert!(wire.contains("text/plain") && !wire.contains("text/html"));
        assert!(!wire.contains("secret"));
        let opened = gpg.open_message(&sent, Some(&alice)).await.unwrap();
        assert!(opened.text.contains("Hello") && opened.text.contains("secret"));
        assert!(!opened.text.contains("<b>"));
    }

    #[tokio::test]
    async fn the_autocrypt_header_carries_the_own_public_key() {
        let home = tempfile::tempdir().unwrap();
        let gpg = Gpg {
            home: Some(home.path().to_owned()),
            ..Default::default()
        };
        let alice = generate(&gpg, "Alice <alice@example.org>").await;
        let policy = MailSecurity {
            autocrypt: true,
            signing_fingerprint: alice.clone(),
            ..Default::default()
        };
        let raw = b"From: Alice <alice@example.org>\r\nSubject: x\r\n\r\nHi\r\n".to_vec();
        let sent = gpg
            .add_autocrypt(raw.clone(), &policy, "alice@example.org")
            .await;
        assert!(sent.starts_with(b"Autocrypt: addr=alice@example.org; keydata=\r\n "));
        assert!(sent.ends_with(&raw));
        // What was written is what the reader of the header takes.
        let parsed = mail_parser::MessageParser::default()
            .parse(&sent[..])
            .unwrap();
        let value = parsed
            .headers_raw()
            .find(|(name, _)| *name == "Autocrypt")
            .unwrap()
            .1;
        let encoded: String = value
            .split_once("keydata=")
            .unwrap()
            .1
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        use base64::Engine;
        let key = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        let shown = gpg.show_keys(&key).await.unwrap();
        assert!(shown.contains(&alice) && !shown.contains("sec:"));
        // Off, or sent under another address: nothing is added.
        let off = MailSecurity {
            autocrypt: false,
            ..policy.clone()
        };
        assert_eq!(
            gpg.add_autocrypt(raw.clone(), &off, "alice@example.org")
                .await,
            raw
        );
        assert_eq!(
            gpg.add_autocrypt(raw.clone(), &policy, "other@example.org")
                .await,
            raw
        );
    }

    #[tokio::test]
    async fn inline_pgp_protects_each_attachment_on_its_own() {
        let home = tempfile::tempdir().unwrap();
        let gpg = Gpg {
            home: Some(home.path().to_owned()),
            ..Default::default()
        };
        let alice = generate(&gpg, "Alice <alice@example.org>").await;
        let bob = generate(&gpg, "Bob <bob@example.org>").await;
        let raw = mail_builder::MessageBuilder::new()
            .from("alice@example.org")
            .to("bob@example.org")
            .text_body("Body text")
            .attachment("text/plain", "plan.txt", b"attachment secret".to_vec())
            .write_to_vec()
            .unwrap();
        // Encrypted: the file is only present as plan.txt.pgp, and opens.
        let sent = gpg
            .protect(
                &raw,
                &inline_policy(&alice, &bob, true),
                "alice@example.org",
                &bob_address(),
            )
            .await
            .unwrap();
        let wire = String::from_utf8_lossy(&sent);
        assert!(wire.contains("multipart/mixed") && wire.contains("plan.txt.pgp"));
        let parsed = mail_parser::MessageParser::default()
            .parse(&sent[..])
            .unwrap();
        assert!(!wire.contains("attachment secret"));
        let sealed = parsed.attachments().next().unwrap().contents().to_vec();
        let (plain, status) = gpg.run(&["--decrypt".into()], Some(&sealed)).await.unwrap();
        assert_eq!(plain, b"attachment secret");
        assert!(authenticated_decryption(&status) && valid_signature(&status).is_some());
        let opened = gpg.open_message(&sent, Some(&alice)).await.unwrap();
        assert!(opened.text.contains("Body text"));
        let files = gpg
            .open_attachment_files(&[
                ("plan.txt.pgp".into(), sealed),
                ("broken.pgp".into(), b"not a message".to_vec()),
            ])
            .await;
        assert_eq!(files[0].name, "plan.txt");
        assert_eq!(files[0].data, b"attachment secret");
        assert!(
            files[0].note.contains("valid signature"),
            "{}",
            files[0].note
        );
        assert!(files[1].data.is_empty() && files[1].note.starts_with("Not opened"));
        // Signed only: the file stays readable and comes with a detached signature.
        let sent = gpg
            .protect(
                &raw,
                &inline_policy(&alice, &bob, false),
                "alice@example.org",
                &bob_address(),
            )
            .await
            .unwrap();
        let parsed = mail_parser::MessageParser::default()
            .parse(&sent[..])
            .unwrap();
        let files: Vec<_> = parsed.attachments().collect();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].contents(), b"attachment secret");
        let sig = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(sig.path(), files[1].contents()).unwrap();
        let (_, status) = gpg
            .run(
                &[
                    "--verify".into(),
                    sig.path().to_string_lossy().into_owned(),
                    "-".into(),
                ],
                Some(files[0].contents()),
            )
            .await
            .unwrap();
        assert!(valid_signature(&status).is_some());
        let signature = files[1].contents().to_vec();
        let checked = gpg
            .open_attachment_files(&[
                ("plan.txt".into(), b"attachment secret".to_vec()),
                ("plan.txt.sig".into(), signature.clone()),
            ])
            .await;
        assert!(
            checked[0].note.starts_with("Valid signature"),
            "{}",
            checked[0].note
        );
        let changed = gpg
            .open_attachment_files(&[
                ("plan.txt".into(), b"another text".to_vec()),
                ("plan.txt.sig".into(), signature),
            ])
            .await;
        assert!(
            changed[0].note.starts_with("Warning"),
            "{}",
            changed[0].note
        );
    }

    #[tokio::test]
    async fn every_block_of_a_body_is_read_and_a_bad_one_is_left_alone() {
        let home = tempfile::tempdir().unwrap();
        let gpg = Gpg {
            home: Some(home.path().to_owned()),
            ..Default::default()
        };
        let alice = generate(&gpg, "Alice <alice@example.org>").await;
        let bob = generate(&gpg, "Bob <bob@example.org>").await;
        let make = |body: &str, encrypt: bool| {
            let gpg = gpg.clone();
            let policy = inline_policy(&alice, &bob, encrypt);
            let raw = mail_builder::MessageBuilder::new()
                .from("alice@example.org")
                .to("bob@example.org")
                .text_body(body.to_owned())
                .write_to_vec()
                .unwrap();
            async move {
                let sent = gpg
                    .protect(&raw, &policy, "alice@example.org", &bob_address())
                    .await
                    .unwrap();
                let parsed = mail_parser::MessageParser::default()
                    .parse(&sent[..])
                    .unwrap();
                parsed.body_text(0).unwrap().replace("\r\n", "\n")
            }
        };
        let first = make("First secret", true).await;
        let second = make("Second signed note", false).await;
        let key = String::from_utf8(gpg.export_public_key(&alice).await.unwrap()).unwrap();
        let broken = {
            // Damage the middle of the armored data: its checksum then fails.
            let mut lines: Vec<String> = first.lines().map(str::to_owned).collect();
            let at = lines.len() / 2;
            lines[at] = format!("AAAA{}", &lines[at][4..]);
            lines.join("\n")
        };
        let body = format!("Intro line\n{first}\nBetween\n{second}\n{key}\nOutro line\n");
        let raw = format!("Content-Type: text/plain; charset=utf-8\r\n\r\n{body}");
        let opened = gpg
            .open_message(raw.as_bytes(), Some(&alice))
            .await
            .unwrap();
        for part in [
            "Intro line",
            "First secret",
            "Between",
            "Second signed note",
            "Outro line",
        ] {
            assert!(opened.text.contains(part), "{part} missing");
        }
        assert!(opened.text.contains("PUBLIC KEY BLOCK"));
        assert!(!opened.text.contains("BEGIN PGP MESSAGE"));
        for note in [
            "Block 1: decrypted",
            "Block 2: signed text",
            "Block 3: public key",
        ] {
            assert!(
                opened.status.contains(note),
                "{note} missing in {}",
                opened.status
            );
        }
        // A damaged block among several stays armored text, the rest opens.
        let raw = format!("Content-Type: text/plain; charset=utf-8\r\n\r\n{broken}\n{second}\n");
        let opened = gpg
            .open_message(raw.as_bytes(), Some(&alice))
            .await
            .unwrap();
        assert!(opened.text.contains("Second signed note"));
        assert!(opened.text.contains("BEGIN PGP MESSAGE") && !opened.text.contains("First secret"));
        assert!(opened.status.contains("Block 1: not opened"));
        // A single damaged block is still an error.
        let raw = format!("Content-Type: text/plain; charset=utf-8\r\n\r\n{broken}\n");
        assert!(
            gpg.open_message(raw.as_bytes(), Some(&alice))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn opening_without_prompts_works_for_a_key_that_needs_none() {
        let home = tempfile::tempdir().unwrap();
        let gpg = Gpg {
            home: Some(home.path().to_owned()),
            ..Default::default()
        };
        let alice = generate(&gpg, "Alice <alice@example.org>").await;
        let bob = generate(&gpg, "Bob <bob@example.org>").await;
        let raw = mail_builder::MessageBuilder::new()
            .from("alice@example.org")
            .to("bob@example.org")
            .text_body("Auto secret")
            .write_to_vec()
            .unwrap();
        let sent = gpg
            .protect(
                &raw,
                &inline_policy(&alice, &bob, true),
                "alice@example.org",
                &bob_address(),
            )
            .await
            .unwrap();
        assert!(protected_content(&sent));
        assert!(!protected_content(&raw));
        let quiet = gpg.without_prompts();
        assert!(quiet.no_prompt && !gpg.no_prompt);
        let opened = quiet.open_message(&sent, Some(&alice)).await.unwrap();
        assert!(opened.text.contains("Auto secret"));
        // The switch is off by default and is kept in saved settings.
        assert!(!MailSecurity::default().auto_decrypt);
        let saved: MailSecurity = serde_json::from_str(r#"{"autoDecrypt":true}"#).unwrap();
        assert!(saved.auto_decrypt);
        let old: MailSecurity = serde_json::from_str("{}").unwrap();
        assert!(!old.auto_decrypt);
    }

    #[tokio::test]
    async fn expired_signer_never_releases_successfully_decrypted_plaintext() {
        let home = tempfile::tempdir().unwrap();
        let gpg = Gpg {
            home: Some(home.path().to_owned()),
            ..Default::default()
        };
        let key = generate(&gpg, "Alice <alice@example.org>").await;
        let (encrypted, _) = gpg
            .run(
                &[
                    "--armor".into(),
                    "--trust-model".into(),
                    "always".into(),
                    "--local-user".into(),
                    key.clone(),
                    "--recipient".into(),
                    key,
                    "--sign".into(),
                    "--encrypt".into(),
                ],
                Some(b"Content-Type: text/plain\r\n\r\nPrivate message"),
            )
            .await
            .unwrap();
        // The test key expires after one day. GnuPG still decrypts at this
        // later time and reports EXPKEYSIG rather than a decryption failure.
        let future = (chrono::Utc::now().timestamp() + 2 * 24 * 60 * 60).to_string();
        let error = gpg
            .run(
                &["--faked-system-time".into(), future, "--decrypt".into()],
                Some(&encrypted),
            )
            .await
            .expect_err("an expired signature must fail closed");
        assert!(
            error
                .to_string()
                .contains("signature is invalid, expired, or revoked"),
            "{error}"
        );
    }
}
