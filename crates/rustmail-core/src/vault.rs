//! Encryption of the profile at rest (ROADMAP Phase 14).
//!
//! A random 256-bit master key is wrapped by Argon2id(passphrase) and kept in
//! `vault.json`. HKDF derives one SQLCipher key per database and one key per
//! sealed file. Changing the passphrase only re-wraps the master key.
//!
//! Turning encryption on or off is a state in the header, and [`activate`]
//! finishes it before any database is opened. Every step skips what is already
//! converted, so an interrupted run continues at the next unlock.

use crate::{
    config::Paths,
    error::{CoreError, Result},
};
use argon2::{Algorithm, Argon2, Params, Version};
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

pub const MIN_PASSPHRASE_CHARS: usize = 8;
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
}

pub struct MasterKey(Zeroizing<[u8; 32]>);

impl MasterKey {
    fn derive(&self, salt: &[u8], info: &[u8]) -> Zeroizing<[u8; 32]> {
        let mut out = Zeroizing::new([0u8; 32]);
        Hkdf::<Sha256>::new(Some(salt), self.0.as_slice())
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
    let header: Header = serde_json::from_slice(&std::fs::read(&path)?)
        .map_err(|_| fail("the encryption header is damaged"))?;
    // Bounds keep a tampered header from asking for absurd memory or time.
    if header.version != 1
        || !(8 * 1024..=1024 * 1024).contains(&header.memory_kib)
        || !(1..=16).contains(&header.passes)
        || !(1..=8).contains(&header.lanes)
    {
        return Err(fail("the encryption header is not supported"));
    }
    Ok(Some(header))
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
    };
    let key = passphrase_key(passphrase, &header)?;
    let wrapped = XChaCha20Poly1305::new(key.as_slice().into())
        .encrypt(XNonce::from_slice(&nonce), master.0.as_slice())
        .map_err(|_| fail("could not protect the encryption key"))?;
    header.wrapped_key = hex(&wrapped);
    Ok(header)
}

fn unwrap(passphrase: &str, header: &Header) -> Result<MasterKey> {
    let key = passphrase_key(passphrase, header)?;
    let nonce = unhex(&header.nonce)?;
    if nonce.len() != 24 {
        return Err(fail("the encryption header is damaged"));
    }
    let plain = Zeroizing::new(
        XChaCha20Poly1305::new(key.as_slice().into())
            .decrypt(
                XNonce::from_slice(&nonce),
                unhex(&header.wrapped_key)?.as_slice(),
            )
            .map_err(|_| fail("wrong passphrase"))?,
    );
    let mut master = Zeroizing::new([0u8; 32]);
    if plain.len() != master.len() {
        return Err(fail("the encryption header is damaged"));
    }
    master.copy_from_slice(&plain);
    Ok(MasterKey(master))
}

/// Ask for encryption. The data is converted by the next [`activate`].
pub fn request_enable(data_dir: &Path, passphrase: &str) -> Result<()> {
    if is_enabled(data_dir) {
        return Err(fail("encryption is already set up"));
    }
    let mut master = Zeroizing::new([0u8; 32]);
    master.copy_from_slice(&rand::random::<[u8; 32]>());
    let header = wrap(passphrase, &MasterKey(master), State::Encrypting)?;
    std::fs::create_dir_all(data_dir)?;
    write_header(data_dir, &header)
}

pub fn unlock(data_dir: &Path, passphrase: &str) -> Result<MasterKey> {
    let header = read_header(data_dir)?.ok_or_else(|| fail("encryption is not set up"))?;
    unwrap(passphrase, &header)
}

pub fn change_passphrase(data_dir: &Path, current: &str, new: &str) -> Result<()> {
    let header = read_header(data_dir)?.ok_or_else(|| fail("encryption is not set up"))?;
    let master = unwrap(current, &header)?;
    write_header(data_dir, &wrap(new, &master, header.state)?)
}

/// Ask for the data to be decrypted by the next [`activate`].
pub fn request_disable(data_dir: &Path, passphrase: &str) -> Result<()> {
    let mut header = read_header(data_dir)?.ok_or_else(|| fail("encryption is not set up"))?;
    unwrap(passphrase, &header)?;
    header.state = State::Decrypting;
    write_header(data_dir, &header)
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

/// Load the key, finish a pending encryption or decryption, and remove
/// plaintext caches. Must run before any database of the profile is opened.
pub fn activate(paths: &Paths, key: MasterKey) -> Result<()> {
    let data_dir = &paths.data_dir;
    let mut header = read_header(data_dir)?.ok_or_else(|| fail("encryption is not set up"))?;
    register(data_dir, key);
    wipe_caches(paths)?;
    let (entry, _) = lookup(data_dir).ok_or_else(|| fail("the profile is not unlocked"))?;
    let databases = [
        paths.db_file(),
        paths.calendar_db_file(),
        paths.files_db_file(),
    ];
    match header.state {
        State::Encrypted => Ok(()),
        State::Encrypting => {
            for database in &databases {
                convert_database(&entry.key, database, true)?;
            }
            convert_files(&entry.key, data_dir, true)?;
            header.state = State::Encrypted;
            write_header(data_dir, &header)
        }
        State::Decrypting => {
            for database in &databases {
                convert_database(&entry.key, database, false)?;
            }
            convert_files(&entry.key, data_dir, false)?;
            std::fs::remove_file(header_path(data_dir))?;
            forget(data_dir);
            Ok(())
        }
    }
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

/// Copy a database with `sqlcipher_export` into the other form, check the
/// copy, then put it in place of the original.
fn convert_database(key: &MasterKey, path: &Path, encrypt: bool) -> Result<()> {
    if !path.exists() || std::fs::metadata(path)?.len() == 0 {
        return Ok(());
    }
    if is_plain_database(path)? != encrypt {
        return Ok(());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| fail("the database has no name"))?;
    let pragma = Zeroizing::new(format!(
        "PRAGMA key = \"x'{}'\";",
        database_key_hex(key, name).as_str()
    ));
    let temporary = sidecar(path, ".converting");
    remove_if_present(&temporary)?;
    let target = temporary
        .to_str()
        .ok_or_else(|| fail("the database path is not valid text"))?;
    let attach_key = Zeroizing::new(if encrypt {
        format!("x'{}'", database_key_hex(key, name).as_str())
    } else {
        String::new()
    });
    let version: i64 = {
        let source = Connection::open(path)?;
        if !encrypt {
            source.execute_batch(&pragma)?;
        }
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
        let copy = Connection::open(&temporary)?;
        if encrypt {
            copy.execute_batch(&pragma)?;
        }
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

fn convert_file(key: &MasterKey, path: &Path, encrypt: bool) -> Result<()> {
    let bytes = std::fs::read(path)?;
    if is_sealed(&bytes) == encrypt {
        return Ok(());
    }
    let converted = if encrypt {
        seal_with(key, &bytes)
    } else {
        open_with(key, &bytes)?
    };
    replace_file(path, &converted)?;
    Ok(())
}

fn convert_files(key: &MasterKey, data_dir: &Path, encrypt: bool) -> Result<()> {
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
                convert_file(key, &entry.path(), encrypt)?;
            }
        }
    }
    for name in SEALED_FILES {
        let path = data_dir.join(name);
        if path.is_file() {
            convert_file(key, &path, encrypt)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "vault_tests.rs"]
mod tests;
