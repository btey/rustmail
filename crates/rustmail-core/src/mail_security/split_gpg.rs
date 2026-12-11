//! Qubes OS "Split GPG 2" awareness.
//!
//! In Split GPG 2 the secret subkeys live in a *backend* qube (`qubes-gpg-server`);
//! a *client* qube has the `split-gpg2-client` service enabled, which makes the
//! ordinary `gpg` (and so this app) sign and decrypt through the backend. Every
//! operation waits for the user's consent in the backend qube. The client holds
//! public keys only, so it cannot create, certify, extend or delete secret keys.
//! See <https://doc.qubes-os.org/en/latest/user/security-in-qubes/split-gpg-2.html>.
//!
//! Nothing here talks to GnuPG: it only decides which role this qube has, so
//! the rest of the app can offer the right actions and wait long enough.
use std::path::{Path, PathBuf};

/// Where Qubes publishes the services enabled for a qube.
pub const SERVICE_DIR: &str = "/var/run/qubes-service";
/// Present in every Qubes qube.
pub const MARKER: &str = "/usr/share/qubes/marker-vm";
/// The two files the backend exports and the client imports.
pub const PUBLIC_EXPORT: &str = "public-keys-export";
pub const TRUST_EXPORT: &str = "ownertrust-export";
const MAX_EXPORT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Not Qubes, or a qube without Split GPG: normal GnuPG.
    None,
    /// Keys are in another qube; this one asks it to sign and decrypt.
    Client,
    /// This qube holds the secret keys for client qubes.
    Backend,
}

/// What the environment shows. Injected so it can be tested.
pub struct Facts<'a> {
    pub override_value: Option<&'a str>,
    pub client_service: bool,
    pub qubes_vm: bool,
    pub server_installed: bool,
}

/// `RUSTMAIL_SPLIT_GPG=client|backend|off` wins over detection, for setups
/// the detection does not know.
pub fn decide(facts: &Facts<'_>) -> Role {
    match facts.override_value.map(str::trim) {
        Some("client") => return Role::Client,
        Some("backend") => return Role::Backend,
        Some("off") => return Role::None,
        _ => {}
    }
    if facts.client_service {
        Role::Client
    } else if facts.qubes_vm && facts.server_installed {
        Role::Backend
    } else {
        Role::None
    }
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

/// The role of this machine, found once.
pub fn role() -> Role {
    static ROLE: std::sync::OnceLock<Role> = std::sync::OnceLock::new();
    *ROLE.get_or_init(|| {
        let override_value = std::env::var("RUSTMAIL_SPLIT_GPG").ok();
        decide(&Facts {
            override_value: override_value.as_deref(),
            client_service: Path::new(SERVICE_DIR).join("split-gpg2-client").exists(),
            qubes_vm: Path::new(MARKER).exists(),
            server_installed: on_path("qubes-gpg-server"),
        })
    })
}

/// True when this system has `qvm-copy` (any Qubes qube).
pub fn qvm_copy_available() -> bool {
    on_path("qvm-copy")
}

/// One qube's exported keys found in `~/QubesIncoming`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incoming {
    pub qube: String,
    pub public_keys: PathBuf,
    pub ownertrust: Option<PathBuf>,
}

fn plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= MAX_EXPORT_BYTES
    })
}

/// Looks for `public-keys-export` (and `ownertrust-export`) that a backend
/// qube sent with `qvm-copy`, in `<home>/QubesIncoming/<qube>/`. Links and
/// files over 16 MiB are ignored.
pub fn find_incoming(home: &Path) -> Vec<Incoming> {
    let root = home.join("QubesIncoming");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        let public_keys = entry.path().join(PUBLIC_EXPORT);
        if !plain_file(&public_keys) {
            continue;
        }
        let ownertrust = Some(entry.path().join(TRUST_EXPORT)).filter(|p| plain_file(p));
        found.push(Incoming {
            qube: entry.file_name().to_string_lossy().into_owned(),
            public_keys,
            ownertrust,
        });
    }
    found.sort_by(|a, b| a.qube.cmp(&b.qube));
    found
}

/// What the backend qube's Split GPG 2 configuration says that matters here:
/// where the keys are and which clients are approved without asking.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackendConfig {
    /// `gnupghome` of the `[DEFAULT]` section, when set.
    pub gnupghome: Option<PathBuf>,
    /// `isolated_gnupghome` is set: each client has its own key folder.
    pub isolated: bool,
    /// `(who, option, value)` for every auto-accept option that is not `no`;
    /// `who` is `all clients` or a qube name.
    pub auto_accept: Vec<(String, String, String)>,
}

const AUTO_OPTIONS: [&str; 3] = ["autoaccept", "pksign_autoaccept", "pkdecrypt_autoaccept"];

/// Reads the INI text of `qubes-split-gpg2.conf`: `[DEFAULT]` and
/// `[client:NAME]` sections, `option = value` lines, `#` and `;` comments.
pub fn parse_config(text: &str) -> BackendConfig {
    let mut config = BackendConfig::default();
    let mut scope = "all clients".to_owned();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let section = section.trim();
            scope = match section.strip_prefix("client:") {
                Some(name) if !name.trim().is_empty() && name.len() <= 64 => name.trim().to_owned(),
                _ if section.eq_ignore_ascii_case("default") => "all clients".to_owned(),
                _ => String::new(),
            };
            continue;
        }
        if scope.is_empty() {
            continue;
        }
        let Some((option, value)) = line.split_once(['=', ':']) else {
            continue;
        };
        let (option, value) = (option.trim().to_ascii_lowercase(), value.trim());
        if scope == "all clients" {
            match option.as_str() {
                "gnupghome" if value.starts_with('/') && !value.contains("..") => {
                    config.gnupghome = Some(PathBuf::from(value));
                }
                "isolated_gnupghome" if !value.is_empty() => config.isolated = true,
                _ => {}
            }
        }
        if AUTO_OPTIONS.contains(&option.as_str()) {
            config
                .auto_accept
                .retain(|(who, name, _)| !(who == &scope && name == &option));
            if !value.eq_ignore_ascii_case("no") && !value.is_empty() {
                config
                    .auto_accept
                    .push((scope.clone(), option, value.to_owned()));
            }
        }
    }
    config
}

/// The configuration of this backend qube: the files in `conf.d` (in name
/// order), then the main file, which wins. Links, files over 64 KiB and more
/// than 32 drop-ins are ignored.
pub fn load_backend_config(home: &Path) -> BackendConfig {
    let dir = home.join(".config/qubes-split-gpg2");
    let read = |path: &Path| -> Option<String> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        (meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= 64 * 1024)
            .then(|| std::fs::read_to_string(path).ok())
            .flatten()
    };
    let mut text = String::new();
    let mut drop_ins: Vec<PathBuf> = std::fs::read_dir(dir.join("conf.d"))
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "conf"))
                .collect()
        })
        .unwrap_or_default();
    drop_ins.sort();
    for path in drop_ins.iter().take(32) {
        if let Some(part) = read(path) {
            text.push_str(&part);
            text.push('\n');
        }
    }
    if let Some(main) = read(&dir.join("qubes-split-gpg2.conf")) {
        text.push_str(&main);
    }
    parse_config(&text)
}

/// Plain sentences about the configuration, for the key manager.
pub fn describe_config(config: &BackendConfig) -> Vec<String> {
    let mut notes = Vec::new();
    for (who, option, value) in &config.auto_accept {
        let what = match option.as_str() {
            "pksign_autoaccept" => "signing requests",
            "pkdecrypt_autoaccept" => "decrypt requests",
            _ => "all requests",
        };
        notes.push(format!(
            "{who}: {what} are approved without asking ({option} = {value})"
        ));
    }
    if notes.is_empty() {
        notes.push("Every request from a client asks for your approval.".into());
    }
    if let Some(path) = &config.gnupghome {
        notes.push(format!("Keys are kept in {}.", path.display()));
    }
    if config.isolated {
        notes.push(
            "Each client has its own key folder (isolated_gnupghome); this manager shows the default one."
                .into(),
        );
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(
        override_value: Option<&str>,
        client_service: bool,
        qubes_vm: bool,
        server_installed: bool,
    ) -> Facts<'_> {
        Facts {
            override_value,
            client_service,
            qubes_vm,
            server_installed,
        }
    }

    #[test]
    fn the_role_comes_from_the_enabled_service_or_the_installed_server() {
        assert_eq!(decide(&facts(None, false, false, false)), Role::None);
        assert_eq!(decide(&facts(None, true, true, false)), Role::Client);
        assert_eq!(decide(&facts(None, false, true, true)), Role::Backend);
        // A server program outside Qubes is not a backend qube.
        assert_eq!(decide(&facts(None, false, false, true)), Role::None);
        // A qube with only the client package but no service is a plain qube.
        assert_eq!(decide(&facts(None, false, true, false)), Role::None);
    }

    #[test]
    fn the_backend_config_gives_the_keys_folder_and_the_auto_accepted_clients() {
        let config = parse_config(
            "# comment\n[DEFAULT]\nautoaccept = no\ngnupghome = /home/user/keys\n\n\
             [client:personal]\nautoaccept = yes\npksign_autoaccept: 60\n\n\
             [client:work]\nautoaccept = no\n[other]\nautoaccept = yes\n",
        );
        assert_eq!(config.gnupghome, Some(PathBuf::from("/home/user/keys")));
        assert!(!config.isolated);
        assert_eq!(
            config.auto_accept,
            [
                ("personal".into(), "autoaccept".into(), "yes".into()),
                ("personal".into(), "pksign_autoaccept".into(), "60".into()),
            ]
        );
        let notes = describe_config(&config);
        assert!(notes[0].starts_with("personal: all requests"));
        assert!(notes[2].contains("/home/user/keys"));
        assert_eq!(
            describe_config(&BackendConfig::default()),
            ["Every request from a client asks for your approval."]
        );
        // A relative or climbing folder is not taken; isolated is noticed.
        let odd = parse_config("[DEFAULT]\ngnupghome = ../x\nisolated_gnupghome = /a\n");
        assert_eq!(odd.gnupghome, None);
        assert!(odd.isolated);
        // A later value for the same option wins.
        let later = parse_config("[DEFAULT]\nautoaccept = yes\nautoaccept = no\n");
        assert!(later.auto_accept.is_empty());
    }

    #[test]
    fn the_main_file_wins_over_drop_ins_and_links_are_ignored() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".config/qubes-split-gpg2");
        std::fs::create_dir_all(dir.join("conf.d")).unwrap();
        std::fs::write(dir.join("conf.d/10.conf"), "[client:a]\nautoaccept = yes\n").unwrap();
        std::fs::write(dir.join("conf.d/20.conf"), "[client:b]\nautoaccept = 30\n").unwrap();
        std::fs::write(
            dir.join("qubes-split-gpg2.conf"),
            "[client:a]\nautoaccept = no\n",
        )
        .unwrap();
        let config = load_backend_config(home.path());
        assert_eq!(
            config.auto_accept,
            [("b".into(), "autoaccept".into(), "30".into())]
        );
        assert_eq!(
            load_backend_config(&home.path().join("none")),
            BackendConfig::default()
        );
    }

    #[test]
    fn the_override_wins_and_unknown_values_are_ignored() {
        assert_eq!(
            decide(&facts(Some("client"), false, false, false)),
            Role::Client
        );
        assert_eq!(
            decide(&facts(Some("backend"), false, false, false)),
            Role::Backend
        );
        assert_eq!(decide(&facts(Some("off"), true, true, true)), Role::None);
        assert_eq!(
            decide(&facts(Some("maybe"), true, true, false)),
            Role::Client
        );
    }

    #[test]
    fn exports_are_found_per_qube_and_links_are_ignored() {
        let home = tempfile::tempdir().unwrap();
        let incoming = home.path().join("QubesIncoming");
        let vault = incoming.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(vault.join(PUBLIC_EXPORT), b"keys").unwrap();
        std::fs::write(vault.join(TRUST_EXPORT), b"trust").unwrap();
        let only_keys = incoming.join("work");
        std::fs::create_dir_all(&only_keys).unwrap();
        std::fs::write(only_keys.join(PUBLIC_EXPORT), b"keys").unwrap();
        std::fs::create_dir_all(incoming.join("empty")).unwrap();
        #[cfg(unix)]
        {
            let outside = home.path().join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join(PUBLIC_EXPORT), b"keys").unwrap();
            std::os::unix::fs::symlink(&outside, incoming.join("linked")).unwrap();
            let linked_file = incoming.join("work2");
            std::fs::create_dir_all(&linked_file).unwrap();
            std::os::unix::fs::symlink(
                outside.join(PUBLIC_EXPORT),
                linked_file.join(PUBLIC_EXPORT),
            )
            .unwrap();
        }
        let found = find_incoming(home.path());
        assert_eq!(
            found.iter().map(|i| i.qube.as_str()).collect::<Vec<_>>(),
            ["vault", "work"]
        );
        assert!(found[0].ownertrust.is_some());
        assert!(found[1].ownertrust.is_none());
        assert!(find_incoming(&home.path().join("nothing")).is_empty());
    }
}
