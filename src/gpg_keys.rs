//! Settings > Storage > OpenPGP keys: a manager for the keys of the GnuPG
//! installed on this computer, with Qubes OS Split GPG support (public keys
//! come from the backend qube, which keeps the secret ones and approves each
//! use). Every action runs GnuPG; no secret key enters this app, and private
//! keys are never exported.
use super::*;
use rustmail_core::mail_security::{
    DEFAULT_KEYSERVER, Gpg, KeyKind, KeyRow, Lifetime, OwnerTrust,
    keyserver,
    split_gpg::{self, Role},
    user_id,
};
use slint::{ModelRc, VecModel};
use std::time::Duration;

fn lifetime(index: i32) -> Lifetime {
    match index {
        0 => Lifetime::Never,
        1 => Lifetime::Years(1),
        3 => Lifetime::Years(5),
        _ => Lifetime::Years(2),
    }
}

fn kind(index: i32) -> KeyKind {
    usize::try_from(index)
        .ok()
        .and_then(|i| KeyKind::ALL.get(i).copied())
        .unwrap_or(KeyKind::Curve25519)
}

/// `yyyy-mm-dd` (UTC) of a Unix time.
fn day(seconds: i64) -> String {
    let z = seconds.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let date = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{date:02}")
}

fn grouped(fingerprint: &str) -> String {
    fingerprint
        .as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The three lines of a row: who, what, and its state.
fn describe(row: &KeyRow, now: i64) -> (String, String, String) {
    let title = row
        .user_ids
        .first()
        .cloned()
        .unwrap_or_else(|| "(no user ID)".into());
    let mut detail = format!(
        "{} · {} · created {} · {}",
        grouped(&row.fingerprint),
        row.algorithm,
        day(row.created),
        match row.expires {
            Some(when) => format!("expires {}", day(when)),
            None => "does not expire".into(),
        }
    );
    if !row.subkeys.is_empty() {
        let subs = row
            .subkeys
            .iter()
            .map(|sub| sub.algorithm.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        detail.push_str(&format!(" · subkeys: {subs}"));
    }
    if row.user_ids.len() > 1 {
        detail.push_str(&format!(" · {} more user IDs", row.user_ids.len() - 1));
    }
    let mut badge = if row.primary_secret_missing {
        "private subkeys only".to_owned()
    } else if row.has_secret {
        "private key".to_owned()
    } else {
        "public key".to_owned()
    };
    match OwnerTrust::from_letter(row.owner_trust) {
        OwnerTrust::Unknown => {}
        OwnerTrust::Never => badge.push_str(" · owner trust: never"),
        OwnerTrust::Marginal => badge.push_str(" · owner trust: marginal"),
        OwnerTrust::Full => badge.push_str(" · owner trust: full"),
        OwnerTrust::Ultimate => badge.push_str(" · owner trust: ultimate"),
    }
    if row.validity == 'r' {
        badge.push_str(" · revoked");
    } else if row.validity == 'e' || row.expires.is_some_and(|when| when <= now) {
        badge.push_str(" · expired");
    }
    (title, detail, badge)
}

fn rows(keys: &[KeyRow]) -> Vec<GpgKeyRow> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    keys.iter()
        .map(|key| {
            let (title, detail, badge) = describe(key, now);
            GpgKeyRow {
                fingerprint: key.fingerprint.clone().into(),
                title: title.into(),
                detail: detail.into(),
                badge: badge.into(),
                post_quantum: key.post_quantum(),
                has_secret: key.has_secret,
                user_ids: ModelRc::new(VecModel::from(
                    key.user_ids
                        .iter()
                        .map(|id| id.as_str().into())
                        .collect::<Vec<slint::SharedString>>(),
                )),
            }
        })
        .collect()
}

/// GnuPG as this machine uses it: in a Split GPG backend qube whose
/// configuration keeps the keys in another folder, that folder.
fn engine() -> Gpg {
    if split_gpg::role() == Role::Backend
        && let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from)
        && let Some(folder) = split_gpg::load_backend_config(&home).gnupghome
        && std::fs::metadata(&folder).is_ok_and(|meta| meta.is_dir())
    {
        return Gpg::with_home(folder);
    }
    Gpg::default()
}

/// What the backend configuration means, one sentence per line.
fn backend_notes() -> String {
    if split_gpg::role() != Role::Backend {
        return String::new();
    }
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .map(|home| split_gpg::describe_config(&split_gpg::load_backend_config(&home)).join("\n"))
        .unwrap_or_default()
}

/// Loads GnuPG's version and keys and shows them.
async fn refresh(weak: &slint::Weak<AppWindow>) -> Result<(), String> {
    let gpg = engine();
    let info = gpg.info().await.map_err(|e| e.to_string())?;
    let keys = gpg.key_rows().await.map_err(|e| e.to_string())?;
    let engine = format!(
        "GnuPG {} · post-quantum hybrid keys: {}",
        info.version,
        if info.post_quantum {
            "available"
        } else {
            "not available (GnuPG 2.5 or newer is needed)"
        }
    );
    let post_quantum = info.post_quantum;
    let _ = weak.upgrade_in_event_loop(move |app| {
        let ui = app.global::<GpgKeysUi>();
        ui.set_engine(engine.into());
        ui.set_post_quantum_available(post_quantum);
        ui.set_rows(ModelRc::new(VecModel::from(rows(&keys))));
        ui.set_selected(-1);
    });
    Ok(())
}

async fn read_bounded(path: &std::path::Path, limit: u64) -> Result<Vec<u8>, String> {
    use tokio::io::AsyncReadExt;
    let mut data = Vec::new();
    tokio::fs::File::open(path)
        .await
        .map_err(|e| e.to_string())?
        .take(limit + 1)
        .read_to_end(&mut data)
        .await
        .map_err(|e| e.to_string())?;
    if data.len() as u64 > limit {
        return Err("The file is larger than the allowed size.".into());
    }
    Ok(data)
}

/// Writes the two files Split GPG clients import, into `folder`.
async fn write_exports(gpg: &Gpg, folder: &std::path::Path) -> Result<(), String> {
    let keys = gpg.export_all_public().await.map_err(|e| e.to_string())?;
    let trust = gpg.export_ownertrust().await.map_err(|e| e.to_string())?;
    tokio::fs::write(folder.join(split_gpg::PUBLIC_EXPORT), keys)
        .await
        .map_err(|e| e.to_string())?;
    tokio::fs::write(folder.join(split_gpg::TRUST_EXPORT), trust)
        .await
        .map_err(|e| e.to_string())
}

async fn act(action: &str, a: &str, b: &str) -> Result<String, String> {
    let gpg = engine();
    match action {
        "refresh" => Ok("Keys loaded. Verify fingerprints before trusting a key.".into()),
        "import-file" => {
            let Some(file) = rfd::AsyncFileDialog::new()
                .set_title("Import OpenPGP keys")
                .pick_file()
                .await
            else {
                return Ok("Cancelled.".into());
            };
            let data = read_bounded(file.path(), 16 * 1024 * 1024).await?;
            gpg.import_keyring(&data).await.map_err(|e| e.to_string())?;
            Ok("Keys imported. Verify their fingerprints before trusting them.".into())
        }
        "export" => {
            let data = gpg.export_public_key(a).await.map_err(|e| e.to_string())?;
            match rfd::AsyncFileDialog::new()
                .set_file_name("public-key.asc")
                .save_file()
                .await
            {
                Some(file) => {
                    file.write(&data).await.map_err(|e| e.to_string())?;
                    Ok("Public key exported.".into())
                }
                None => Ok("Cancelled.".into()),
            }
        }
        "set-expiry" => {
            let index = b.parse::<i32>().unwrap_or(2);
            gpg.set_expiry(a, lifetime(index))
                .await
                .map_err(|e| e.to_string())?;
            Ok("Expiry changed. Send the updated public key to the people who use it.".into())
        }
        "delete" => {
            gpg.delete_key(a, b == "secret")
                .await
                .map_err(|e| e.to_string())?;
            Ok("Key deleted.".into())
        }
        "set-trust" => {
            let trust = b
                .parse::<i32>()
                .ok()
                .and_then(OwnerTrust::from_index)
                .ok_or("Choose a trust level.")?;
            gpg.set_owner_trust(a, trust)
                .await
                .map_err(|e| e.to_string())?;
            Ok("Trust saved on this computer only. It is never uploaded.".into())
        }
        "find-online" => {
            gpg.find_online(a, b).await.map_err(|e| e.to_string())?;
            Ok("Key found and added. Compare its fingerprint with one you got from its owner by another way before you trust it.".into())
        }
        "publish" => {
            gpg.publish_key(a, b).await.map_err(|e| e.to_string())?;
            Ok("Public key sent to the key server. Many servers ask you to confirm the address by email before they show it.".into())
        }
        "revoke-cert" => {
            let data = gpg
                .revocation_certificate(a)
                .await
                .map_err(|e| e.to_string())?;
            let name = format!("revocation-{}.asc", a.chars().take(16).collect::<String>());
            match rfd::AsyncFileDialog::new()
                .set_title("Save the revocation certificate")
                .set_file_name(name)
                .save_file()
                .await
            {
                Some(file) => {
                    file.write(&data).await.map_err(|e| e.to_string())?;
                    Ok("Revocation certificate saved. Keep it private and offline: anyone who has it can revoke this key.".into())
                }
                None => Ok("Cancelled.".into()),
            }
        }
        "add-uid" => {
            let (name, email) = b.split_once('\n').unwrap_or(("", b));
            let id = user_id(name, email).map_err(|e| e.to_string())?;
            gpg.add_user_id(a, &id).await.map_err(|e| e.to_string())?;
            Ok("User ID added. Send the updated public key to the people who use it.".into())
        }
        "revoke-uid" => {
            gpg.revoke_user_id(a, b).await.map_err(|e| e.to_string())?;
            Ok("User ID revoked. Send the updated public key to the people who use it.".into())
        }
        "refresh-online" => {
            gpg.refresh_key(a, b).await.map_err(|e| e.to_string())?;
            Ok("Key refreshed from the key server.".into())
        }
        "mark-verified" => {
            gpg.mark_verified(a).await.map_err(|e| e.to_string())?;
            Ok("Marked as verified with a local signature that stays on this computer.".into())
        }
        "qubes-import" => {
            let home = std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .ok_or("No home folder.")?;
            let found = split_gpg::find_incoming(&home);
            let incoming = match found.as_slice() {
                [] => {
                    return Err("No keys found in ~/QubesIncoming. In the backend qube choose \"Save public keys for client qubes\" and \"Send to a qube\", or run qvm-copy on public-keys-export and ownertrust-export.".into());
                }
                [one] => one,
                _ => {
                    return Err("Several qubes sent keys. Remove the folders of the qubes you do not trust from ~/QubesIncoming, then try again.".into());
                }
            };
            let keys = read_bounded(&incoming.public_keys, 16 * 1024 * 1024).await?;
            gpg.import_keyring(&keys).await.map_err(|e| e.to_string())?;
            if let Some(path) = &incoming.ownertrust {
                let trust = read_bounded(path, 1024 * 1024).await?;
                gpg.import_ownertrust(&trust)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok(format!(
                "Imported the public keys sent by the qube {}. Signing and decrypting now go through it.",
                incoming.qube
            ))
        }
        "qubes-save" => {
            let Some(folder) = rfd::AsyncFileDialog::new()
                .set_title("Save the public keys and the trust file in a folder")
                .pick_folder()
                .await
            else {
                return Ok("Cancelled.".into());
            };
            write_exports(&gpg, folder.path()).await?;
            Ok(format!(
                "Saved {} and {}. Send both to the client qube with qvm-copy (the private keys were not exported).",
                split_gpg::PUBLIC_EXPORT,
                split_gpg::TRUST_EXPORT
            ))
        }
        "qubes-send" => {
            let folder = tempfile::Builder::new()
                .prefix("rustmail-splitgpg-")
                .tempdir()
                .map_err(|e| e.to_string())?;
            write_exports(&gpg, folder.path()).await?;
            let status = tokio::time::timeout(
                Duration::from_secs(600),
                tokio::process::Command::new("qvm-copy")
                    .arg(folder.path().join(split_gpg::PUBLIC_EXPORT))
                    .arg(folder.path().join(split_gpg::TRUST_EXPORT))
                    .stdin(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .status(),
            )
            .await
            .map_err(|_| "qvm-copy did not finish in time.".to_owned())?
            .map_err(|e| format!("qvm-copy: {e}"))?;
            if status.success() {
                Ok("Sent the public keys and the trust file. In the client qube, choose \"Import keys sent by the backend qube\".".into())
            } else {
                Err(format!("qvm-copy ended with {status}."))
            }
        }
        _ => Err("Unknown key action.".into()),
    }
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let ui = app.global::<GpgKeysUi>();
    let (weak, rt, state) = (app.as_weak(), Rc::clone(runtime), Rc::clone(state));
    ui.on_command(move |action, a, b| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<GpgKeysUi>();
        let action = action.to_string();
        match action.as_str() {
            "close" => {
                ui.set_open(false);
                ui.set_create_open(false);
                return;
            }
            "open" => {
                ui.set_role(match split_gpg::role() {
                    Role::None => 0,
                    Role::Client => 1,
                    Role::Backend => 2,
                });
                ui.set_qubes_copy_available(split_gpg::qvm_copy_available());
                ui.set_backend_notes(backend_notes().into());
                if ui.get_keyserver().is_empty() {
                    ui.set_keyserver(DEFAULT_KEYSERVER.into());
                }
                // The key server chosen last time.
                if let Some(core) = state.borrow().core.as_ref().map(|c| c.file_core()) {
                    let weak = weak.clone();
                    rt.spawn(async move {
                        let Ok(settings) = core.get_settings().await else {
                            return;
                        };
                        if settings.gpg_keyserver.is_empty() {
                            return;
                        }
                        let _ = weak.upgrade_in_event_loop(move |app| {
                            app.global::<GpgKeysUi>()
                                .set_keyserver(settings.gpg_keyserver.into());
                        });
                    });
                }
                ui.set_status("".into());
                ui.set_create_open(false);
                ui.set_open(true);
            }
            _ => {}
        }
        if ui.get_busy() {
            return;
        }
        ui.set_busy(true);
        let weak = weak.clone();
        let (a, b) = (a.to_string(), b.to_string());
        // A key server that works is kept for next time.
        let remember = matches!(action.as_str(), "find-online" | "publish" | "refresh-online")
            .then(|| state.borrow().core.clone())
            .flatten()
            .filter(|_| keyserver(&b).is_ok());
        let server = b.trim().to_owned();
        rt.spawn(async move {
            if let Some(core) = remember {
                let _ = core.set_gpg_keyserver(server).await;
            }
            let result = if matches!(action.as_str(), "open" | "refresh") {
                Ok("Keys loaded. Verify fingerprints before trusting a key.".to_owned())
            } else {
                act(&action, &a, &b).await
            };
            let result = match result {
                Ok(text) => refresh(&weak).await.map(|()| text),
                Err(error) => Err(error),
            };
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<GpgKeysUi>();
                ui.set_busy(false);
                ui.set_status(result.unwrap_or_else(|e| e).into());
            });
        });
    });
    let (weak, rt) = (app.as_weak(), Rc::clone(runtime));
    ui.on_create(move |name, email, kind_index, lifetime_index| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<GpgKeysUi>();
        if ui.get_busy() {
            return;
        }
        let kind = kind(kind_index);
        if kind.post_quantum() && !ui.get_post_quantum_available() {
            ui.set_status("The installed GnuPG cannot make post-quantum keys.".into());
            return;
        }
        let id = match user_id(name.as_str(), email.as_str()) {
            Ok(id) => id,
            Err(error) => {
                ui.set_status(error.to_string().into());
                return;
            }
        };
        ui.set_busy(true);
        let weak = weak.clone();
        let life = lifetime(lifetime_index);
        rt.spawn(async move {
            let result = engine()
                .create_key(&id, kind, life)
                .await
                .map(|(fingerprint, subkey)| {
                    if subkey {
                        format!(
                            "Key created ({}). GnuPG saved a revocation certificate in the openpgp-revocs.d folder of its home folder; keep a copy with your backup.",
                            grouped(&fingerprint)
                        )
                    } else {
                        format!(
                            "Key created ({}) but its encryption subkey could not be added; add one with GnuPG.",
                            grouped(&fingerprint)
                        )
                    }
                })
                .map_err(|e| e.to_string());
            let result = match result {
                Ok(text) => refresh(&weak).await.map(|()| text),
                Err(error) => Err(error),
            };
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<GpgKeysUi>();
                ui.set_busy(false);
                if result.is_ok() {
                    ui.set_create_open(false);
                }
                ui.set_status(result.unwrap_or_else(|e| e).into());
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_utc_calendar_days() {
        assert_eq!(day(0), "1970-01-01");
        assert_eq!(day(1_700_000_000), "2023-11-14");
        assert_eq!(day(951_782_400), "2000-02-29");
        assert_eq!(day(-86_400), "1969-12-31");
    }

    #[test]
    fn fingerprints_are_shown_in_groups_of_four() {
        assert_eq!(grouped("0123456789ABCDEF"), "0123 4567 89AB CDEF");
    }

    #[test]
    fn a_row_says_who_what_and_its_state() {
        let key = KeyRow {
            fingerprint: "0123456789ABCDEF0123456789ABCDEF01234567".into(),
            user_ids: vec!["Ada <ada@example.org>".into(), "Ada <a@work.example>".into()],
            algorithm: "ed25519".into(),
            created: 1_700_000_000,
            expires: Some(1_800_000_000),
            validity: 'u',
            has_secret: true,
            primary_secret_missing: true,
            subkeys: vec![rustmail_core::mail_security::SubKey {
                algorithm: "ky768_cv25519".into(),
                capabilities: "e".into(),
                expires: None,
                post_quantum: true,
            }],
            ..KeyRow::default()
        };
        let (title, detail, badge) = describe(&key, 1_750_000_000);
        assert_eq!(title, "Ada <ada@example.org>");
        assert!(detail.contains("0123 4567"));
        assert!(detail.contains("created 2023-11-14"));
        assert!(detail.contains("subkeys: ky768_cv25519"));
        assert!(detail.contains("1 more user IDs"));
        assert_eq!(badge, "private subkeys only");
        let (_, _, expired) = describe(&key, 1_900_000_000);
        assert!(expired.ends_with("expired"));
        let mut revoked = key.clone();
        revoked.validity = 'r';
        revoked.has_secret = false;
        revoked.primary_secret_missing = false;
        assert_eq!(describe(&revoked, 0).2, "public key · revoked");
    }

    #[test]
    fn the_menu_order_matches_the_key_kinds() {
        assert_eq!(kind(0), KeyKind::Default);
        assert_eq!(kind(1), KeyKind::Curve25519);
        assert_eq!(kind(5), KeyKind::Curve25519Kyber768);
        assert_eq!(kind(6), KeyKind::Curve448Kyber1024);
        assert_eq!(kind(99), KeyKind::Curve25519);
        assert_eq!(lifetime(0), Lifetime::Never);
        assert_eq!(lifetime(3), Lifetime::Years(5));
    }
}
