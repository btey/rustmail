//! Encryption of the profile at rest (ROADMAP Phase 14).
//!
//! A random 256-bit master key is wrapped by Argon2id(passphrase) and kept in
//! `vault.json`. HKDF derives one SQLCipher key per database and one key per
//! sealed file. Changing the passphrase only re-wraps the master key. An
//! optional recovery key wraps it a second time (`vault_recovery.rs`).
//!
//! Turning encryption on or off, and replacing the master key, is a state in
//! the header, and [`activate`] finishes it before any database is opened. Every step skips what is already
//! converted, so an interrupted run continues at the next unlock.

use crate::{
    config::Paths,
    error::{CoreError, Result},
};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce, aead::Aead};
use hkdf::Hkdf;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    borrow::Cow,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};
use zeroize::Zeroizing;

#[path = "vault_recovery.rs"]
mod recovery;
use recovery::Recovery;

pub const MIN_PASSPHRASE_CHARS: usize = 8;
/// Marks a file made by [`seal_export`].
const EXPORT_FORMAT: &str = "rustmail-encrypted-export";
const HEADER_FILE: &str = "vault.json";
const HEADER_LIMIT: u64 = 16 * 1024;
const MAGIC: &[u8; 5] = b"RMVF\x01";
const SALT_LEN: usize = 16;
const PREFIX_LEN: usize = MAGIC.len() + SALT_LEN;
const CHUNK: usize = 64 * 1024;
const TAG: usize = 16;
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// Folders of the data directory whose files are sealed.
const SEALED_DIRS: [&str; 2] = ["mail", "draft_attachments"];
const SEALED_FILES: [&str; 1] = ["tabs.json"];

#[cfg(not(test))]
const KDF_MEMORY_KIB: u32 = 64 * 1024;
#[cfg(test)]
const KDF_MEMORY_KIB: u32 = 8 * 1024;
const KDF_PASSES: u32 = 3;
const KDF_LANES: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Encrypting,
    Encrypted,
    Decrypting,
    /// The master key is being replaced.
    Rotating,
}

/// A key encrypted with XChaCha20-Poly1305.
#[derive(Clone, Serialize, Deserialize)]
struct Wrapped {
    nonce: String,
    key: String,
}

impl Wrapped {
    fn open(&self, with: &[u8; 32]) -> Option<MasterKey> {
        let nonce = unhex(&self.nonce).ok().filter(|nonce| nonce.len() == 24)?;
        let plain = Zeroizing::new(
            XChaCha20Poly1305::new(with.as_slice().into())
                .decrypt(
                    XNonce::from_slice(&nonce),
                    unhex(&self.key).ok()?.as_slice(),
                )
                .ok()?,
        );
        let bytes: &[u8; 32] = plain.as_slice().try_into().ok()?;
        Some(MasterKey::new(bytes))
    }
}

#[derive(Serialize, Deserialize)]
struct Header {
    version: u32,
    state: State,
    memory_kib: u32,
    passes: u32,
    lanes: u32,
    salt: String,
    nonce: String,
    wrapped_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<Recovery>,
    /// While rotating: the old master key, wrapped by the new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<Wrapped>,
}

/// Kept on the heap in memory that is not swapped out where that can be asked
/// for, so moving the value leaves no copies behind.
pub struct MasterKey(Box<Zeroizing<[u8; 32]>>);

impl MasterKey {
    fn new(bytes: &[u8; 32]) -> Self {
        let mut held = Box::new(Zeroizing::new([0u8; 32]));
        crate::hardening::lock_memory(held.as_slice());
        held.copy_from_slice(bytes);
        Self(held)
    }

    fn random() -> Self {
        let bytes = Zeroizing::new(rand::random::<[u8; 32]>());
        Self::new(&bytes)
    }

    fn bytes(&self) -> &[u8] {
        self.0.as_slice()
    }

    fn derive(&self, salt: &[u8], info: &[u8]) -> Zeroizing<[u8; 32]> {
        let mut out = Zeroizing::new([0u8; 32]);
        Hkdf::<Sha256>::new(Some(salt), self.bytes())
            .expand(info, out.as_mut_slice())
            .expect("32 bytes is a valid HKDF length");
        out
    }
}

fn fail(message: impl Into<String>) -> CoreError {
    CoreError::Other(message.into())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Result<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(fail("the encryption header is damaged"));
    }
    (0..text.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&text[i..i + 2], 16)
                .map_err(|_| fail("the encryption header is damaged"))
        })
        .collect()
}

fn header_path(data_dir: &Path) -> PathBuf {
    data_dir.join(HEADER_FILE)
}

fn read_header(data_dir: &Path) -> Result<Option<Header>> {
    let path = header_path(data_dir);
    match std::fs::metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(meta) if meta.len() > HEADER_LIMIT => {
            return Err(fail("the encryption header is damaged"));
        }
        Ok(_) => {}
    }
    parse_header(&std::fs::read(&path)?).map(Some)
}

fn parse_header(bytes: &[u8]) -> Result<Header> {
    if bytes.len() as u64 > HEADER_LIMIT {
        return Err(fail("the encryption header is damaged"));
    }
    let header: Header =
        serde_json::from_slice(bytes).map_err(|_| fail("the encryption header is damaged"))?;
    // Bounds keep a tampered header from asking for absurd memory or time.
    if header.version != 1
        || !(8 * 1024..=1024 * 1024).contains(&header.memory_kib)
        || !(1..=16).contains(&header.passes)
        || !(1..=8).contains(&header.lanes)
    {
        return Err(fail("the encryption header is not supported"));
    }
    Ok(header)
}

/// `None` when the profile is not encrypted. A damaged header is an error, so
/// the profile is never treated as unencrypted by mistake.
pub fn state(data_dir: &Path) -> Result<Option<State>> {
    Ok(read_header(data_dir)?.map(|header| header.state))
}

pub fn is_enabled(data_dir: &Path) -> bool {
    header_path(data_dir).exists()
}

fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = path.with_extension(format!("{:016x}.partial", rand::random::<u64>()));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = options.open(&temporary).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn write_header(data_dir: &Path, header: &Header) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(header).map_err(|error| fail(error.to_string()))?;
    replace_file(&header_path(data_dir), &bytes)?;
    Ok(())
}

fn passphrase_key(passphrase: &str, header: &Header) -> Result<Zeroizing<[u8; 32]>> {
    let params = Params::new(header.memory_kib, header.passes, header.lanes, Some(32))
        .map_err(|error| fail(error.to_string()))?;
    let mut out = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(
            passphrase.as_bytes(),
            &unhex(&header.salt)?,
            out.as_mut_slice(),
        )
        .map_err(|error| fail(error.to_string()))?;
    Ok(out)
}

fn wrap(passphrase: &str, master: &MasterKey, state: State) -> Result<Header> {
    if passphrase.chars().count() < MIN_PASSPHRASE_CHARS {
        return Err(fail("the passphrase needs at least 8 characters"));
    }
    let salt: [u8; SALT_LEN] = rand::random();
    let nonce: [u8; 24] = rand::random();
    let mut header = Header {
        version: 1,
        state,
        memory_kib: KDF_MEMORY_KIB,
        passes: KDF_PASSES,
        lanes: KDF_LANES,
        salt: hex(&salt),
        nonce: hex(&nonce),
        wrapped_key: String::new(),
        recovery: None,
        previous: None,
    };
    let key = passphrase_key(passphrase, &header)?;
    let wrapped = XChaCha20Poly1305::new(key.as_slice().into())
        .encrypt(XNonce::from_slice(&nonce), master.bytes())
        .map_err(|_| fail("could not protect the encryption key"))?;
    header.wrapped_key = hex(&wrapped);
    Ok(header)
}

fn unwrap(passphrase: &str, header: &Header) -> Result<MasterKey> {
    let key = passphrase_key(passphrase, header)?;
    Wrapped {
        nonce: header.nonce.clone(),
        key: header.wrapped_key.clone(),
    }
    .open(&key)
    .ok_or_else(|| fail("wrong passphrase"))
}

fn required_header(data_dir: &Path) -> Result<Header> {
    read_header(data_dir)?.ok_or_else(|| fail("encryption is not set up"))
}

/// A restore staged for the next start was prepared for the key in use now.
fn refuse_with_staged_restore(data_dir: &Path) -> Result<()> {
    if data_dir.join(crate::db::restore::PENDING_DIR).exists() {
        return Err(fail(
            "restart Rustmail to finish the database restore first",
        ));
    }
    Ok(())
}

/// Ask for encryption. The data is converted by the next [`activate`].
pub fn request_enable(data_dir: &Path, passphrase: &str) -> Result<()> {
    if is_enabled(data_dir) {
        return Err(fail("encryption is already set up"));
    }
    refuse_with_staged_restore(data_dir)?;
    let header = wrap(passphrase, &MasterKey::random(), State::Encrypting)?;
    std::fs::create_dir_all(data_dir)?;
    write_header(data_dir, &header)
}

pub fn unlock(data_dir: &Path, passphrase: &str) -> Result<MasterKey> {
    unwrap(passphrase, &required_header(data_dir)?)
}

pub fn change_passphrase(data_dir: &Path, current: &str, new: &str) -> Result<()> {
    let header = required_header(data_dir)?;
    let master = unwrap(current, &header)?;
    let mut next = wrap(new, &master, header.state)?;
    next.recovery = header.recovery;
    next.previous = header.previous;
    write_header(data_dir, &next)
}

/// Ask for the data to be decrypted by the next [`activate`].
pub fn request_disable(data_dir: &Path, passphrase: &str) -> Result<()> {
    let mut header = required_header(data_dir)?;
    unwrap(passphrase, &header)?;
    if header.state == State::Rotating {
        return Err(fail("restart Rustmail to finish the key change first"));
    }
    refuse_with_staged_restore(data_dir)?;
    header.state = State::Decrypting;
    write_header(data_dir, &header)
}

/// Ask for a new master key: the next [`activate`] re-encrypts everything.
/// The passphrase and any recovery key stay the same.
pub fn request_rotate(data_dir: &Path, passphrase: &str) -> Result<()> {
    let header = required_header(data_dir)?;
    let old = unwrap(passphrase, &header)?;
    if header.state != State::Encrypted {
        return Err(fail("restart Rustmail to finish the last change first"));
    }
    refuse_with_staged_restore(data_dir)?;
    let new = MasterKey::random();
    let mut next = wrap(passphrase, &new, State::Rotating)?;
    next.recovery = header
        .recovery
        .map(|recovery| recovery.rewrap(&new))
        .transpose()?;
    let nonce: [u8; 24] = rand::random();
    let sealed = XChaCha20Poly1305::new(previous_key(&new).as_slice().into())
        .encrypt(XNonce::from_slice(&nonce), old.bytes())
        .map_err(|_| fail("could not protect the encryption key"))?;
    next.previous = Some(Wrapped {
        nonce: hex(&nonce),
        key: hex(&sealed),
    });
    write_header(data_dir, &next)
}

fn previous_key(new: &MasterKey) -> Zeroizing<[u8; 32]> {
    new.derive(b"rustmail-rotation", b"previous")
}

pub fn has_recovery_key(data_dir: &Path) -> bool {
    matches!(read_header(data_dir), Ok(Some(header)) if header.recovery.is_some())
}

/// Make a recovery key, replacing any earlier one. The returned code is the
/// only copy of it.
pub fn create_recovery_key(data_dir: &Path, passphrase: &str) -> Result<Zeroizing<String>> {
    let mut header = required_header(data_dir)?;
    let master = unwrap(passphrase, &header)?;
    let (recovery, code) = Recovery::create(&master)?;
    header.recovery = Some(recovery);
    write_header(data_dir, &header)?;
    Ok(code)
}

pub fn remove_recovery_key(data_dir: &Path, passphrase: &str) -> Result<()> {
    let mut header = required_header(data_dir)?;
    unwrap(passphrase, &header)?;
    header.recovery = None;
    write_header(data_dir, &header)
}

/// Open the profile with the recovery key and set a new passphrase.
pub fn recover(data_dir: &Path, code: &str, new_passphrase: &str) -> Result<MasterKey> {
    let header = required_header(data_dir)?;
    let master = header
        .recovery
        .as_ref()
        .ok_or_else(|| fail("this profile has no recovery key"))?
        .open(code)?;
    let mut next = wrap(new_passphrase, &master, header.state)?;
    next.recovery = header.recovery;
    next.previous = header.previous;
    write_header(data_dir, &next)?;
    Ok(master)
}

/// The header to put beside a backup, so that it can be opened later with the
/// passphrase or recovery key of today.
pub(crate) fn backup_header(data_dir: &Path) -> Result<Vec<u8>> {
    let mut header = required_header(data_dir)?;
    if header.state != State::Encrypted {
        return Err(fail("restart Rustmail to finish the last change first"));
    }
    header.previous = None;
    serde_json::to_vec_pretty(&header).map_err(|error| fail(error.to_string()))
}

/// The master key of a backup header. `secret` is its passphrase or recovery
/// key.
pub(crate) fn open_backup_header(bytes: &[u8], secret: &str) -> Result<MasterKey> {
    let header = parse_header(bytes)?;
    if let Some(recovery) = &header.recovery
        && let Ok(master) = recovery.open(secret)
    {
        return Ok(master);
    }
    unwrap(secret, &header).map_err(|_| fail("wrong passphrase or recovery key"))
}

#[derive(Serialize, Deserialize)]
struct Export {
    format: String,
    header: serde_json::Value,
    data: String,
}

/// Encrypt a file that leaves the unlocked profile. It opens with the
/// passphrase or recovery key in force when it was made.
pub fn seal_export(data_dir: &Path, plain: &[u8]) -> Result<Vec<u8>> {
    let (entry, _) = lookup(data_dir).ok_or_else(|| fail("the profile is not unlocked"))?;
    let export = Export {
        format: EXPORT_FORMAT.into(),
        header: serde_json::from_slice(&backup_header(data_dir)?)
            .map_err(|error| fail(error.to_string()))?,
        data: BASE64.encode(seal_with(&entry.key, plain)),
    };
    serde_json::to_vec_pretty(&export).map_err(|error| fail(error.to_string()))
}

fn parse_export(bytes: &[u8]) -> Option<Export> {
    serde_json::from_slice::<Export>(bytes)
        .ok()
        .filter(|export| export.format == EXPORT_FORMAT)
}

pub fn is_sealed_export(bytes: &[u8]) -> bool {
    parse_export(bytes).is_some()
}

pub fn open_export(bytes: &[u8], secret: &str) -> Result<Vec<u8>> {
    let export = parse_export(bytes).ok_or_else(|| fail("this is not an encrypted export"))?;
    let header = serde_json::to_vec(&export.header).map_err(|error| fail(error.to_string()))?;
    let master = open_backup_header(&header, secret)?;
    let sealed = BASE64
        .decode(export.data)
        .map_err(|_| fail("the export is damaged"))?;
    open_with(&master, &sealed)
}

struct Unlocked {
    /// The data directory as given and as resolved (they differ through links).
    roots: Vec<PathBuf>,
    key: MasterKey,
}

static UNLOCKED: RwLock<Vec<Arc<Unlocked>>> = RwLock::new(Vec::new());

fn register(data_dir: &Path, key: MasterKey) {
    let mut roots = vec![data_dir.to_path_buf()];
    if let Ok(real) = std::fs::canonicalize(data_dir)
        && real != data_dir
    {
        roots.push(real);
    }
    forget(data_dir);
    UNLOCKED
        .write()
        .unwrap_or_else(|poison| poison.into_inner())
        .push(Arc::new(Unlocked { roots, key }));
}

/// Whether any encrypted profile is unlocked in this process.
pub fn in_use() -> bool {
    !UNLOCKED
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .is_empty()
}

/// Drop the key of a profile.
pub fn forget(data_dir: &Path) {
    UNLOCKED
        .write()
        .unwrap_or_else(|poison| poison.into_inner())
        .retain(|entry| !entry.roots.iter().any(|root| root == data_dir));
}

/// The key covering `path`, with the part of `path` below the data directory.
fn lookup(path: &Path) -> Option<(Arc<Unlocked>, PathBuf)> {
    let entries = UNLOCKED.read().unwrap_or_else(|poison| poison.into_inner());
    entries.iter().find_map(|entry| {
        entry.roots.iter().find_map(|root| {
            let below = path.strip_prefix(root).ok()?;
            Some((entry.clone(), below.to_path_buf()))
        })
    })
}

fn sealing_key(path: &Path) -> Option<Arc<Unlocked>> {
    let (entry, below) = lookup(path)?;
    let first = below.components().next()?.as_os_str().to_str()?;
    (SEALED_DIRS.contains(&first) || SEALED_FILES.contains(&first)).then_some(entry)
}

/// Raw SQLCipher key (hex) of the database called `name` under `key`.
pub(crate) fn backup_database_key(key: &MasterKey, name: &str) -> Zeroizing<String> {
    database_key_hex(key, name)
}

/// Raw SQLCipher key (hex) for a database inside an unlocked data directory.
pub(crate) fn database_key(path: &Path) -> Option<Zeroizing<String>> {
    let (entry, below) = lookup(path)?;
    Some(database_key_hex(&entry.key, below.to_str()?))
}

fn database_key_hex(key: &MasterKey, name: &str) -> Zeroizing<String> {
    let derived = key.derive(b"rustmail-database", name.as_bytes());
    Zeroizing::new(hex(derived.as_slice()))
}

/// Whether files written at `path` are sealed.
pub fn seals(path: &Path) -> bool {
    sealing_key(path).is_some()
}

/// The content length of a stored file, given its length on disk.
pub fn file_len(path: &Path, stored: u64) -> u64 {
    if !seals(path) {
        return stored;
    }
    let body = stored.saturating_sub(PREFIX_LEN as u64);
    let chunks = body.div_ceil((CHUNK + TAG) as u64);
    body.saturating_sub(chunks * TAG as u64)
}

pub(crate) fn is_sealed(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// The most bytes a sealed file of `plain` bytes takes on disk.
pub(crate) fn sealed_limit(plain: usize) -> usize {
    plain
        .saturating_add((plain / CHUNK + 1).saturating_mul(TAG))
        .saturating_add(PREFIX_LEN)
}

fn chunk_nonce(index: u64, last: bool) -> [u8; 24] {
    let mut nonce = [0u8; 24];
    nonce[15..23].copy_from_slice(&index.to_be_bytes());
    nonce[23] = u8::from(last);
    nonce
}

fn file_cipher(key: &MasterKey, salt: &[u8]) -> XChaCha20Poly1305 {
    let derived = key.derive(salt, b"rustmail-file");
    XChaCha20Poly1305::new(derived.as_slice().into())
}

fn seal_with(key: &MasterKey, plain: &[u8]) -> Vec<u8> {
    let salt: [u8; SALT_LEN] = rand::random();
    let cipher = file_cipher(key, &salt);
    let mut out = Vec::with_capacity(sealed_limit(plain.len()));
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&salt);
    let count = plain.len().div_ceil(CHUNK).max(1);
    for index in 0..count {
        let chunk = &plain[index * CHUNK..plain.len().min((index + 1) * CHUNK)];
        let nonce = chunk_nonce(index as u64, index + 1 == count);
        out.extend(
            cipher
                .encrypt(XNonce::from_slice(&nonce), chunk)
                .expect("chunks are far below the cipher's length limit"),
        );
    }
    out
}

fn open_with(key: &MasterKey, sealed: &[u8]) -> Result<Vec<u8>> {
    let damaged = || fail("an encrypted file is damaged or was cut short");
    if sealed.len() < PREFIX_LEN + TAG || !is_sealed(sealed) {
        return Err(damaged());
    }
    let cipher = file_cipher(key, &sealed[MAGIC.len()..PREFIX_LEN]);
    let body = &sealed[PREFIX_LEN..];
    let count = body.len().div_ceil(CHUNK + TAG);
    let mut out = Vec::with_capacity(body.len());
    for (index, chunk) in body.chunks(CHUNK + TAG).enumerate() {
        let nonce = chunk_nonce(index as u64, index + 1 == count);
        out.extend(
            cipher
                .decrypt(XNonce::from_slice(&nonce), chunk)
                .map_err(|_| damaged())?,
        );
    }
    Ok(out)
}

/// The bytes to store at `path`: sealed inside an unlocked profile.
pub fn seal_for<'a>(path: &Path, plain: &'a [u8]) -> Cow<'a, [u8]> {
    match sealing_key(path) {
        Some(entry) => Cow::Owned(seal_with(&entry.key, plain)),
        None => Cow::Borrowed(plain),
    }
}

/// Undo [`seal_for`]. Files that were never sealed pass through.
pub fn open_from(path: &Path, bytes: Vec<u8>) -> Result<Vec<u8>> {
    if !is_sealed(&bytes) {
        return Ok(bytes);
    }
    match sealing_key(path) {
        Some(entry) => open_with(&entry.key, &bytes),
        None => Ok(bytes),
    }
}

/// `std::fs::read` that opens sealed files.
pub fn read(path: impl AsRef<Path>) -> std::io::Result<Vec<u8>> {
    let path = path.as_ref();
    open_from(path, std::fs::read(path)?).map_err(std::io::Error::other)
}

/// `std::fs::write` that seals files of an unlocked profile.
pub fn write(path: impl AsRef<Path>, bytes: &[u8]) -> std::io::Result<()> {
    let path = path.as_ref();
    std::fs::write(path, seal_for(path, bytes))
}

pub async fn read_async(path: impl AsRef<Path>) -> std::io::Result<Vec<u8>> {
    let path = path.as_ref();
    open_from(path, tokio::fs::read(path).await?).map_err(std::io::Error::other)
}

pub async fn write_async(path: impl AsRef<Path>, bytes: &[u8]) -> std::io::Result<()> {
    let path = path.as_ref();
    tokio::fs::write(path, seal_for(path, bytes)).await
}

/// The first chunk of a sealed file, enough for headers without decrypting a
/// large message.
pub(crate) async fn open_first_chunk(path: &Path) -> Result<Option<Vec<u8>>> {
    use tokio::io::AsyncReadExt;
    let Some(entry) = sealing_key(path) else {
        return Ok(None);
    };
    let file = tokio::fs::File::open(path).await?;
    let length = file.metadata().await?.len();
    let wanted = length.min((PREFIX_LEN + CHUNK + TAG) as u64);
    let mut sealed = Vec::with_capacity(wanted as usize);
    file.take(wanted).read_to_end(&mut sealed).await?;
    if !is_sealed(&sealed) || sealed.len() < PREFIX_LEN + TAG {
        return Ok(None);
    }
    let cipher = file_cipher(&entry.key, &sealed[MAGIC.len()..PREFIX_LEN]);
    let nonce = chunk_nonce(0, length == wanted);
    cipher
        .decrypt(XNonce::from_slice(&nonce), &sealed[PREFIX_LEN..])
        .map(Some)
        .map_err(|_| fail("an encrypted file is damaged or was cut short"))
}

/// Load the key, finish a pending encryption, decryption or key change, and
/// remove plaintext caches. Must run before any database of the profile is
/// opened.
pub fn activate(paths: &Paths, key: MasterKey) -> Result<()> {
    crate::hardening::disable_core_dumps();
    let data_dir = &paths.data_dir;
    let mut header = required_header(data_dir)?;
    register(data_dir, key);
    wipe_caches(paths)?;
    let (entry, _) = lookup(data_dir).ok_or_else(|| fail("the profile is not unlocked"))?;
    match header.state {
        State::Encrypted => Ok(()),
        State::Encrypting => {
            convert_profile(paths, None, Some(&entry.key))?;
            header.state = State::Encrypted;
            write_header(data_dir, &header)
        }
        State::Rotating => {
            let previous = header
                .previous
                .as_ref()
                .and_then(|wrapped| wrapped.open(&previous_key(&entry.key)))
                .ok_or_else(|| fail("the encryption header is damaged"))?;
            convert_profile(paths, Some(&previous), Some(&entry.key))?;
            header.state = State::Encrypted;
            header.previous = None;
            write_header(data_dir, &header)
        }
        State::Decrypting => {
            convert_profile(paths, Some(&entry.key), None)?;
            std::fs::remove_file(header_path(data_dir))?;
            forget(data_dir);
            Ok(())
        }
    }
}

/// The live databases, and the ones an earlier restore set aside, each with
/// the name its key is derived from.
fn profile_databases(paths: &Paths) -> Result<Vec<(PathBuf, String)>> {
    let live: Vec<(PathBuf, String)> = [
        paths.db_file(),
        paths.calendar_db_file(),
        paths.files_db_file(),
    ]
    .into_iter()
    .filter_map(|path| {
        let name = path.file_name()?.to_str()?.to_owned();
        Some((path, name))
    })
    .collect();
    let mut all = live.clone();
    let entries = match std::fs::read_dir(&paths.data_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(all),
        other => other?,
    };
    for entry in entries {
        let entry = entry?;
        let parked = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("before-restore-"));
        if !parked || !entry.file_type()?.is_dir() {
            continue;
        }
        for (_, name) in &live {
            let path = entry.path().join(name);
            if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
                all.push((path, name.clone()));
            }
        }
    }
    Ok(all)
}

/// Rewrite everything from one form to another. `None` is plaintext.
fn convert_profile(paths: &Paths, from: Option<&MasterKey>, to: Option<&MasterKey>) -> Result<()> {
    for (database, name) in profile_databases(paths)? {
        let from = from.map(|key| database_key_hex(key, &name));
        let to = to.map(|key| database_key_hex(key, &name));
        convert_database(
            &database,
            from.as_ref().map(|key| key.as_str()),
            to.as_ref().map(|key| key.as_str()),
        )?;
    }
    convert_files(&paths.data_dir, from, to)
}

/// Remove copies of mail that can be fetched or rebuilt again.
pub fn wipe_caches(paths: &Paths) -> Result<()> {
    for dir in ["attachments", "files"] {
        match std::fs::remove_dir_all(paths.cache_dir.join(dir)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error.into());
            }
            _ => {}
        }
    }
    match std::fs::read_dir(paths.temp_dir()) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                // Messages still queued for a local folder wait there.
                if entry.file_name() == "local-import" {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    std::fs::remove_dir_all(entry.path())?;
                } else {
                    std::fs::remove_file(entry.path())?;
                }
            }
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        Err(_) => {}
    }
    let mut files = vec![paths.warm_start_file()];
    files.extend(paths.obsolete_warm_start_files());
    for file in files {
        match std::fs::remove_file(file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error.into());
            }
            _ => {}
        }
    }
    std::fs::create_dir_all(paths.temp_dir())?;
    Ok(())
}

fn is_plain_database(path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut start = [0u8; 16];
    let mut file = std::fs::File::open(path)?;
    match file.read_exact(&mut start) {
        Ok(()) => Ok(&start == SQLITE_MAGIC),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn key_pragma(key: &str) -> Zeroizing<String> {
    Zeroizing::new(format!("PRAGMA key = \"x'{key}'\";"))
}

/// Open a database with its raw hex key, or as plaintext.
pub(crate) fn open_keyed(path: &Path, key: Option<&str>) -> Result<Connection> {
    let connection = Connection::open(path)?;
    if let Some(key) = key {
        connection.execute_batch(&key_pragma(key))?;
    }
    Ok(connection)
}

/// Whether the database is already in the wanted form.
fn already_converted(path: &Path, from: Option<&str>, to: Option<&str>) -> Result<bool> {
    let plain = is_plain_database(path)?;
    Ok(match (from, to) {
        (_, None) => plain,
        (None, Some(_)) => !plain,
        (Some(_), Some(to)) => open_keyed(path, Some(to))?
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .is_ok(),
    })
}

/// Copy a database with `sqlcipher_export` into the other form, check the
/// copy, then put it in place of the original. Keys are raw hex keys.
pub(crate) fn convert_database(path: &Path, from: Option<&str>, to: Option<&str>) -> Result<()> {
    if !path.exists() || std::fs::metadata(path)?.len() == 0 || already_converted(path, from, to)? {
        return Ok(());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| fail("the database has no name"))?;
    let temporary = sidecar(path, ".converting");
    remove_if_present(&temporary)?;
    let target = temporary
        .to_str()
        .ok_or_else(|| fail("the database path is not valid text"))?;
    let attach_key = Zeroizing::new(to.map(|key| format!("x'{key}'")).unwrap_or_default());
    let version: i64 = {
        let source = open_keyed(path, from)?;
        source.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        let version = source.pragma_query_value(None, "user_version", |row| row.get(0))?;
        source.execute(
            "ATTACH DATABASE ?1 AS converted KEY ?2",
            [target, attach_key.as_str()],
        )?;
        source.query_row("SELECT sqlcipher_export('converted')", [], |_| Ok(()))?;
        source.pragma_update(Some("converted"), "user_version", version)?;
        source.execute_batch("DETACH DATABASE converted")?;
        version
    };
    {
        let copy = open_keyed(&temporary, to)?;
        let check: String = copy.pragma_query_value(None, "quick_check", |row| row.get(0))?;
        let copied: i64 = copy.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if !check.eq_ignore_ascii_case("ok") || copied != version {
            return Err(fail(format!("converting {name} failed its check")));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
    }
    // A stale journal of the old form must never be applied to the new one.
    for suffix in ["-wal", "-shm", "-journal"] {
        remove_if_present(&sidecar(path, suffix))?;
    }
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn convert_file(path: &Path, from: Option<&MasterKey>, to: Option<&MasterKey>) -> Result<()> {
    let bytes = std::fs::read(path)?;
    let sealed = is_sealed(&bytes);
    let converted = match (from, to) {
        (None, Some(to)) if !sealed => seal_with(to, &bytes),
        (Some(from), None) if sealed => open_with(from, &bytes)?,
        // Opening with the new key means an earlier run already did this one.
        (Some(from), Some(to)) if sealed && open_with(to, &bytes).is_err() => {
            seal_with(to, &open_with(from, &bytes)?)
        }
        (Some(_), Some(to)) if !sealed => seal_with(to, &bytes),
        _ => return Ok(()),
    };
    replace_file(path, &converted)?;
    Ok(())
}

fn convert_files(data_dir: &Path, from: Option<&MasterKey>, to: Option<&MasterKey>) -> Result<()> {
    let mut pending: Vec<PathBuf> = SEALED_DIRS.iter().map(|d| data_dir.join(d)).collect();
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            other => other?,
        };
        for entry in entries {
            let entry = entry?;
            // `file_type` does not follow links, so nothing outside is touched.
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                convert_file(&entry.path(), from, to)?;
            }
        }
    }
    for name in SEALED_FILES {
        let path = data_dir.join(name);
        if path.is_file() {
            convert_file(&path, from, to)?;
        }
    }
    Ok(())
}

/// The temporary names this application writes before renaming into place:
/// `<name>.<16 hex digits>.partial`.
fn is_partial_name(name: &str) -> bool {
    name.strip_suffix(".partial")
        .and_then(|rest| rest.rsplit_once('.'))
        .is_some_and(|(_, random)| {
            random.len() == 16 && random.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// Remove what a crash or power cut left half written, which may hold
/// plaintext. Call at start, before anything is written.
pub fn sweep_leftovers(paths: &Paths) {
    let mut pending = vec![(paths.data_dir.clone(), false)];
    while let Some((dir, recurse)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let (Ok(kind), Ok(name)) = (entry.file_type(), entry.file_name().into_string()) else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if name.starts_with("pending-restore.partial-") {
                    let _ = std::fs::remove_dir_all(path);
                } else if recurse || SEALED_DIRS.contains(&name.as_str()) {
                    pending.push((path, true));
                } else if name.starts_with("before-restore-") {
                    pending.push((path, false));
                }
            } else if kind.is_file() && (is_partial_name(&name) || name.ends_with(".db.converting"))
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    // Staging files of exports and downloads. Queued local mail waits.
    let Ok(entries) = std::fs::read_dir(paths.temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name() == "local-import" {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let _ = if kind.is_dir() {
            std::fs::remove_dir_all(entry.path())
        } else {
            std::fs::remove_file(entry.path())
        };
    }
}

#[cfg(test)]
#[path = "vault_tests.rs"]
mod tests;
