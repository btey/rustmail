//! Qubes OS: passwords and tokens kept in a vault qube (ROADMAP Q2).
//!
//! With "Vault qube" set (and the Qubes master switch on), every secret the
//! app stores or loads goes over the qrexec service `rustmail.Credential` to
//! that qube instead of this qube's keychain. The mail qube then holds no
//! password; dom0's policy decides, per operation, whether the vault answers
//! (`ask` shows a prompt the first time). The vault side is `rustmail
//! vault-service`: it reads one request, answers once and exits.
//!
//! Wire format: the service argument names the operation (`get`, `set`,
//! `delete`, `delete_all`, `probe`); stdin carries one JSON line
//! `{"v":1,"account":N,"slot":"password","secret":"..."}` and stdout one JSON
//! line `{"ok":true,"secret":"..."}` or `{"ok":false,"error":"..."}`. Nothing
//! is passed through a shell, no secret is logged, and every read is bounded.
//! What the vault keeps is separate for each calling qube (dom0 sets
//! `QREXEC_REMOTE_DOMAIN`, which the caller cannot forge).
//!
//! Limit: a compromised mail qube can still use a secret while the vault
//! answers; this protects the stored secrets, not the live session.

use super::{CredentialStore, CredentialStoreHandle, Slot};
use crate::error::{CoreError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The qrexec service the vault offers.
pub const SERVICE: &str = "rustmail.Credential";
/// The operations (the service argument).
pub const OPERATIONS: [&str; 5] = ["get", "set", "delete", "delete_all", "probe"];
/// Largest request or answer read.
const MAX_BODY: u64 = 64 * 1024;
/// Longest secret kept (OAuth bundles are the largest).
const MAX_SECRET: usize = 32 * 1024;
/// Most secrets one calling qube may keep.
const MAX_ENTRIES: usize = 2_000;
/// How long a person has to approve a prompt in dom0.
const CALL_WAIT: Duration = Duration::from_secs(120);
/// How long a loaded secret stays in memory.
pub const CACHE_SECONDS: u64 = 300;

/// Every slot, for moving secrets and for reading a slot name back.
pub const ALL_SLOTS: [Slot; 12] = [
    Slot::Password,
    Slot::RefreshToken,
    Slot::AccessToken,
    Slot::OAuthClientId,
    Slot::OAuthClientSecret,
    Slot::OAuthBundle,
    Slot::AiApiKey,
    Slot::CaldavPassword,
    Slot::CarddavPassword,
    Slot::SmtpPassword,
    Slot::ClientKey,
    Slot::ProxyPassword,
];

fn slot_from_name(name: &str) -> Option<Slot> {
    ALL_SLOTS.into_iter().find(|slot| slot.as_str() == name)
}

#[derive(Serialize, Deserialize, Default)]
struct Request {
    v: u32,
    #[serde(default)]
    account: i64,
    #[serde(default)]
    slot: String,
    #[serde(default)]
    secret: String,
}

#[derive(Serialize, Deserialize, Default)]
struct Answer {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

// ---------------------------------------------------------------- client

/// One request to the vault and its answer.
pub trait Transport: Send + Sync {
    fn call(&self, qube: &str, operation: &str, request: &[u8]) -> Result<Vec<u8>>;
}

/// The real transport: `qrexec-client-vm <qube> rustmail.Credential+<op>`,
/// run without a shell.
pub struct Qrexec;

impl Transport for Qrexec {
    fn call(&self, qube: &str, operation: &str, request: &[u8]) -> Result<Vec<u8>> {
        if !crate::qubes::valid_qube(qube) || qube.starts_with('@') {
            return Err(unavailable("the vault qube name is not valid"));
        }
        if !OPERATIONS.contains(&operation) {
            return Err(unavailable("unknown vault operation"));
        }
        let mut child = std::process::Command::new("qrexec-client-vm")
            .arg(qube)
            .arg(format!("{SERVICE}+{operation}"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    unavailable("qrexec-client-vm was not found; this is not a Qubes OS qube")
                } else {
                    unavailable(&format!("qrexec-client-vm: {error}"))
                }
            })?;
        let mut stdin = child.stdin.take();
        let body = request.to_vec();
        let writer = std::thread::spawn(move || {
            if let Some(stdin) = stdin.as_mut() {
                let _ = stdin.write_all(&body);
            }
            // Closing stdin tells the vault the request is complete.
            drop(stdin);
        });
        let stdout = child.stdout.take();
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            if let Some(stdout) = stdout {
                let _ = stdout.take(MAX_BODY + 1).read_to_end(&mut out);
            }
            out
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() < CALL_WAIT => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(unavailable(
                        "the vault qube did not answer in time (was the request refused or left unanswered in dom0?)",
                    ));
                }
                Err(error) => return Err(unavailable(&error.to_string())),
            }
        };
        let _ = writer.join();
        let out = reader.join().unwrap_or_default();
        if !status.success() {
            return Err(unavailable(
                "the vault qube refused the request or is not running",
            ));
        }
        if out.len() as u64 > MAX_BODY {
            return Err(unavailable("the vault's answer was too large"));
        }
        Ok(out)
    }
}

fn unavailable(reason: &str) -> CoreError {
    CoreError::CredentialStoreUnavailable(format!("Vault qube: {reason}"))
}

type CacheKey = (String, i64, &'static str);

/// The secrets of one vault, with a short in-memory cache of what was loaded.
pub struct VaultClient {
    transport: Arc<dyn Transport>,
    ttl: Duration,
    cache: Mutex<HashMap<CacheKey, (Instant, String)>>,
}

impl VaultClient {
    pub fn new(transport: Arc<dyn Transport>, ttl: Duration) -> Self {
        Self {
            transport,
            ttl,
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn ask(&self, qube: &str, operation: &str, request: &Request) -> Result<Answer> {
        let mut line = serde_json::to_vec(request)
            .map_err(|error| unavailable(&format!("could not build the request: {error}")))?;
        line.push(b'\n');
        let raw = self.transport.call(qube, operation, &line)?;
        let answer: Answer = serde_json::from_slice(&raw)
            .map_err(|_| unavailable("the vault gave an answer this app cannot read"))?;
        if answer.ok {
            return Ok(answer);
        }
        Err(match answer.error.as_deref() {
            Some("not_found") => CoreError::Auth("no stored credential".into()),
            Some(other) => unavailable(&format!("the vault said: {}", clean(other))),
            None => unavailable("the vault refused the request"),
        })
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, HashMap<CacheKey, (Instant, String)>> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn store(&self, qube: &str, account: i64, slot: Slot, secret: &str) -> Result<()> {
        if secret.len() > MAX_SECRET {
            return Err(unavailable("the secret is too large to keep in the vault"));
        }
        self.ask(
            qube,
            "set",
            &Request {
                v: 1,
                account,
                slot: slot.as_str().into(),
                secret: secret.into(),
            },
        )?;
        self.cache().insert(
            (qube.to_owned(), account, slot.as_str()),
            (Instant::now(), secret.to_owned()),
        );
        Ok(())
    }

    pub fn load(&self, qube: &str, account: i64, slot: Slot) -> Result<String> {
        let key = (qube.to_owned(), account, slot.as_str());
        if let Some((at, secret)) = self.cache().get(&key)
            && at.elapsed() < self.ttl
        {
            return Ok(secret.clone());
        }
        let answer = self.ask(
            qube,
            "get",
            &Request {
                v: 1,
                account,
                slot: slot.as_str().into(),
                secret: String::new(),
            },
        )?;
        let secret = answer
            .secret
            .ok_or_else(|| unavailable("the vault answered without a secret"))?;
        self.cache().insert(key, (Instant::now(), secret.clone()));
        Ok(secret)
    }

    pub fn delete(&self, qube: &str, account: i64, slot: Slot) -> Result<()> {
        self.ask(
            qube,
            "delete",
            &Request {
                v: 1,
                account,
                slot: slot.as_str().into(),
                secret: String::new(),
            },
        )?;
        self.cache()
            .remove(&(qube.to_owned(), account, slot.as_str()));
        Ok(())
    }

    pub fn delete_all(&self, qube: &str, account: i64) -> Result<()> {
        self.ask(
            qube,
            "delete_all",
            &Request {
                v: 1,
                account,
                ..Request::default()
            },
        )?;
        self.cache()
            .retain(|(q, a, _), _| !(q == qube && *a == account));
        Ok(())
    }

    /// Asks the vault whether it answers at all (one prompt, nothing stored).
    pub fn probe(&self, qube: &str) -> Result<()> {
        self.ask(
            qube,
            "probe",
            &Request {
                v: 1,
                ..Request::default()
            },
        )
        .map(|_| ())
    }

    /// Forgets every loaded secret.
    pub fn forget(&self) {
        self.cache().clear();
    }
}

/// Text from the vault made safe to show: printable, short.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(120).collect()
}

/// The store the app uses: the vault while a vault qube is chosen, this
/// qube's own keychain otherwise. Which one is read at each call, so a change
/// in Settings applies at once.
pub struct SwitchStore {
    system: CredentialStoreHandle,
    vault: VaultClient,
    qube: Box<dyn Fn() -> Option<String> + Send + Sync>,
}

impl SwitchStore {
    pub fn new(
        system: CredentialStoreHandle,
        transport: Arc<dyn Transport>,
        qube: Box<dyn Fn() -> Option<String> + Send + Sync>,
    ) -> Self {
        Self {
            system,
            vault: VaultClient::new(transport, Duration::from_secs(CACHE_SECONDS)),
            qube,
        }
    }

    /// The normal setup: qrexec to the vault named in Settings.
    pub fn for_qubes(system: CredentialStoreHandle) -> Self {
        Self::new(system, Arc::new(Qrexec), Box::new(crate::qubes::vault_qube))
    }

    /// Copies every secret of `accounts` (and the app's own, account 0) from
    /// this qube's keychain to the vault. Nothing is deleted here. Returns how
    /// many were copied; a slot that holds nothing is skipped.
    pub fn copy_to_vault(&self, accounts: &[i64]) -> Result<usize> {
        let qube = (self.qube)().ok_or_else(|| unavailable("no vault qube is chosen"))?;
        let mut copied = 0;
        for account in std::iter::once(&0).chain(accounts) {
            for slot in ALL_SLOTS {
                match self.system.load(*account, slot) {
                    Ok(secret) => {
                        self.vault.store(&qube, *account, slot, &secret)?;
                        copied += 1;
                    }
                    Err(_) => continue,
                }
            }
        }
        Ok(copied)
    }
}

impl CredentialStore for SwitchStore {
    fn store(&self, account_id: i64, slot: Slot, secret: &str) -> Result<()> {
        match (self.qube)() {
            Some(qube) => self.vault.store(&qube, account_id, slot, secret),
            None => self.system.store(account_id, slot, secret),
        }
    }

    fn load(&self, account_id: i64, slot: Slot) -> Result<String> {
        match (self.qube)() {
            Some(qube) => self.vault.load(&qube, account_id, slot),
            None => self.system.load(account_id, slot),
        }
    }

    fn delete(&self, account_id: i64, slot: Slot) -> Result<()> {
        match (self.qube)() {
            Some(qube) => self.vault.delete(&qube, account_id, slot),
            None => self.system.delete(account_id, slot),
        }
    }

    fn delete_all(&self, account_id: i64) -> Result<()> {
        match (self.qube)() {
            Some(qube) => self.vault.delete_all(&qube, account_id),
            None => self.system.delete_all(account_id),
        }
    }

    fn check_available(&self) -> Result<()> {
        match (self.qube)() {
            Some(qube) => self.vault.probe(&qube),
            None => self.system.check_available(),
        }
    }
}

// ---------------------------------------------------------------- vault side

/// Answers one request for the vault. `operation` is the service argument,
/// `remote` the calling qube (`QREXEC_REMOTE_DOMAIN`), `body` the request as
/// read from stdin (at most 64 KiB of it), `file` where the vault keeps what it
/// holds. The answer is always one JSON line; nothing here panics on bad input.
pub fn serve(operation: &str, remote: &str, body: &[u8], file: &Path) -> Vec<u8> {
    let answer = match handle(operation, remote, body, file) {
        Ok(answer) => answer,
        Err(error) => Answer {
            ok: false,
            secret: None,
            error: Some(error.to_owned()),
        },
    };
    let mut out = serde_json::to_vec(&answer).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    out.push(b'\n');
    out
}

fn handle(
    operation: &str,
    remote: &str,
    body: &[u8],
    file: &Path,
) -> std::result::Result<Answer, &'static str> {
    if !OPERATIONS.contains(&operation) {
        return Err("unknown operation");
    }
    if body.len() as u64 > MAX_BODY {
        return Err("request too large");
    }
    let request: Request = serde_json::from_slice(body).map_err(|_| "unreadable request")?;
    if request.v != 1 {
        return Err("unknown version");
    }
    // Each calling qube has its own namespace.
    let who: String = if crate::qubes::valid_qube(remote) && !remote.starts_with('@') {
        remote.to_owned()
    } else {
        "unknown".to_owned()
    };
    let slot = if matches!(operation, "get" | "set" | "delete") {
        Some(
            slot_from_name(&request.slot)
                .ok_or("unknown slot")?
                .as_str(),
        )
    } else {
        None
    };
    let key = |slot: &str| format!("{who}/{}/{slot}", request.account);
    let ok = Answer {
        ok: true,
        secret: None,
        error: None,
    };
    if operation == "probe" {
        return Ok(ok);
    }
    let _lock = FileLock::take(file).ok_or("the vault is busy")?;
    let mut map = read_map(file)?;
    match operation {
        "get" => {
            let secret = map.get(&key(slot.unwrap_or_default())).ok_or("not_found")?;
            Ok(Answer {
                ok: true,
                secret: Some(secret.clone()),
                error: None,
            })
        }
        "set" => {
            if request.secret.len() > MAX_SECRET {
                return Err("secret too large");
            }
            let key = key(slot.unwrap_or_default());
            let mine = format!("{who}/");
            if !map.contains_key(&key)
                && map.keys().filter(|k| k.starts_with(&mine)).count() >= MAX_ENTRIES
            {
                return Err("too many secrets");
            }
            map.insert(key, request.secret);
            write_map(file, &map)?;
            Ok(ok)
        }
        "delete" => {
            map.remove(&key(slot.unwrap_or_default()));
            write_map(file, &map)?;
            Ok(ok)
        }
        _ => {
            let prefix = format!("{who}/{}/", request.account);
            map.retain(|k, _| !k.starts_with(&prefix));
            write_map(file, &map)?;
            Ok(ok)
        }
    }
}

fn read_map(file: &Path) -> std::result::Result<HashMap<String, String>, &'static str> {
    match std::fs::read(file) {
        Ok(bytes) if bytes.len() < 16 * 1024 * 1024 => {
            serde_json::from_slice(&bytes).map_err(|_| "the vault file is damaged")
        }
        Ok(_) => Err("the vault file is too large"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(_) => Err("the vault file cannot be read"),
    }
}

fn write_map(file: &Path, map: &HashMap<String, String>) -> std::result::Result<(), &'static str> {
    let bytes = serde_json::to_vec(map).map_err(|_| "cannot save")?;
    let temporary = file.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.open(&temporary).map_err(|_| "cannot save")?;
    out.write_all(&bytes).map_err(|_| "cannot save")?;
    out.sync_all().map_err(|_| "cannot save")?;
    std::fs::rename(&temporary, file).map_err(|_| "cannot save")
}

/// A lock file next to the vault file, so two requests at once do not undo
/// each other. A lock older than 30 seconds is taken over.
struct FileLock(std::path::PathBuf);

impl FileLock {
    fn take(file: &Path) -> Option<Self> {
        let path = file.with_extension("lock");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        for _ in 0..100 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Some(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let old = std::fs::metadata(&path)
                        .and_then(|meta| meta.modified())
                        .ok()
                        .and_then(|time| time.elapsed().ok())
                        .is_some_and(|age| age > Duration::from_secs(30));
                    if old {
                        let _ = std::fs::remove_file(&path);
                    } else {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Where the vault keeps its secrets: `$XDG_DATA_HOME/rustmail-vault/vault.json`
/// or `~/.local/share/rustmail-vault/vault.json`.
pub fn vault_file() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".local/share"))
        })?;
    Some(base.join("rustmail-vault").join("vault.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Calls the vault side directly, as the qrexec service would.
    struct Loopback {
        file: std::path::PathBuf,
        remote: String,
        calls: AtomicUsize,
        down: std::sync::atomic::AtomicBool,
    }

    impl Transport for Loopback {
        fn call(&self, _qube: &str, operation: &str, request: &[u8]) -> Result<Vec<u8>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.down.load(Ordering::SeqCst) {
                return Err(unavailable(
                    "the vault qube refused the request or is not running",
                ));
            }
            Ok(serve(operation, &self.remote, request, &self.file))
        }
    }

    #[derive(Default)]
    struct Memory(Mutex<HashMap<(i64, &'static str), String>>);

    impl CredentialStore for Memory {
        fn store(&self, a: i64, s: Slot, secret: &str) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .insert((a, s.as_str()), secret.into());
            Ok(())
        }
        fn load(&self, a: i64, s: Slot) -> Result<String> {
            self.0
                .lock()
                .unwrap()
                .get(&(a, s.as_str()))
                .cloned()
                .ok_or_else(|| CoreError::Auth("no stored credential".into()))
        }
        fn delete(&self, a: i64, s: Slot) -> Result<()> {
            self.0.lock().unwrap().remove(&(a, s.as_str()));
            Ok(())
        }
        fn delete_all(&self, a: i64) -> Result<()> {
            self.0.lock().unwrap().retain(|(id, _), _| *id != a);
            Ok(())
        }
    }

    type Fixture = (
        Arc<Loopback>,
        Arc<Memory>,
        SwitchStore,
        Arc<Mutex<Option<String>>>,
    );

    fn setup(dir: &Path, qube: Option<&str>) -> Fixture {
        let transport = Arc::new(Loopback {
            file: dir.join("vault").join("vault.json"),
            remote: "mail".into(),
            calls: AtomicUsize::new(0),
            down: Default::default(),
        });
        let system = Arc::new(Memory::default());
        let chosen = Arc::new(Mutex::new(qube.map(str::to_owned)));
        let reader = Arc::clone(&chosen);
        let store = SwitchStore::new(
            system.clone(),
            transport.clone(),
            Box::new(move || reader.lock().unwrap().clone()),
        );
        (transport, system, store, chosen)
    }

    #[test]
    fn secrets_go_to_the_vault_and_not_to_this_qubes_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let (_t, system, store, _) = setup(dir.path(), Some("vault"));
        store.store(7, Slot::Password, "hunter2").unwrap();
        store.store(7, Slot::RefreshToken, "tok").unwrap();
        assert_eq!(store.load(7, Slot::Password).unwrap(), "hunter2");
        assert!(
            system.load(7, Slot::Password).is_err(),
            "nothing in the local keychain"
        );
        store.delete(7, Slot::Password).unwrap();
        assert!(matches!(
            store.load(7, Slot::Password),
            Err(CoreError::Auth(_))
        ));
        store.delete_all(7).unwrap();
        assert!(matches!(
            store.load(7, Slot::RefreshToken),
            Err(CoreError::Auth(_))
        ));
        store.check_available().unwrap();
        // The file the vault keeps is private.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("vault/vault.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn without_a_vault_qube_the_local_keychain_is_used_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let (transport, system, store, chosen) = setup(dir.path(), None);
        store.store(1, Slot::Password, "pw").unwrap();
        assert_eq!(system.load(1, Slot::Password).unwrap(), "pw");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
        // Choosing a vault applies at once, without a restart.
        *chosen.lock().unwrap() = Some("vault".into());
        assert!(store.load(1, Slot::Password).is_err());
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_loaded_secret_is_cached_for_a_short_time_and_a_down_vault_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let (transport, _s, store, _) = setup(dir.path(), Some("vault"));
        store.store(2, Slot::Password, "pw").unwrap();
        let before = transport.calls.load(Ordering::SeqCst);
        for _ in 0..5 {
            assert_eq!(store.load(2, Slot::Password).unwrap(), "pw");
        }
        assert_eq!(
            transport.calls.load(Ordering::SeqCst),
            before,
            "answered from memory"
        );
        // An account never stored asks the vault, and a vault that is down
        // says so, with the reason, as "store unavailable".
        transport.down.store(true, Ordering::SeqCst);
        let error = store.load(3, Slot::Password).unwrap_err();
        assert!(
            matches!(error, CoreError::CredentialStoreUnavailable(_)),
            "{error}"
        );
        // The cached one is still readable.
        assert_eq!(store.load(2, Slot::Password).unwrap(), "pw");
        // After the lifetime it asks again (here a zero lifetime).
        let expiring = VaultClient::new(transport.clone(), Duration::ZERO);
        transport.down.store(false, Ordering::SeqCst);
        expiring.store("vault", 9, Slot::Password, "x").unwrap();
        let before = transport.calls.load(Ordering::SeqCst);
        expiring.load("vault", 9, Slot::Password).unwrap();
        assert_eq!(transport.calls.load(Ordering::SeqCst), before + 1);
        expiring.forget();
    }

    #[test]
    fn copying_moves_nothing_out_of_the_local_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let (_t, system, store, chosen) = setup(dir.path(), None);
        system.store(4, Slot::Password, "a").unwrap();
        system.store(4, Slot::SmtpPassword, "b").unwrap();
        system.store(0, Slot::AiApiKey, "c").unwrap();
        // No vault chosen: refused.
        assert!(store.copy_to_vault(&[4]).is_err());
        *chosen.lock().unwrap() = Some("vault".into());
        assert_eq!(store.copy_to_vault(&[4]).unwrap(), 3);
        assert_eq!(store.load(4, Slot::SmtpPassword).unwrap(), "b");
        assert_eq!(
            system.load(4, Slot::Password).unwrap(),
            "a",
            "the local copies stay"
        );
    }

    #[test]
    fn hostile_requests_get_a_refusal_never_a_panic_and_qubes_stay_apart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("v").join("vault.json");
        let refused = |operation: &str, remote: &str, body: &[u8]| {
            let answer: Answer =
                serde_json::from_slice(&serve(operation, remote, body, &file)).unwrap();
            assert!(!answer.ok, "{operation} {body:?}");
            answer.error.unwrap_or_default()
        };
        refused("get", "mail", b"not json");
        refused("shell", "mail", b"{\"v\":1}");
        refused("get", "mail", b"{\"v\":2,\"slot\":\"password\"}");
        refused("get", "mail", b"{\"v\":1,\"slot\":\"../../etc\"}");
        refused("set", "mail", &vec![b'x'; 70_000]);
        let big = format!(
            "{{\"v\":1,\"account\":1,\"slot\":\"password\",\"secret\":\"{}\"}}",
            "x".repeat(40_000)
        );
        assert_eq!(refused("set", "mail", big.as_bytes()), "secret too large");
        assert_eq!(
            refused(
                "get",
                "mail",
                b"{\"v\":1,\"account\":1,\"slot\":\"password\"}"
            ),
            "not_found"
        );
        // Two calling qubes do not see each other's secrets; a name with odd
        // characters is "unknown".
        let set = |remote: &str, secret: &str| {
            serve(
                "set",
                remote,
                format!("{{\"v\":1,\"account\":1,\"slot\":\"password\",\"secret\":\"{secret}\"}}")
                    .as_bytes(),
                &file,
            )
        };
        set("work", "w");
        set("personal", "p");
        set("bad name; rm", "u");
        let get = |remote: &str| {
            let answer: Answer = serde_json::from_slice(&serve(
                "get",
                remote,
                b"{\"v\":1,\"account\":1,\"slot\":\"password\"}",
                &file,
            ))
            .unwrap();
            answer.secret
        };
        assert_eq!(get("work").as_deref(), Some("w"));
        assert_eq!(get("personal").as_deref(), Some("p"));
        assert_eq!(get("other-name").as_deref(), None);
        assert_eq!(
            get("also bad").as_deref(),
            Some("u"),
            "all odd names share one namespace"
        );
        // A damaged vault file is reported, not overwritten.
        std::fs::write(&file, "{").unwrap();
        assert_eq!(
            refused(
                "get",
                "work",
                b"{\"v\":1,\"account\":1,\"slot\":\"password\"}"
            ),
            "the vault file is damaged"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"{");
    }

    #[test]
    fn the_real_transport_refuses_bad_names_and_a_missing_program_without_a_shell() {
        let qrexec = Qrexec;
        assert!(qrexec.call("@dispvm", "get", b"{}").is_err());
        assert!(qrexec.call("-x", "get", b"{}").is_err());
        assert!(qrexec.call("vault", "get; reboot", b"{}").is_err());
    }
}
