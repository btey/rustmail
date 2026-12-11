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
