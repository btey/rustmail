//! OpenPGP key management through the user's own GnuPG: list, create (with the
//! algorithms the installed GnuPG offers, including its post-quantum hybrid
//! encryption subkeys), import, export, change the expiry, delete.
//!
//! GnuPG creates and holds private keys. The manager passes a passphrase typed
//! in Rustmail on standard input; without one GnuPG uses its own pinentry.
//! Explicit private backups go directly to restricted files.
//! Every argument that reaches GnuPG is a fixed word, a checked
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
    Months(u16),
    Days(u32),
    Date(chrono::NaiveDate),
}

impl Lifetime {
    fn gnupg(self) -> String {
        match self {
            Lifetime::Never => "0".into(),
            Lifetime::Years(years) => format!("{}y", years.clamp(1, 100)),
            Lifetime::Months(months) => format!("{months}m"),
            Lifetime::Days(days) => format!("{days}d"),
            Lifetime::Date(date) => date.format("%Y-%m-%d").to_string(),
        }
    }

    fn checked(self) -> Result<String> {
        let value = self.gnupg();
        Self::parse(&value)?;
        Ok(value)
    }

    /// A preset or a bounded duration/date, never an arbitrary GnuPG argument.
    pub fn parse(value: &str) -> Result<Self> {
        let value = value.trim();
        if !value.is_ascii() {
            return Err(error(
                "Use an expiry date as YYYY-MM-DD or an ASCII duration",
            ));
        }
        if value == "0" {
            return Ok(Self::Never);
        }
        if value.len() == 10 && value.as_bytes().get(4) == Some(&b'-') {
            let date = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .map_err(|_| error("Enter a valid expiry date as YYYY-MM-DD"))?;
            if date <= chrono::Utc::now().date_naive() {
                return Err(error("The expiry date must be in the future"));
            }
            return Ok(Self::Date(date));
        }
        let (number, unit) = value.split_at(value.len().saturating_sub(1));
        let number = number
            .parse::<u32>()
            .map_err(|_| error("Choose an expiry date or a positive duration"))?;
        match (unit, number) {
            ("d", 1..=36_500) => Ok(Self::Days(number)),
            ("m", 1..=1_200) => Ok(Self::Months(number as u16)),
            ("y", 1..=100) => Ok(Self::Years(number as u8)),
            _ => Err(error("Use 1–36500 days, 1–1200 months, or 1–100 years")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAlgorithm {
    Default,
    Ed25519,
    Ed448,
    X25519,
    X448,
    Rsa2048,
    Rsa3072,
    Rsa4096,
    NistP256,
    NistP384,
    NistP521,
    BrainpoolP256,
    BrainpoolP384,
    BrainpoolP512,
    Secp256k1,
    MlKem768,
    MlKem1024,
}

impl KeyAlgorithm {
    pub const ALL: [Self; 17] = [
        Self::Default,
        Self::Ed25519,
        Self::Ed448,
        Self::X25519,
        Self::X448,
        Self::Rsa2048,
        Self::Rsa3072,
        Self::Rsa4096,
        Self::NistP256,
        Self::NistP384,
        Self::NistP521,
        Self::BrainpoolP256,
        Self::BrainpoolP384,
        Self::BrainpoolP512,
        Self::Secp256k1,
        Self::MlKem768,
        Self::MlKem1024,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Ed25519 => "ed25519",
            Self::Ed448 => "ed448",
            Self::X25519 => "cv25519",
            Self::X448 => "cv448",
            Self::Rsa2048 => "rsa2048",
            Self::Rsa3072 => "rsa3072",
            Self::Rsa4096 => "rsa4096",
            Self::NistP256 => "nistp256",
            Self::NistP384 => "nistp384",
            Self::NistP521 => "nistp521",
            Self::BrainpoolP256 => "brainpoolP256r1",
            Self::BrainpoolP384 => "brainpoolP384r1",
            Self::BrainpoolP512 => "brainpoolP512r1",
            Self::Secp256k1 => "secp256k1",
            Self::MlKem768 => "ky768_cv25519",
            Self::MlKem1024 => "ky1024_cv448",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "GnuPG",
            Self::Ed25519 => "Ed25519",
            Self::Ed448 => "Ed448",
            Self::X25519 => "X25519",
            Self::X448 => "X448",
            Self::Rsa2048 => "RSA 2048",
            Self::Rsa3072 => "RSA 3072",
            Self::Rsa4096 => "RSA 4096",
            Self::NistP256 => "NIST P-256",
            Self::NistP384 => "NIST P-384",
            Self::NistP521 => "NIST P-521",
            Self::BrainpoolP256 => "Brainpool P-256",
            Self::BrainpoolP384 => "Brainpool P-384",
            Self::BrainpoolP512 => "Brainpool P-512",
            Self::Secp256k1 => "secp256k1",
            Self::MlKem768 => "ML-KEM-768 + X25519",
            Self::MlKem1024 => "ML-KEM-1024 + X448",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|a| a.id() == value)
            .ok_or_else(|| error("Choose a supported key algorithm"))
    }

    pub fn can_sign(self) -> bool {
        !matches!(
            self,
            Self::X25519 | Self::X448 | Self::MlKem768 | Self::MlKem1024
        )
    }

    pub fn can_encrypt(self) -> bool {
        !matches!(self, Self::Ed25519 | Self::Ed448)
    }

    pub fn rsa(self) -> bool {
        matches!(self, Self::Rsa2048 | Self::Rsa3072 | Self::Rsa4096)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyUsage {
    pub sign: bool,
    pub encrypt: bool,
    pub authenticate: bool,
}

impl KeyUsage {
    fn gnupg(self, algorithm: KeyAlgorithm) -> Result<String> {
        if !(self.sign || self.encrypt || self.authenticate) {
            return Err(error("Select at least one subkey capability"));
        }
        if ((self.sign || self.authenticate) && !algorithm.can_sign())
            || (self.encrypt && !algorithm.can_encrypt())
            || (self.encrypt && (self.sign || self.authenticate) && !algorithm.rsa())
        {
            return Err(error(
                "The selected algorithm cannot combine these capabilities",
            ));
        }
        Ok([
            (self.sign, "sign"),
            (self.encrypt, "encr"),
            (self.authenticate, "auth"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect::<Vec<_>>()
        .join(","))
    }
}

#[derive(Clone, Debug)]
pub struct KeyCreationOptions {
    pub user_id: String,
    pub primary: KeyAlgorithm,
    pub signing: bool,
    pub encryption: Option<KeyAlgorithm>,
    pub lifetime: Lifetime,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyCreationOutcome {
    Complete { fingerprint: String },
    Partial { fingerprint: String, error: String },
}

/// Names, comments and addresses become one checked OpenPGP identity.
pub fn key_identity(name: &str, email: &str, comment: &str) -> Result<String> {
    let (name, email, comment) = (name.trim(), email.trim(), comment.trim());
    if name.is_empty() && email.is_empty() {
        return Err(error("Enter a name or email address for the key"));
    }
    if (!email.is_empty() && (email.starts_with('-') || email.parse::<lettre::Address>().is_err()))
        || name.starts_with('-')
        || name.chars().count() > 100
        || comment.chars().count() > 200
        || name
            .chars()
            .chain(comment.chars())
            .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '(' | ')'))
    {
        return Err(error(
            "Enter a valid identity without control characters or angle brackets",
        ));
    }
    let mut parts = Vec::new();
    if !name.is_empty() {
        parts.push(name.to_owned());
    }
    if !comment.is_empty() {
        parts.push(format!("({comment})"));
    }
    if !email.is_empty() {
        parts.push(format!("<{email}>"));
    }
    checked_user_id(&parts.join(" "))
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubKey {
    pub fingerprint: String,
    pub algorithm: String,
    pub capabilities: String,
    pub created: i64,
    pub expires: Option<i64>,
    pub validity: char,
    pub has_secret: bool,
    pub secret_missing: bool,
    pub hardware: bool,
    pub post_quantum: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyIdentity {
    pub value: String,
    pub validity: char,
}

/// One OpenPGP key as GnuPG lists it.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct KeyRow {
    pub fingerprint: String,
    pub user_ids: Vec<String>,
    pub identities: Vec<KeyIdentity>,
    pub algorithm: String,
    pub capabilities: String,
    pub created: i64,
    pub expires: Option<i64>,
    /// GnuPG's validity letter: `u` ultimate, `f` full, `m` marginal, `-`/`q`
    /// unknown, `e` expired, `r` revoked, `n` never.
    pub validity: char,
    /// GnuPG's owner-trust letter: `u` ultimate, `f` full, `m` marginal,
    /// `n` never, `-`/`q` not set.
    pub owner_trust: char,
    /// Secret subkeys (or the whole key) are available to GnuPG.
    pub has_secret: bool,
    /// The secret primary key is missing: only secret subkeys are here (a
    /// Split GPG backend's keys, or a key whose primary was moved away).
    pub primary_secret_missing: bool,
    pub hardware: bool,
    pub subkeys: Vec<SubKey>,
}

impl KeyRow {
    pub fn post_quantum(&self) -> bool {
        self.subkeys.iter().any(|sub| sub.post_quantum)
    }

    pub fn can_sign(&self, now: i64) -> bool {
        self.usable_signing(now, true)
    }

    /// Split GPG clients can select public signing keys; the backend checks secrets at use.
    pub fn signing_capable(&self, now: i64) -> bool {
        self.usable_signing(now, false)
    }

    fn usable_signing(&self, now: i64, need_secret: bool) -> bool {
        if matches!(self.validity, 'r' | 'd' | 'e') || self.expires.is_some_and(|t| t <= now) {
            return false;
        }
        ((!need_secret || (self.has_secret && !self.primary_secret_missing))
            && self.capabilities.contains('s'))
            || self.subkeys.iter().any(|sub| {
                (!need_secret || (sub.has_secret && !sub.secret_missing))
                    && sub.capabilities.contains('s')
                    && !matches!(sub.validity, 'r' | 'd' | 'e')
                    && sub.expires.is_none_or(|t| t > now)
            })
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
                    owner_trust: f.get(8).and_then(|v| v.chars().next()).unwrap_or('-'),
                    has_secret: kind != "pub",
                    primary_secret_missing: kind == "sec#" || f.get(14) == Some(&"#"),
                    hardware: kind != "pub"
                        && f.get(14)
                            .is_some_and(|s| !s.is_empty() && *s != "+" && *s != "#"),
                    ..KeyRow::default()
                });
                primary_next = true;
            }
            kind @ ("sub" | "ssb" | "ssb#") => {
                if let Some(key) = keys.last_mut() {
                    let algo = f.get(3).copied().unwrap_or("");
                    let curve = f.get(16).copied().unwrap_or("");
                    key.subkeys.push(SubKey {
                        algorithm: algorithm_name(algo, f.get(2).copied().unwrap_or(""), curve),
                        capabilities: f.get(11).copied().unwrap_or("").to_owned(),
                        created: number(f.get(5)).unwrap_or(0),
                        expires: number(f.get(6)),
                        validity: f.get(1).and_then(|v| v.chars().next()).unwrap_or('-'),
                        has_secret: kind != "sub",
                        secret_missing: kind == "ssb#" || f.get(14) == Some(&"#"),
                        hardware: kind != "sub"
                            && f.get(14)
                                .is_some_and(|s| !s.is_empty() && *s != "+" && *s != "#"),
                        post_quantum: is_post_quantum(algo, curve),
                        ..SubKey::default()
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
                    let value = decode_colon(text);
                    key.user_ids.push(value.clone());
                    key.identities.push(KeyIdentity {
                        value,
                        validity: f.get(1).and_then(|v| v.chars().next()).unwrap_or('-'),
                    });
                }
            }
            "fpr" => {
                if let (Some(sub), Some(value)) =
                    (keys.last_mut().and_then(|k| k.subkeys.last_mut()), f.get(9))
                {
                    sub.fingerprint = value.to_ascii_uppercase();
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
                row.hardware = key.hardware;
                for sub in key.subkeys {
                    if let Some(public) = row
                        .subkeys
                        .iter_mut()
                        .find(|s| s.fingerprint == sub.fingerprint)
                    {
                        public.has_secret = sub.has_secret;
                        public.secret_missing = sub.secret_missing;
                        public.hardware = sub.hardware;
                    } else {
                        row.subkeys.push(sub);
                    }
                }
            }
            None => merged.push(key),
        }
    }
    merged
}

fn checked_user_id(user_id: &str) -> Result<String> {
    if user_id.is_empty()
        || user_id.len() > 400
        || user_id.starts_with('-')
        || user_id.chars().any(char::is_control)
    {
        return Err(error("Enter a valid user ID"));
    }
    Ok(user_id.to_owned())
}

/// How far the user trusts the owner of a key to certify other keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerTrust {
    Unknown,
    Never,
    Marginal,
    Full,
    Ultimate,
}

impl OwnerTrust {
    /// The order of the choices in the menu.
    pub fn from_index(index: i32) -> Option<Self> {
        Some(match index {
            0 => Self::Unknown,
            1 => Self::Never,
            2 => Self::Marginal,
            3 => Self::Full,
            4 => Self::Ultimate,
            _ => return None,
        })
    }

    /// The number GnuPG's ownertrust file uses.
    fn level(self) -> u8 {
        match self {
            Self::Unknown => 2,
            Self::Never => 3,
            Self::Marginal => 4,
            Self::Full => 5,
            Self::Ultimate => 6,
        }
    }

    pub fn from_letter(letter: char) -> Self {
        match letter {
            'u' => Self::Ultimate,
            'f' => Self::Full,
            'm' => Self::Marginal,
            'n' => Self::Never,
            _ => Self::Unknown,
        }
    }
}

/// The key server used when none is typed. Only `hkps://` is accepted, so a
/// lookup is never sent in the clear.
pub const DEFAULT_KEYSERVER: &str = "hkps://keys.openpgp.org";

/// `hkps://host[:port]` with a plain host name: no user name, path or query.
pub fn keyserver(value: &str) -> Result<String> {
    let value = value.trim();
    let value = if value.is_empty() {
        DEFAULT_KEYSERVER
    } else {
        value
    };
    let host = value
        .strip_prefix("hkps://")
        .ok_or_else(|| error("The key server must start with hkps://"))?;
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    let name_ok = !name.is_empty()
        && name.len() <= 253
        && !name.starts_with(['-', '.'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    let port_ok = port.is_none_or(|p| {
        !p.is_empty() && p.len() <= 5 && p.chars().all(|c| c.is_ascii_digit()) && p != "0"
    });
    if !name_ok || !port_ok {
        return Err(error(
            "Enter the key server as hkps://host or hkps://host:port",
        ));
    }
    Ok(value.to_owned())
}

/// What to look for online: an email address (found by WKD, then the key
/// server) or a fingerprint or long key ID (found on the key server).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    Email(String),
    Fingerprint(String),
}

pub fn lookup(query: &str) -> Result<Lookup> {
    let query = query.trim();
    let hex = query.strip_prefix("0x").unwrap_or(query);
    let spaced: String = hex.split_whitespace().collect();
    if matches!(spaced.len(), 16 | 32 | 40 | 64) && spaced.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(Lookup::Fingerprint(spaced.to_ascii_uppercase()));
    }
    if !query.starts_with('-')
        && !query.chars().any(|c| c.is_whitespace() || c.is_control())
        && query.parse::<lettre::Address>().is_ok()
    {
        return Ok(Lookup::Email(query.to_owned()));
    }
    Err(error("Enter an email address or a key fingerprint"))
}

/// Installed GnuPG's advertised version and key-generation capabilities.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpgInfo {
    pub version: String,
    pub public_key_algorithms: String,
    /// The installed GnuPG can make and use Kyber (ML-KEM) hybrid keys.
    pub post_quantum: bool,
    pub curves: Vec<String>,
}

impl GpgInfo {
    pub fn supports(&self, algorithm: KeyAlgorithm) -> bool {
        match algorithm {
            KeyAlgorithm::Default => !self.public_key_algorithms.is_empty(),
            a if a.rsa() => self
                .public_key_algorithms
                .split(',')
                .any(|s| s.trim() == "RSA"),
            KeyAlgorithm::MlKem768 => {
                self.post_quantum && self.curves.iter().any(|s| s == "cv25519")
            }
            KeyAlgorithm::MlKem1024 => {
                self.post_quantum && self.curves.iter().any(|s| s == "cv448")
            }
            a => self.curves.iter().any(|s| s.eq_ignore_ascii_case(a.id())),
        }
    }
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
        curves: Vec::new(),
    }
}

fn local_management() -> Result<()> {
    if split_gpg::role() == split_gpg::Role::Client {
        return Err(error("Manage private keys in the Split GPG backend qube"));
    }
    Ok(())
}

fn revocation_arguments(key: &str) -> Result<Vec<String>> {
    Ok(vec![
        "--pinentry-mode".into(),
        "ask".into(),
        "--no-batch".into(),
        "--no-tty".into(),
        "--command-fd".into(),
        "0".into(),
        "--armor".into(),
        "--gen-revoke".into(),
        fingerprint(key, false)?,
    ])
}

impl Gpg {
    pub async fn info(&self) -> Result<GpgInfo> {
        if split_gpg::role() == split_gpg::Role::Client {
            let (data, _) = self.run(&["--version".into()], None).await?;
            let info = parse_version(&String::from_utf8_lossy(&data));
            if info.version.is_empty() {
                return Err(error("GnuPG did not report its version"));
            }
            return Ok(info);
        }
        let (data, _) = self
            .run(&["--with-colons".into(), "--list-config".into()], None)
            .await?;
        let data = String::from_utf8_lossy(&data);
        let field = |name: &str| data.lines().find_map(|line| line.strip_prefix(name));
        let version = field("cfg:version:")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| error("GnuPG did not report its version"))?;
        let algorithms = field("cfg:pubkeyname:")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| error("GnuPG did not report its supported algorithms"))?;
        let upper = algorithms.to_ascii_uppercase();
        Ok(GpgInfo {
            version: version.to_owned(),
            public_key_algorithms: algorithms.split(';').collect::<Vec<_>>().join(", "),
            post_quantum: upper.contains("KYBER") || upper.contains("ML-KEM"),
            curves: field("cfg:curve:")
                .unwrap_or("")
                .split(';')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
        })
    }

    pub async fn create_key_with_options(
        &self,
        options: &KeyCreationOptions,
    ) -> Result<KeyCreationOutcome> {
        local_management()?;
        let expiry = options.lifetime.checked()?;
        let id = checked_user_id(&options.user_id)?;
        let info = self.info().await?;
        if !options.primary.can_sign()
            || !info.supports(options.primary)
            || options
                .encryption
                .is_some_and(|a| !a.can_encrypt() || !info.supports(a))
        {
            return Err(error(
                "The installed GnuPG cannot create the selected algorithms",
            ));
        }
        let (_, status) = self
            .run(
                &[
                    "--pinentry-mode".into(),
                    "ask".into(),
                    "--quick-generate-key".into(),
                    id,
                    options.primary.id().into(),
                    if options.signing { "cert,sign" } else { "cert" }.into(),
                    expiry,
                ],
                None,
            )
            .await?;
        let created = status
            .lines()
            .find_map(|s| s.strip_prefix("[GNUPG:] KEY_CREATED "))
            .and_then(|s| s.split_whitespace().nth(1))
            .ok_or_else(|| error("GnuPG did not confirm key creation"))?;
        let fingerprint = fingerprint(created, false)?;
        if let Some(algorithm) = options.encryption
            && let Err(error) = self
                .add_subkey(
                    &fingerprint,
                    algorithm,
                    KeyUsage {
                        encrypt: true,
                        ..KeyUsage::default()
                    },
                    options.lifetime,
                )
                .await
        {
            return Ok(KeyCreationOutcome::Partial {
                fingerprint,
                error: error.to_string(),
            });
        }
        Ok(KeyCreationOutcome::Complete { fingerprint })
    }

    pub async fn add_subkey(
        &self,
        key: &str,
        algorithm: KeyAlgorithm,
        usage: KeyUsage,
        lifetime: Lifetime,
    ) -> Result<()> {
        local_management()?;
        let key = fingerprint(key, false)?;
        let usage = usage.gnupg(algorithm)?;
        if !self.info().await?.supports(algorithm) {
            return Err(error("The installed GnuPG does not support this algorithm"));
        }
        self.run(
            &[
                "--pinentry-mode".into(),
                "ask".into(),
                "--quick-add-key".into(),
                key,
                algorithm.id().into(),
                usage,
                lifetime.checked()?,
            ],
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn set_subkey_expiry(
        &self,
        key: &str,
        subkey: &str,
        lifetime: Lifetime,
    ) -> Result<()> {
        local_management()?;
        let key = fingerprint(key, false)?;
        let subkey = fingerprint(subkey, false)?;
        self.run(
            &[
                "--pinentry-mode".into(),
                "ask".into(),
                "--quick-set-expire".into(),
                key,
                lifetime.checked()?,
                subkey,
            ],
            None,
        )
        .await?;
        Ok(())
    }

    /// Changes the passphrase of a key. `current` is ignored for a key that
    /// has none: GnuPG would then read it as the new passphrase.
    pub async fn change_passphrase(&self, key: &str, current: &str, new: &str) -> Result<()> {
        local_management()?;
        let key = fingerprint(key, false)?;
        check_passphrase(current)?;
        check_passphrase(new)?;
        if new.is_empty() {
            return Err(error("Enter a new passphrase"));
        }
        let mut input = zeroize::Zeroizing::new(Vec::with_capacity(current.len() + new.len() + 2));
        if self.is_protected(&key).await? {
            if current.is_empty() {
                return Err(error("Enter the current passphrase"));
            }
            input.extend_from_slice(current.as_bytes());
            input.push(b'\n');
        }
        input.extend_from_slice(new.as_bytes());
        input.push(b'\n');
        self.run(
            &[
                "--pinentry-mode".into(),
                "loopback".into(),
                "--command-fd".into(),
                "0".into(),
                "--change-passphrase".into(),
                key,
            ],
            Some(&input),
        )
        .await?;
        Ok(())
    }

    /// Whether any secret part of the key on this computer has a passphrase.
    async fn is_protected(&self, key: &str) -> Result<bool> {
        let (listing, _) = self
            .run(
                &[
                    "--with-colons".into(),
                    "--with-keygrip".into(),
                    "--list-secret-keys".into(),
                    key.into(),
                ],
                None,
            )
            .await?;
        for grip in String::from_utf8_lossy(&listing)
            .lines()
            .filter(|line| line.starts_with("grp:"))
            .filter_map(|line| line.split(':').nth(9))
            .filter(|grip| grip.len() == 40 && grip.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            let mut cmd = tokio::process::Command::new("gpg-connect-agent");
            limit_open_files(&mut cmd);
            if let Some(home) = &self.home {
                cmd.arg("--homedir").arg(home);
            }
            cmd.arg(format!("KEYINFO {grip}"))
                .arg("/bye")
                .stdin(Stdio::null())
                .kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(60), cmd.output())
                .await
                .map_err(|_| error("GnuPG's agent did not answer"))??;
            // S KEYINFO grip type serial idstr cached protection ...
            if String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line.starts_with("S KEYINFO ") && line.split(' ').nth(7) == Some("P"))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn set_primary_user_id(&self, key: &str, id: &str) -> Result<()> {
        local_management()?;
        let key = fingerprint(key, false)?;
        let id = checked_user_id(id)?;
        self.run(
            &[
                "--pinentry-mode".into(),
                "ask".into(),
                "--quick-set-primary-uid".into(),
                key,
                id,
            ],
            None,
        )
        .await?;
        Ok(())
    }

    /// Changing identity text adds a signed identity; it cannot rewrite old signatures.
    pub async fn edit_user_id(
        &self,
        key: &str,
        old: &str,
        new: &str,
        primary: bool,
        revoke_old: bool,
    ) -> Result<()> {
        let old = checked_user_id(old)?;
        let new = checked_user_id(new)?;
        if old == new && revoke_old {
            return Err(error(
                "The replacement identity must differ from the identity being revoked",
            ));
        }
        if old != new {
            self.add_user_id(key, &new).await?;
        }
        if primary {
            self.set_primary_user_id(key, &new).await.map_err(|e| {
                error(&format!(
                    "The identity is present, but could not be made primary: {e}"
                ))
            })?;
        }
        if revoke_old {
            self.revoke_user_id(key, &old).await.map_err(|e|
                error(&format!("The replacement identity is present, but the previous identity could not be revoked: {e}")))?;
        }
        Ok(())
    }

    /// GnuPG writes sensitive material to an already-open 0600 file, not our stdout buffer.
    async fn export_private_file(
        &self,
        args: &[String],
        input: Option<&[u8]>,
        path: &std::path::Path,
    ) -> Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| error("Choose a destination file with a parent folder"))?;
        let temporary = tempfile::Builder::new()
            .prefix(".rustmail-gpg-")
            .tempfile_in(parent)?;
        self.run_to(args, input, Some(temporary.as_file().try_clone()?))
            .await?;
        let size = temporary.as_file().metadata()?.len();
        if size == 0 || size > 16 * 1024 * 1024 {
            return Err(error(
                "GnuPG did not produce a nonempty export within the 16 MiB key-file limit",
            ));
        }
        temporary.as_file().sync_all()?;
        temporary.persist(path).map_err(|e| e.error)?;
        Ok(())
    }

    pub async fn export_secret_key_to(&self, key: &str, path: &std::path::Path) -> Result<()> {
        local_management()?;
        let key = fingerprint(key, false)?;
        let keys = self.key_rows().await?;
        if !keys.iter().any(|k| {
            k.fingerprint == key
                && ((k.has_secret && !k.primary_secret_missing && !k.hardware)
                    || k.subkeys
                        .iter()
                        .any(|s| s.has_secret && !s.secret_missing && !s.hardware))
        }) {
            return Err(error(
                "This key has no exportable private material; hardware-backed keys cannot be backed up",
            ));
        }
        self.export_private_file(
            &[
                "--pinentry-mode".into(),
                "ask".into(),
                "--armor".into(),
                "--export-options".into(),
                "export-backup".into(),
                "--export-secret-keys".into(),
                key,
            ],
            None,
            path,
        )
        .await
    }

    pub async fn delete_secret_key(&self, key: &str) -> Result<()> {
        local_management()?;
        let key = fingerprint(key, false)?;
        self.run(&["--delete-secret-keys".into(), key], None)
            .await?;
        Ok(())
    }

    pub async fn inspect_key_import(&self, data: &[u8]) -> Result<Vec<KeyRow>> {
        if data.is_empty() || data.len() > 16 * 1024 * 1024 {
            return Err(error("Choose a nonempty key file smaller than 16 MiB"));
        }
        let (listing, _) = self
            .run(
                &[
                    "--with-colons".into(),
                    "--import-options".into(),
                    "show-only".into(),
                    "--dry-run".into(),
                    "--import".into(),
                ],
                Some(data),
            )
            .await?;
        let rows = parse_listing(&String::from_utf8_lossy(&listing));
        if rows.is_empty() {
            return Err(error("The file contains no readable OpenPGP keys"));
        }
        Ok(rows)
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

    /// Legacy preset creator. Success returns a complete pair and `true`;
    /// partial failures report the created fingerprint in the error.
    /// Use `create_key_with_options` for structured partial-creation recovery.
    pub async fn create_key(
        &self,
        user_id: &str,
        kind: KeyKind,
        lifetime: Lifetime,
    ) -> Result<(String, bool)> {
        let (primary, subkey) = kind.algorithms();
        match self
            .create_key_with_options(&KeyCreationOptions {
                user_id: user_id.to_owned(),
                primary: KeyAlgorithm::parse(primary)?,
                signing: true,
                encryption: Some(KeyAlgorithm::parse(subkey.unwrap_or("default"))?),
                lifetime,
            })
            .await?
        {
            KeyCreationOutcome::Complete { fingerprint } => Ok((fingerprint, true)),
            KeyCreationOutcome::Partial {
                fingerprint,
                error: detail,
            } => Err(error(&format!(
                "Primary key {fingerprint} was created, but its encryption subkey was not added: {detail}"
            ))),
        }
    }

    /// Sets the expiry of a key and its subkeys.
    pub async fn set_expiry(&self, key: &str, lifetime: Lifetime) -> Result<()> {
        self.set_primary_expiry(key, lifetime).await?;
        let key = fingerprint(key, false)?;
        let keys = parse_listing(&self.list_keys(false).await?);
        let row = keys.iter().find(|k| k.fingerprint == key).ok_or_else(|| {
            error("Primary expiry changed, but the key disappeared before subkeys could be updated")
        })?;
        let subkeys: Vec<_> = row
            .subkeys
            .iter()
            .filter(|s| !matches!(s.validity, 'r' | 'd'))
            .collect();
        if subkeys.is_empty() {
            return Ok(());
        }
        let mut args = vec![
            "--pinentry-mode".into(),
            "ask".into(),
            "--quick-set-expire".into(),
            key,
            lifetime.checked()?,
        ];
        for subkey in subkeys {
            args.push(fingerprint(&subkey.fingerprint, false)?);
        }
        self.run(&args, None).await.map_err(|e| {
            error(&format!(
                "Primary expiry changed, but subkey expiry could not be updated: {e}"
            ))
        })?;
        Ok(())
    }

    pub async fn set_primary_expiry(&self, key: &str, lifetime: Lifetime) -> Result<()> {
        local_management()?;
        self.run(
            &[
                "--pinentry-mode".into(),
                "ask".into(),
                "--quick-set-expire".into(),
                fingerprint(key, false)?,
                lifetime.checked()?,
            ],
            None,
        )
        .await?;
        Ok(())
    }

    /// Sets how far the owner of a key is trusted. This changes only GnuPG's
    /// local trust database; it is never uploaded.
    pub async fn set_owner_trust(&self, key: &str, trust: OwnerTrust) -> Result<()> {
        let key = fingerprint(key, false)?;
        let line = format!("{key}:{}:\n", trust.level());
        self.run(&["--import-ownertrust".into()], Some(line.as_bytes()))
            .await?;
        Ok(())
    }

    /// Looks a key up on the Internet and adds it to the keyring: by WKD and
    /// then the key server for an address, on the key server for a
    /// fingerprint. The address or fingerprint is sent to the other side.
    /// Found keys are not trusted until the user checks the fingerprint.
    pub async fn find_online(&self, query: &str, server: &str) -> Result<()> {
        let server = keyserver(server)?;
        match lookup(query)? {
            Lookup::Email(address) => {
                self.run(
                    &[
                        "--keyserver".into(),
                        server,
                        "--auto-key-locate".into(),
                        "wkd,keyserver".into(),
                        "--locate-keys".into(),
                        "--".into(),
                        address,
                    ],
                    None,
                )
                .await?;
            }
            Lookup::Fingerprint(id) => {
                self.run(
                    &[
                        "--keyserver".into(),
                        server,
                        "--recv-keys".into(),
                        "--".into(),
                        id,
                    ],
                    None,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Sends a public key to a key server (the key server may publish it for
    /// anyone to read and may not be able to remove it later).
    pub async fn publish_key(&self, key: &str, server: &str) -> Result<()> {
        let key = fingerprint(key, false)?;
        let server = keyserver(server)?;
        self.run(
            &[
                "--keyserver".into(),
                server,
                "--send-keys".into(),
                "--".into(),
                key,
            ],
            None,
        )
        .await?;
        Ok(())
    }

    /// A revocation certificate for a key, armored. Anyone who holds it can
    /// revoke the key, so it must be kept private until it is needed.
    pub async fn revocation_certificate(&self, key: &str) -> Result<Vec<u8>> {
        local_management()?;
        let (data, _) = self
            .run(&revocation_arguments(key)?, Some(b"y\n0\n\ny\n"))
            .await?;
        if !String::from_utf8_lossy(&data).contains("BEGIN PGP PUBLIC KEY BLOCK") {
            return Err(error("GnuPG did not make a revocation certificate"));
        }
        Ok(data)
    }

    pub async fn save_revocation_certificate(
        &self,
        key: &str,
        path: &std::path::Path,
    ) -> Result<()> {
        local_management()?;
        self.export_private_file(&revocation_arguments(key)?, Some(b"y\n0\n\ny\n"), path)
            .await
    }

    pub async fn revoke_key(&self, key: &str) -> Result<()> {
        let certificate = self.revocation_certificate(key).await?;
        self.import_keyring(&certificate).await
    }

    /// Adds another name and address to a key you own.
    pub async fn add_user_id(&self, key: &str, user_id: &str) -> Result<()> {
        local_management()?;
        let key = fingerprint(key, false)?;
        let user_id = checked_user_id(user_id)?;
        self.run(
            &[
                "--pinentry-mode".into(),
                "ask".into(),
                "--quick-add-uid".into(),
                key,
                user_id,
            ],
            None,
        )
        .await?;
        Ok(())
    }

    /// Revokes one user ID of a key you own (the text as the key lists it).
    pub async fn revoke_user_id(&self, key: &str, user_id: &str) -> Result<()> {
        local_management()?;
        let key = fingerprint(key, false)?;
        let user_id = checked_user_id(user_id)?;
        self.run(
            &[
                "--pinentry-mode".into(),
                "ask".into(),
                "--quick-revoke-uid".into(),
                key,
                user_id,
            ],
            None,
        )
        .await?;
        Ok(())
    }

    /// Asks the key server for a newer copy of one key (new expiry, new
    /// subkeys, a revocation). The server learns that you have this key.
    pub async fn refresh_key(&self, key: &str, server: &str) -> Result<()> {
        let key = fingerprint(key, false)?;
        let server = keyserver(server)?;
        self.run(
            &[
                "--keyserver".into(),
                server,
                "--refresh-keys".into(),
                "--".into(),
                key,
            ],
            None,
        )
        .await?;
        Ok(())
    }

    /// Signs a key with a local signature (never exported or uploaded) to
    /// record that the user compared its fingerprint, so GnuPG treats it as
    /// valid. Needs a secret key of your own to sign with.
    pub async fn mark_verified(&self, key: &str) -> Result<()> {
        let key = fingerprint(key, false)?;
        self.run(
            &[
                "--pinentry-mode".into(),
                "ask".into(),
                "--quick-lsign-key".into(),
                key,
            ],
            None,
        )
        .await?;
        Ok(())
    }

    /// Deletes a public key, or a key with its secret part.
    pub async fn delete_key(&self, key: &str, with_secret: bool) -> Result<()> {
        if with_secret {
            local_management()?;
        }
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
        if data.is_empty() || data.len() > 16 * 1024 * 1024 {
            return Err(error("The key export must be smaller than 16 MiB"));
        }
        if split_gpg::role() == split_gpg::Role::Client
            && self
                .inspect_key_import(data)
                .await?
                .iter()
                .any(|k| k.has_secret)
        {
            return Err(error(
                "Private keys cannot be imported into a Split GPG client qube",
            ));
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
    fn owner_trust_is_read_and_has_gnupgs_levels() {
        let keys = parse_listing(PUBLIC);
        assert_eq!(keys[0].owner_trust, 'u');
        assert_eq!(keys[1].owner_trust, '-');
        assert_eq!(OwnerTrust::from_letter('f'), OwnerTrust::Full);
        assert_eq!(OwnerTrust::from_letter('-'), OwnerTrust::Unknown);
        assert_eq!(OwnerTrust::from_index(4), Some(OwnerTrust::Ultimate));
        assert_eq!(OwnerTrust::from_index(5), None);
        assert_eq!(
            [
                OwnerTrust::Unknown,
                OwnerTrust::Never,
                OwnerTrust::Marginal,
                OwnerTrust::Full,
                OwnerTrust::Ultimate
            ]
            .map(OwnerTrust::level),
            [2, 3, 4, 5, 6]
        );
    }

    #[test]
    fn key_servers_must_be_hkps_with_a_plain_host() {
        assert_eq!(keyserver("").unwrap(), DEFAULT_KEYSERVER);
        assert_eq!(
            keyserver(" hkps://keyserver.ubuntu.com ").unwrap(),
            "hkps://keyserver.ubuntu.com"
        );
        assert_eq!(
            keyserver("hkps://example.org:443").unwrap(),
            "hkps://example.org:443"
        );
        for bad in [
            "hkp://keys.example.org",
            "http://keys.example.org",
            "ldap://x",
            "hkps://",
            "hkps://user@host",
            "hkps://host/path",
            "hkps://host:0",
            "hkps://host:abc",
            "hkps://-host",
            "hkps://ho st",
            "keys.example.org",
        ] {
            assert!(keyserver(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn lookups_are_an_address_or_a_fingerprint() {
        assert_eq!(
            lookup(" ada@example.org ").unwrap(),
            Lookup::Email("ada@example.org".into())
        );
        assert_eq!(
            lookup("0123 4567 89ab cdef 0123 4567 89ab cdef 0123 4567").unwrap(),
            Lookup::Fingerprint("0123456789ABCDEF0123456789ABCDEF01234567".into())
        );
        assert_eq!(
            lookup("0xAAAA1111BBBB2222").unwrap(),
            Lookup::Fingerprint("AAAA1111BBBB2222".into())
        );
        for bad in [
            "",
            "-ada@example.org",
            "ada",
            "Ada <a@b.org>",
            "abcd",
            "--import",
        ] {
            assert!(lookup(bad).is_err(), "{bad}");
        }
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

    #[test]
    fn creation_parameters_reject_invalid_durations_identities_and_capabilities() {
        for invalid in [
            "",
            "0d",
            "-1y",
            "101y",
            "1201m",
            "36501d",
            "2020-01-01",
            "1é",
            "--help",
        ] {
            assert!(Lifetime::parse(invalid).is_err(), "{invalid}");
        }
        assert_eq!(Lifetime::parse("6m").unwrap(), Lifetime::Months(6));
        assert_eq!(Lifetime::parse("30d").unwrap(), Lifetime::Days(30));
        assert_eq!(Lifetime::parse("2y").unwrap(), Lifetime::Years(2));
        assert!(Lifetime::Months(0).checked().is_err());
        let date = chrono::Utc::now().date_naive() + chrono::Duration::days(365);
        assert_eq!(
            Lifetime::parse(&date.to_string()).unwrap(),
            Lifetime::Date(date)
        );
        assert_eq!(key_identity("Ada", "", "Work").unwrap(), "Ada (Work)");
        assert!(key_identity("", "", "").is_err());
        assert!(key_identity("Ada", "ada@example.org", "Work\n--help").is_err());
        assert!(
            KeyUsage {
                encrypt: true,
                ..Default::default()
            }
            .gnupg(KeyAlgorithm::Ed25519)
            .is_err()
        );
        assert!(
            KeyUsage {
                sign: true,
                encrypt: true,
                ..Default::default()
            }
            .gnupg(KeyAlgorithm::NistP256)
            .is_err()
        );
        assert_eq!(
            KeyUsage {
                sign: true,
                authenticate: true,
                ..Default::default()
            }
            .gnupg(KeyAlgorithm::Ed25519)
            .unwrap(),
            "sign,auth"
        );
    }

    #[test]
    fn secret_stubs_and_subkey_fingerprints_survive_merging() {
        let secret = "\
sec:u:255:22:AAAA:1700000000:1800000000::u:::scESC:::#::ed25519:
fpr:::::::::0123456789ABCDEF0123456789ABCDEF01234567:
ssb:u:255:22:CCCC:1700000000:1800000000:::::s:::+::ed25519:
fpr:::::::::1111111111111111111111111111111111111111:
";
        let mut public = parse_listing(PUBLIC);
        public[0].subkeys[0].capabilities = "s".into();
        let keys = merge_listings(public, parse_listing(secret));
        let key = &keys[0];
        assert!(key.primary_secret_missing);
        assert_eq!(
            key.subkeys[0].fingerprint,
            "1111111111111111111111111111111111111111"
        );
        assert!(key.subkeys[0].has_secret);
        assert!(key.can_sign(1_750_000_000));
        assert!(!key.can_sign(1_900_000_000));
        let mut public_only = key.clone();
        public_only.has_secret = false;
        public_only.subkeys[0].has_secret = false;
        assert!(!public_only.can_sign(1_750_000_000));
        assert!(public_only.signing_capable(1_750_000_000));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn guided_creation_and_passphrase_changes_use_pinentry_in_an_isolated_home() {
        use std::os::unix::fs::PermissionsExt;
        if std::process::Command::new("gpg")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let pinentry = home.path().join("test-pinentry");
        std::fs::write(&pinentry, b"#!/bin/sh\nprintf 'OK test pinentry\\n'\nwhile IFS= read -r line; do\ncase \"$line\" in\nGETPIN*) printf 'D test-only-passphrase\\nOK\\n' ;;\nBYE*) printf 'OK\\n'; exit 0 ;;\n*) printf 'OK\\n' ;;\nesac\ndone\n").unwrap();
        std::fs::set_permissions(&pinentry, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            home.path().join("gpg-agent.conf"),
            format!("pinentry-program {}\n", pinentry.display()),
        )
        .unwrap();
        let gpg = Gpg::with_home(home.path().to_owned());
        let options = KeyCreationOptions {
            user_id: key_identity("Guided test", "guided@example.org", "Work").unwrap(),
            primary: KeyAlgorithm::Ed25519,
            signing: true,
            encryption: Some(KeyAlgorithm::X25519),
            lifetime: Lifetime::Years(2),
        };
        let outcome = gpg.create_key_with_options(&options).await.unwrap();
        let KeyCreationOutcome::Complete { fingerprint } = outcome else {
            panic!("Encryption subkey was not created");
        };
        let keys = gpg.key_rows().await.unwrap();
        assert_eq!(keys[0].fingerprint, fingerprint);
        assert_eq!(keys[0].algorithm, "ed25519");
        assert!(keys[0].can_sign(chrono::Utc::now().timestamp()));
        assert_eq!(keys[0].subkeys[0].algorithm, "cv25519");
        gpg.change_passphrase(&fingerprint, "test-only-passphrase", "another-test-only")
            .await
            .unwrap();
        gpg.delete_key(&fingerprint, true).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn typed_passphrases_work_without_any_usable_pinentry() {
        if std::process::Command::new("gpg")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        // Any attempt to open pinentry fails.
        std::fs::write(
            home.path().join("gpg-agent.conf"),
            "pinentry-program /nonexistent/pinentry\n",
        )
        .unwrap();
        let gpg = Gpg::with_home(home.path().to_owned());
        let typed = |p: &str| gpg.with_passphrase(zeroize::Zeroizing::new(p.to_owned()));
        // A warm agent cache would accept any passphrase.
        let forget = || {
            std::process::Command::new("gpgconf")
                .arg("--homedir")
                .arg(home.path())
                .args(["--reload", "gpg-agent"])
                .status()
                .unwrap();
        };
        let options = KeyCreationOptions {
            user_id: "Typed <typed@example.org>".into(),
            primary: KeyAlgorithm::Ed25519,
            signing: true,
            encryption: Some(KeyAlgorithm::X25519),
            lifetime: Lifetime::Years(1),
        };
        let KeyCreationOutcome::Complete { fingerprint } = typed("first one")
            .create_key_with_options(&options)
            .await
            .unwrap()
        else {
            panic!("Encryption subkey was not created");
        };
        forget();
        let wrong = typed("wrong")
            .add_user_id(&fingerprint, "Second <second@example.org>")
            .await
            .unwrap_err();
        assert!(wrong.to_string().contains("Wrong passphrase"), "{wrong}");
        typed("first one")
            .add_user_id(&fingerprint, "Second <second@example.org>")
            .await
            .unwrap();
        typed("first one").revoke_key(&fingerprint).await.unwrap();
        assert!(gpg.change_passphrase(&fingerprint, "", "x").await.is_err());
        forget();
        gpg.change_passphrase(&fingerprint, "first one", "second one")
            .await
            .unwrap();
        forget();
        let backup = home.path().join("backup.asc");
        assert!(
            typed("first one")
                .export_secret_key_to(&fingerprint, &backup)
                .await
                .is_err()
        );
        typed("second one")
            .export_secret_key_to(&fingerprint, &backup)
            .await
            .unwrap();
        gpg.delete_key(&fingerprint, true).await.unwrap();

        // Without a passphrase, a typed "current" one must not become the new one.
        let KeyCreationOutcome::Complete { fingerprint } =
            typed("").create_key_with_options(&options).await.unwrap()
        else {
            panic!("Encryption subkey was not created");
        };
        gpg.change_passphrase(&fingerprint, "not used", "added")
            .await
            .unwrap();
        forget();
        typed("added")
            .export_secret_key_to(&fingerprint, &backup)
            .await
            .unwrap();
        gpg.delete_key(&fingerprint, true).await.unwrap();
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
        assert!(
            status.status.success(),
            "Isolated GnuPG test key creation failed"
        );
        let rows = gpg.key_rows().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].has_secret);
        assert_eq!(rows[0].user_ids, ["Test Key <test@example.org>"]);
        assert_eq!(rows[0].algorithm, "ed25519");
        assert!(rows[0].expires.is_some());
        assert!(!gpg.export_all_public().await.unwrap().is_empty());
        let fpr = rows[0].fingerprint.clone();
        let revoke = gpg.revocation_certificate(&fpr).await.unwrap();
        assert!(String::from_utf8_lossy(&revoke).contains("BEGIN PGP PUBLIC KEY BLOCK"));
        assert!(gpg.add_user_id(&fpr, "-bad").await.is_err());
        gpg.add_user_id(&fpr, "Second <second@example.org>")
            .await
            .unwrap();
        let rows = gpg.key_rows().await.unwrap();
        assert_eq!(rows[0].user_ids.len(), 2);
        gpg.revoke_user_id(&fpr, "Second <second@example.org>")
            .await
            .unwrap();
        gpg.set_owner_trust(&fpr, OwnerTrust::Full).await.unwrap();
        let rows = gpg.key_rows().await.unwrap();
        assert_eq!(
            OwnerTrust::from_letter(rows[0].owner_trust),
            OwnerTrust::Full
        );
        // Prepare an unprotected subkey without opening a desktop prompt.
        // The protected-key test above exercises production add_subkey/pinentry.
        gpg.run(
            &[
                "--pinentry-mode".into(),
                "loopback".into(),
                "--passphrase".into(),
                "".into(),
                "--quick-add-key".into(),
                fpr.clone(),
                "cv25519".into(),
                "encr".into(),
                "6m".into(),
            ],
            None,
        )
        .await
        .unwrap();
        let rows = gpg.key_rows().await.unwrap();
        let subkey = rows[0].subkeys[0].fingerprint.clone();
        assert_eq!(subkey.len(), 40);
        assert!(rows[0].subkeys[0].has_secret);
        gpg.set_subkey_expiry(&fpr, &subkey, Lifetime::Days(30))
            .await
            .unwrap();
        gpg.set_expiry(&fpr, Lifetime::Years(2)).await.unwrap();
        let rows = gpg.key_rows().await.unwrap();
        let primary_expiry = rows[0].expires;
        assert!(
            gpg.set_subkey_expiry(&fpr, &"A".repeat(40), Lifetime::Years(3))
                .await
                .is_err()
        );
        assert_eq!(gpg.key_rows().await.unwrap()[0].expires, primary_expiry);
        let now = chrono::Utc::now().timestamp();
        assert!(rows[0].expires.unwrap() - now > 700 * 86_400);
        assert!(rows[0].subkeys[0].expires.unwrap() - now > 700 * 86_400);
        gpg.edit_user_id(&fpr, &id, "Renamed (Work) <test@example.org>", true, true)
            .await
            .unwrap();
        let rows = gpg.key_rows().await.unwrap();
        assert_eq!(rows[0].user_ids[0], "Renamed (Work) <test@example.org>");
        assert!(
            rows[0]
                .identities
                .iter()
                .any(|i| i.value == id && i.validity == 'r')
        );
        let backup = home.path().join("backup.asc");
        gpg.export_secret_key_to(&fpr, &backup).await.unwrap();
        let data = std::fs::read(&backup).unwrap();
        assert!(String::from_utf8_lossy(&data).contains("BEGIN PGP PRIVATE KEY BLOCK"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(
            gpg.export_secret_key_to(&"A".repeat(40), &backup)
                .await
                .is_err()
        );
        assert!(
            gpg.export_private_file(
                &["--armor".into(), "--export".into(), "A".repeat(40)],
                None,
                &backup
            )
            .await
            .is_err()
        );
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            data,
            "Failed export must not replace a backup"
        );
        let empty_home = tempfile::tempdir().unwrap();
        let importer = Gpg::with_home(empty_home.path().to_owned());
        let preview = importer.inspect_key_import(&data).await.unwrap();
        assert_eq!(preview[0].fingerprint, fpr);
        assert!(preview[0].has_secret);
        assert!(importer.key_rows().await.unwrap().is_empty());
        importer.import_keyring(&data).await.unwrap();
        assert!(importer.key_rows().await.unwrap()[0].has_secret);
        gpg.delete_secret_key(&fpr).await.unwrap();
        assert!(!gpg.key_rows().await.unwrap()[0].has_secret);
        gpg.import_keyring(&data).await.unwrap();
        let certificate = home.path().join("revocation.asc");
        gpg.save_revocation_certificate(&fpr, &certificate)
            .await
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&certificate)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        gpg.revoke_key(&fpr).await.unwrap();
        assert_eq!(gpg.key_rows().await.unwrap()[0].validity, 'r');
        gpg.delete_key(&fpr, true).await.unwrap();
        assert!(gpg.key_rows().await.unwrap().is_empty());
    }
}
