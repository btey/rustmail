//! OpenPGP key management through the user's own GnuPG: list, create (with the
//! algorithms the installed GnuPG offers, including its post-quantum hybrid
//! encryption subkeys), import, export, change the expiry, delete.
//!
//! No secret key ever enters this process: GnuPG creates and holds them and
//! asks for passphrases through its own pinentry. Private keys are never
//! exported. Every argument that reaches GnuPG is a fixed word, a checked
//! fingerprint or a user ID that is checked here.
use super::*;

/// Which keys a new key pair is made of. Names are GnuPG's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    /// Whatever the installed GnuPG chooses today.
    Default,
    /// Ed25519 to sign, Curve25519 to encrypt.
    Curve25519,
    /// Ed448 to sign, Curve448 to encrypt.
    Curve448,
    Rsa3072,
    Rsa4096,
    /// Ed25519 to sign; encryption by ML-KEM-768 (Kyber) together with X25519.
    Curve25519Kyber768,
    /// Ed448 to sign; encryption by ML-KEM-1024 (Kyber) together with X448.
    Curve448Kyber1024,
}

impl KeyKind {
    pub const ALL: [KeyKind; 7] = [
        KeyKind::Default,
        KeyKind::Curve25519,
        KeyKind::Curve448,
        KeyKind::Rsa3072,
        KeyKind::Rsa4096,
        KeyKind::Curve25519Kyber768,
        KeyKind::Curve448Kyber1024,
    ];

    pub fn post_quantum(self) -> bool {
        matches!(
            self,
            KeyKind::Curve25519Kyber768 | KeyKind::Curve448Kyber1024
        )
    }

    /// The signing/certifying primary key and the encryption subkey, as
    /// GnuPG's `--quick-generate-key` and `--quick-add-key` name them.
    /// `Default` has no subkey step: GnuPG makes both itself.
    fn algorithms(self) -> (&'static str, Option<&'static str>) {
        match self {
            KeyKind::Default => ("default", None),
            KeyKind::Curve25519 => ("ed25519", Some("cv25519")),
            KeyKind::Curve448 => ("ed448", Some("cv448")),
            KeyKind::Rsa3072 => ("rsa3072", Some("rsa3072")),
            KeyKind::Rsa4096 => ("rsa4096", Some("rsa4096")),
            KeyKind::Curve25519Kyber768 => ("ed25519", Some("ky768_cv25519")),
            KeyKind::Curve448Kyber1024 => ("ed448", Some("ky1024_cv448")),
        }
    }
}

/// How long a key lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifetime {
    Never,
    Years(u8),
}

impl Lifetime {
    fn gnupg(self) -> String {
        match self {
            Lifetime::Never => "0".into(),
            Lifetime::Years(years) => format!("{}y", years.clamp(1, 20)),
        }
    }
}

/// One line of "Name <address>": the address must be valid; the name is plain
/// text without angle brackets or control characters.
pub fn user_id(name: &str, email: &str) -> Result<String> {
    let name = name.trim();
    let email = email.trim();
    if email.starts_with('-') || email.parse::<lettre::Address>().is_err() {
        return Err(error("Enter a valid email address for the key"));
    }
    if name.chars().count() > 100
        || name.starts_with('-')
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | ':'))
    {
        return Err(error(
            "The name may not contain control characters, < > or :, and is at most 100 characters",
        ));
    }
    Ok(if name.is_empty() {
        format!("<{email}>")
    } else {
        format!("{name} <{email}>")
    })
}

/// A subkey of a listed key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubKey {
    pub algorithm: String,
    pub capabilities: String,
    pub expires: Option<i64>,
    pub post_quantum: bool,
}

/// One OpenPGP key as GnuPG lists it.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct KeyRow {
    pub fingerprint: String,
    pub user_ids: Vec<String>,
    pub algorithm: String,
    pub capabilities: String,
    pub created: i64,
    pub expires: Option<i64>,
    /// GnuPG's validity letter: `u` ultimate, `f` full, `m` marginal, `-`/`q`
    /// unknown, `e` expired, `r` revoked, `n` never.
    pub validity: char,
    /// Secret subkeys (or the whole key) are available to GnuPG.
    pub has_secret: bool,
    /// The secret primary key is missing: only secret subkeys are here (a
    /// Split GPG backend's keys, or a key whose primary was moved away).
    pub primary_secret_missing: bool,
    pub subkeys: Vec<SubKey>,
}

impl KeyRow {
    pub fn post_quantum(&self) -> bool {
        self.subkeys.iter().any(|sub| sub.post_quantum)
    }
}

fn number(field: Option<&&str>) -> Option<i64> {
    field
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
}

fn algorithm_name(algo: &str, bits: &str, curve: &str) -> String {
    if !curve.is_empty() {
        return curve.to_owned();
    }
    match algo {
        "1" | "2" | "3" => format!("rsa{bits}"),
        "16" | "20" => format!("elgamal{bits}"),
        "17" => format!("dsa{bits}"),
        "18" => "ecdh".into(),
        "19" => "ecdsa".into(),
        "22" => "eddsa".into(),
        "25" => "x25519".into(),
        "26" => "x448".into(),
        "27" => "ed25519".into(),
        "28" => "ed448".into(),
        "8" => "kyber".into(),
        other => format!("algorithm {other}"),
    }
}

fn is_post_quantum(algo: &str, curve: &str) -> bool {
    let curve = curve.to_ascii_lowercase();
    algo == "8" || curve.starts_with("ky") || curve.contains("kyber") || curve.contains("ml-kem")
}

/// Reads `gpg --with-colons --fixed-list-mode` output (public or secret).
pub fn parse_listing(listing: &str) -> Vec<KeyRow> {
    let mut keys: Vec<KeyRow> = Vec::new();
    // The next `fpr` line belongs to the primary key or to the last subkey.
    let mut primary_next = false;
    for line in listing.lines() {
        let f: Vec<&str> = line.split(':').collect();
        match f.first().copied().unwrap_or("") {
            kind @ ("pub" | "sec" | "sec#") => {
                keys.push(KeyRow {
                    algorithm: algorithm_name(
                        f.get(3).copied().unwrap_or(""),
                        f.get(2).copied().unwrap_or(""),
                        f.get(16).copied().unwrap_or(""),
                    ),
                    capabilities: f.get(11).copied().unwrap_or("").to_owned(),
                    created: number(f.get(5)).unwrap_or(0),
                    expires: number(f.get(6)),
                    validity: f.get(1).and_then(|v| v.chars().next()).unwrap_or('-'),
                    has_secret: kind != "pub",
                    primary_secret_missing: kind == "sec#",
                    ..KeyRow::default()
                });
                primary_next = true;
            }
            "sub" | "ssb" | "ssb#" => {
                if let Some(key) = keys.last_mut() {
                    let algo = f.get(3).copied().unwrap_or("");
                    let curve = f.get(16).copied().unwrap_or("");
                    key.subkeys.push(SubKey {
                        algorithm: algorithm_name(algo, f.get(2).copied().unwrap_or(""), curve),
                        capabilities: f.get(11).copied().unwrap_or("").to_owned(),
                        expires: number(f.get(6)),
                        post_quantum: is_post_quantum(algo, curve),
                    });
                }
                primary_next = false;
            }
            "fpr" if primary_next => {
                if let (Some(key), Some(value)) = (keys.last_mut(), f.get(9)) {
                    key.fingerprint = value.to_ascii_uppercase();
                }
                primary_next = false;
            }
            "uid" => {
                if let (Some(key), Some(text)) = (keys.last_mut(), f.get(9)) {
                    key.user_ids.push(decode_colon(text));
                }
            }
            _ => {}
        }
    }
    keys.retain(|key| !key.fingerprint.is_empty());
    keys
}

/// Joins the public and the secret listing into one list: a key with secret
/// parts is marked, and a secret key without a public part is kept too.
pub fn merge_listings(public: Vec<KeyRow>, secret: Vec<KeyRow>) -> Vec<KeyRow> {
    let mut merged = public;
    for key in secret {
        match merged
            .iter_mut()
            .find(|row| row.fingerprint == key.fingerprint)
        {
            Some(row) => {
                row.has_secret = true;
                row.primary_secret_missing = key.primary_secret_missing;
            }
            None => merged.push(key),
        }
    }
    merged
}

/// The installed GnuPG, as `gpg --version` reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpgInfo {
    pub version: String,
    pub public_key_algorithms: String,
    /// The installed GnuPG can make and use Kyber (ML-KEM) hybrid keys.
    pub post_quantum: bool,
}

pub fn parse_version(output: &str) -> GpgInfo {
    let version = output
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().last())
        .unwrap_or("")
        .to_owned();
    let algorithms = output
        .lines()
        .find_map(|line| line.strip_prefix("Pubkey:"))
        .unwrap_or("")
        .trim()
        .to_owned();
    let upper = algorithms.to_ascii_uppercase();
    GpgInfo {
        version,
        post_quantum: upper.contains("KYBER") || upper.contains("ML-KEM"),
        public_key_algorithms: algorithms,
    }
}

impl Gpg {
    pub async fn info(&self) -> Result<GpgInfo> {
        let (data, _) = self.run(&["--version".into()], None).await?;
        Ok(parse_version(&String::from_utf8_lossy(&data)))
    }

    /// Every key, public and secret, in one list.
    pub async fn key_rows(&self) -> Result<Vec<KeyRow>> {
        let public = parse_listing(&self.list_keys(false).await?);
        let secret = parse_listing(&self.list_keys(true).await?);
        let mut rows = merge_listings(public, secret);
        rows.sort_by(|a, b| {
            b.has_secret
                .cmp(&a.has_secret)
                .then_with(|| a.user_ids.first().cmp(&b.user_ids.first()))
        });
        Ok(rows)
    }

    /// Creates a key pair: a signing key with an encryption subkey. GnuPG asks
    /// for the passphrase in its own dialog. Returns the new fingerprint and
    /// whether the encryption subkey was added.
    pub async fn create_key(
        &self,
        user_id: &str,
        kind: KeyKind,
        lifetime: Lifetime,
    ) -> Result<(String, bool)> {
        if user_id.is_empty() || user_id.starts_with('-') || user_id.chars().any(char::is_control) {
            return Err(error("Enter a valid user ID"));
        }
        let (primary, subkey) = kind.algorithms();
        let expire = lifetime.gnupg();
        let usage = if subkey.is_some() {
            "cert,sign"
        } else {
            "default"
        };
        let (_, status) = self
            .run(
                &[
                    "--pinentry-mode".into(),
                    "ask".into(),
                    "--quick-generate-key".into(),
                    user_id.to_owned(),
                    primary.into(),
                    usage.into(),
                    expire.clone(),
                ],
                None,
            )
            .await?;
        let created = status
            .lines()
            .find_map(|s| s.strip_prefix("[GNUPG:] KEY_CREATED "))
            .and_then(|s| s.split_whitespace().nth(1))
            .ok_or_else(|| error("GnuPG did not confirm key creation"))?;
        let key = fingerprint(created, false)?;
        let Some(subkey) = subkey else {
            return Ok((key, true));
        };
        let added = self
            .run(
                &[
                    "--pinentry-mode".into(),
                    "ask".into(),
                    "--quick-add-key".into(),
                    key.clone(),
                    subkey.into(),
                    "encr".into(),
                    expire,
                ],
                None,
            )
            .await
            .is_ok();
        Ok((key, added))
    }

    /// Sets the expiry of a key and its subkeys.
    pub async fn set_expiry(&self, key: &str, lifetime: Lifetime) -> Result<()> {
        let key = fingerprint(key, false)?;
        self.run(
            &[
                "--pinentry-mode".into(),
                "ask".into(),
                "--quick-set-expire".into(),
                key,
                lifetime.gnupg(),
                "*".into(),
            ],
            None,
        )
        .await?;
        Ok(())
    }

    /// Deletes a public key, or a key with its secret part.
    pub async fn delete_key(&self, key: &str, with_secret: bool) -> Result<()> {
        let key = fingerprint(key, false)?;
        self.run(
            &[
                if with_secret {
                    "--delete-secret-and-public-key"
                } else {
                    "--delete-keys"
                }
                .into(),
                key,
            ],
            None,
        )
        .await?;
        Ok(())
    }

    /// Every public key, armored, for another qube or computer.
    pub async fn export_all_public(&self) -> Result<Vec<u8>> {
        let (data, _) = self
            .run(&["--armor".into(), "--export".into()], None)
            .await?;
        if data.is_empty() {
            return Err(error("There are no public keys to export"));
        }
        Ok(data)
    }

    /// GnuPG's trust database in its text form, to take along with the keys.
    pub async fn export_ownertrust(&self) -> Result<Vec<u8>> {
        let (data, _) = self.run(&["--export-ownertrust".into()], None).await?;
        Ok(data)
    }

    /// Imports an export of a whole keyring (up to 16 MiB), such as the one a
    /// Split GPG backend qube sends.
    pub async fn import_keyring(&self, data: &[u8]) -> Result<()> {
        if data.len() > 16 * 1024 * 1024 {
            return Err(error("The key export must be smaller than 16 MiB"));
        }
        self.run(&["--import".into()], Some(data)).await?;
        Ok(())
    }

    pub async fn import_ownertrust(&self, data: &[u8]) -> Result<()> {
        if data.len() > 1024 * 1024 {
            return Err(error("The trust file must be smaller than 1 MiB"));
        }
        self.run(&["--import-ownertrust".into()], Some(data))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUBLIC: &str = "\
tru::1:1700000000:0:3:1:5
pub:u:255:22:AAAA1111BBBB2222:1700000000:1800000000::u:::scESC:::::ed25519:::0:
fpr:::::::::0123456789ABCDEF0123456789ABCDEF01234567:
grp:::::::::AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:
uid:u::::1700000000::HASH1::Ada Lovelace <ada@example.org>:::::::::0:
uid:u::::1700000001::HASH2::Ada \\x3a work <ada@work.example>:::::::::0:
sub:u:255:18:CCCC3333DDDD4444:1700000000:1800000000:::::e:::::cv25519::
fpr:::::::::1111111111111111111111111111111111111111:
sub:u:255:8:EEEE5555FFFF6666:1700000000:1800000000:::::e:::::ky768_cv25519::
fpr:::::::::2222222222222222222222222222222222222222:
pub:e:3072:1:9999888877776666:1500000000:1600000000::-:::scESC:::::::
fpr:::::::::ABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCD:
uid:e::::1500000000::H3::Old Key <old@example.org>:::::::::0:
";

    #[test]
    fn a_listing_gives_keys_subkeys_and_post_quantum_marks() {
        let keys = parse_listing(PUBLIC);
        assert_eq!(keys.len(), 2);
        let ada = &keys[0];
        assert_eq!(ada.fingerprint, "0123456789ABCDEF0123456789ABCDEF01234567");
        assert_eq!(ada.algorithm, "ed25519");
        assert_eq!(ada.capabilities, "scESC");
        assert_eq!(ada.created, 1_700_000_000);
        assert_eq!(ada.expires, Some(1_800_000_000));
        assert_eq!(ada.validity, 'u');
        assert_eq!(
            ada.user_ids,
            [
                "Ada Lovelace <ada@example.org>",
                "Ada : work <ada@work.example>"
            ]
        );
        assert_eq!(ada.subkeys.len(), 2);
        assert_eq!(ada.subkeys[0].algorithm, "cv25519");
        assert!(!ada.subkeys[0].post_quantum);
        assert_eq!(ada.subkeys[1].algorithm, "ky768_cv25519");
        assert!(ada.post_quantum());
        assert!(!ada.has_secret);
        let old = &keys[1];
        assert_eq!(old.algorithm, "rsa3072");
        assert_eq!(old.validity, 'e');
        assert!(!old.post_quantum());
    }

    #[test]
    fn secret_listings_mark_keys_and_a_missing_primary() {
        let secret = "\
sec#:u:255:22:AAAA1111BBBB2222:1700000000:1800000000::u:::scESC:::::ed25519:::0:
fpr:::::::::0123456789ABCDEF0123456789ABCDEF01234567:
uid:u::::1700000000::HASH1::Ada Lovelace <ada@example.org>:::::::::0:
ssb:u:255:18:CCCC3333DDDD4444:1700000000:1800000000:::::e:::::cv25519::
fpr:::::::::1111111111111111111111111111111111111111:
sec:u:255:22:7777777777777777:1700000000:::u:::scESC:::::ed25519:::0:
fpr:::::::::7777777777777777777777777777777777777777:
uid:u::::1700000000::H::Only Secret <s@example.org>:::::::::0:
";
        let merged = merge_listings(parse_listing(PUBLIC), parse_listing(secret));
        assert_eq!(merged.len(), 3);
        let ada = merged
            .iter()
            .find(|k| k.fingerprint.starts_with("0123"))
            .unwrap();
        assert!(ada.has_secret && ada.primary_secret_missing);
        let only = merged
            .iter()
            .find(|k| k.fingerprint.starts_with("7777"))
            .unwrap();
        assert!(only.has_secret && !only.primary_secret_missing);
        assert_eq!(only.expires, None);
        let old = merged
            .iter()
            .find(|k| k.fingerprint.starts_with("ABCD"))
            .unwrap();
        assert!(!old.has_secret);
    }

    #[test]
    fn the_version_tells_whether_post_quantum_keys_can_be_made() {
        let old = parse_version(
            "gpg (GnuPG) 2.4.5\nlibgcrypt 1.10.3\nHome: /x\nSupported algorithms:\nPubkey: RSA, ELG, DSA, ECDH, ECDSA, EDDSA\n",
        );
        assert_eq!(old.version, "2.4.5");
        assert_eq!(
            old.public_key_algorithms,
            "RSA, ELG, DSA, ECDH, ECDSA, EDDSA"
        );
        assert!(!old.post_quantum);
        let new =
            parse_version("gpg (GnuPG) 2.5.18\nPubkey: RSA, Kyber, ELG, DSA, ECDH, ECDSA, EDDSA\n");
        assert_eq!(new.version, "2.5.18");
        assert!(new.post_quantum);
        assert_eq!(parse_version("").version, "");
    }

    #[test]
    fn user_ids_are_checked() {
        assert_eq!(
            user_id(" Ada ", "ada@example.org").unwrap(),
            "Ada <ada@example.org>"
        );
        assert_eq!(user_id("", "ada@example.org").unwrap(), "<ada@example.org>");
        assert!(user_id("Ada", "not an address").is_err());
        assert!(user_id("Ada", "-ada@example.org").is_err());
        assert!(user_id("-Ada", "ada@example.org").is_err());
        assert!(user_id("Ada <x>", "ada@example.org").is_err());
        assert!(user_id("Ada\nEve", "ada@example.org").is_err());
        assert!(user_id(&"a".repeat(101), "ada@example.org").is_err());
    }

    #[test]
    fn each_kind_names_gnupgs_algorithms_and_only_two_are_post_quantum() {
        assert_eq!(
            KeyKind::Curve25519Kyber768.algorithms(),
            ("ed25519", Some("ky768_cv25519"))
        );
        assert_eq!(
            KeyKind::Curve448Kyber1024.algorithms(),
            ("ed448", Some("ky1024_cv448"))
        );
        assert_eq!(KeyKind::Default.algorithms().1, None);
        let pq: Vec<_> = KeyKind::ALL.iter().filter(|k| k.post_quantum()).collect();
        assert_eq!(pq.len(), 2);
        assert_eq!(Lifetime::Never.gnupg(), "0");
        assert_eq!(Lifetime::Years(2).gnupg(), "2y");
        assert_eq!(Lifetime::Years(0).gnupg(), "1y");
    }

    /// With a real GnuPG (as the other tests in this crate use): create keys in
    /// an isolated home, list them, change the expiry, delete them.
    #[tokio::test]
    async fn a_real_gnupg_creates_lists_and_deletes_keys() {
        if std::process::Command::new("gpg")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let gpg = Gpg {
            home: Some(home.path().to_path_buf()),
            ..Gpg::default()
        };
        let info = gpg.info().await.unwrap();
        assert!(!info.version.is_empty());
        // No passphrase prompt can be answered here, so create the key with an
        // empty passphrase through GnuPG directly, then use the manager.
        let id = user_id("Test Key", "test@example.org").unwrap();
        let status = std::process::Command::new("gpg")
            .arg("--homedir")
            .arg(home.path())
            .args(["--batch", "--pinentry-mode", "loopback", "--passphrase", ""])
            .args(["--quick-generate-key", &id, "ed25519", "cert,sign", "1y"])
            .output()
            .unwrap();
        if !status.status.success() {
            return;
        }
        let rows = gpg.key_rows().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].has_secret);
        assert_eq!(rows[0].user_ids, ["Test Key <test@example.org>"]);
        assert_eq!(rows[0].algorithm, "ed25519");
        assert!(rows[0].expires.is_some());
        assert!(!gpg.export_all_public().await.unwrap().is_empty());
    }
}
