//! Accounts-accessible key management using installed GnuPG. Passphrases typed
//! in the dialog go to GnuPG on standard input; without one, pinentry asks.
use super::*;
use rustmail_core::mail_security::{
    DEFAULT_KEYSERVER, Gpg, KeyAlgorithm, KeyCreationOptions, KeyCreationOutcome, KeyRow, KeyUsage,
    Lifetime, OwnerTrust, key_identity, keyserver,
    split_gpg::{self, Role},
};
use slint::{Model, ModelRc, VecModel};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zeroize::Zeroizing;

fn creation_options(request: &GpgCreateRequest) -> Result<KeyCreationOptions, String> {
    Ok(KeyCreationOptions {
        user_id: key_identity(&request.name, &request.email, &request.comment)
            .map_err(|e| e.to_string())?,
        primary: KeyAlgorithm::parse(&request.primary).map_err(|e| e.to_string())?,
        signing: request.signing,
        encryption: if request.encrypt {
            Some(KeyAlgorithm::parse(&request.encryption).map_err(|e| e.to_string())?)
        } else {
            None
        },
        lifetime: Lifetime::parse(&request.expiry).map_err(|e| e.to_string())?,
    })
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
    let remote = split_gpg::role() == Role::Client;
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
                identities: ModelRc::new(VecModel::from(
                    key.identities
                        .iter()
                        .map(|id| GpgIdentityRow {
                            value: id.value.clone().into(),
                            revoked: matches!(id.validity, 'r' | 'd'),
                        })
                        .collect::<Vec<_>>(),
                )),
                subkeys: ModelRc::new(VecModel::from(
                    key.subkeys
                        .iter()
                        .map(|sub| GpgSubkeyRow {
                            fingerprint: sub.fingerprint.clone().into(),
                            detail: format!(
                                "{}\n{} · {} · created {} · {} · {}",
                                grouped(&sub.fingerprint),
                                sub.algorithm,
                                sub.capabilities,
                                day(sub.created),
                                sub.expires.map_or_else(
                                    || "does not expire".into(),
                                    |t| format!("expires {}", day(t))
                                ),
                                if sub.hardware {
                                    "hardware-backed"
                                } else if sub.has_secret && !sub.secret_missing {
                                    "private key"
                                } else {
                                    "public key"
                                }
                            )
                            .into(),
                            revoked: matches!(sub.validity, 'r' | 'd'),
                        })
                        .collect::<Vec<_>>(),
                )),
                can_sign: if remote {
                    key.signing_capable(now)
                } else {
                    key.can_sign(now)
                },
                can_edit: key.has_secret && !key.primary_secret_missing && key.validity != 'r',
                can_backup: (key.has_secret && !key.primary_secret_missing && !key.hardware)
                    || key
                        .subkeys
                        .iter()
                        .any(|s| s.has_secret && !s.secret_missing && !s.hardware),
            }
        })
        .collect()
}

/// GnuPG as this machine uses it: in a Split GPG backend qube whose
/// configuration keeps the keys in another folder, that folder.
fn engine() -> Result<Gpg, String> {
    if split_gpg::role() == Role::Backend {
        let home = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .ok_or("No home folder.")?;
        if let Some(folder) = split_gpg::load_backend_config(&home).gnupghome {
            if !std::fs::metadata(&folder)
                .map_err(|e| format!("Cannot open the configured GnuPG home: {e}"))?
                .is_dir()
            {
                return Err("The configured GnuPG home is not a folder.".into());
            }
            return Ok(Gpg::with_home(folder));
        }
    }
    Ok(Gpg::default())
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

fn filter(ui: &GpgKeysUi, preferred: Option<&str>) {
    let old = usize::try_from(ui.get_selected())
        .ok()
        .and_then(|index| ui.get_rows().row_data(index))
        .map(|r| r.fingerprint.to_string());
    let query = ui.get_search().trim().to_lowercase();
    let keys: Vec<_> = ui
        .get_all_rows()
        .iter()
        .filter(|r| {
            format!("{} {} {} {}", r.title, r.detail, r.badge, r.fingerprint)
                .to_lowercase()
                .contains(&query)
                || r.user_ids
                    .iter()
                    .any(|id| id.to_lowercase().contains(&query))
        })
        .collect();
    let target = preferred.or(old.as_deref());
    let selected = target
        .and_then(|target| keys.iter().position(|r| r.fingerprint == target))
        .map_or(-1, |i| i as i32);
    ui.set_rows(ModelRc::new(VecModel::from(keys)));
    ui.set_selected(selected);
    if selected < 0 {
        ui.set_editor("".into());
    }
}

async fn refresh(weak: &slint::Weak<AppWindow>, preferred: Option<String>) -> Result<(), String> {
    let gpg = engine()?;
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
        let algorithms: Vec<_> = KeyAlgorithm::ALL
            .into_iter()
            .filter(|a| info.supports(*a))
            .collect();
        let primary: Vec<_> = algorithms
            .iter()
            .copied()
            .filter(|a| a.can_sign())
            .collect();
        let encryption: Vec<_> = algorithms
            .iter()
            .copied()
            .filter(|a| a.can_encrypt())
            .collect();
        let model = |values: &[KeyAlgorithm]| {
            ModelRc::new(VecModel::from(
                values
                    .iter()
                    .map(|a| GpgAlgorithmRow {
                        id: a.id().into(),
                        name: a.name().into(),
                    })
                    .collect::<Vec<_>>(),
            ))
        };
        let names = |values: &[KeyAlgorithm]| {
            ModelRc::new(VecModel::from(
                values
                    .iter()
                    .map(|a| slint::SharedString::from(a.name()))
                    .collect::<Vec<_>>(),
            ))
        };
        ui.set_primary_default(
            primary
                .iter()
                .position(|a| *a == KeyAlgorithm::Ed25519)
                .unwrap_or(0) as i32,
        );
        ui.set_encryption_default(
            encryption
                .iter()
                .position(|a| *a == KeyAlgorithm::X25519)
                .unwrap_or(0) as i32,
        );
        ui.set_primary_algorithms(model(&primary));
        ui.set_encryption_algorithms(model(&encryption));
        ui.set_subkey_algorithms(model(&algorithms));
        ui.set_primary_names(names(&primary));
        ui.set_encryption_names(names(&encryption));
        ui.set_subkey_names(names(&algorithms));
        ui.set_all_rows(ModelRc::new(VecModel::from(rows(&keys))));
        if preferred.is_some() {
            ui.set_search("".into());
        }
        filter(&ui, preferred.as_deref());
    });
    Ok(())
}

async fn read_bounded(path: &std::path::Path, limit: u64) -> Result<Zeroizing<Vec<u8>>, String> {
    use tokio::io::AsyncReadExt;
    let mut data = Zeroizing::new(Vec::new());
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

type PendingImport = Arc<Mutex<Option<Zeroizing<Vec<u8>>>>>;

#[derive(Default)]
struct Secrets {
    current: Zeroizing<String>,
    new: Zeroizing<String>,
    confirm: Zeroizing<String>,
}

/// Reads the typed passphrases and empties the fields.
fn take_secrets(ui: &GpgKeysUi<'_>) -> Secrets {
    let secrets = Secrets {
        current: Zeroizing::new(ui.get_passphrase().to_string()),
        new: Zeroizing::new(ui.get_new_passphrase().to_string()),
        confirm: Zeroizing::new(ui.get_confirm_passphrase().to_string()),
    };
    ui.set_passphrase("".into());
    ui.set_new_passphrase("".into());
    ui.set_confirm_passphrase("".into());
    secrets
}

/// An empty passphrase leaves the question to pinentry.
fn unlocked(gpg: Gpg, passphrase: Zeroizing<String>) -> Gpg {
    if passphrase.is_empty() {
        gpg
    } else {
        gpg.with_passphrase(passphrase)
    }
}

fn local_action_allowed(action: &str, scope: &str) -> bool {
    matches!(
        action,
        "refresh"
            | "import-file"
            | "import-confirm"
            | "export"
            | "set-trust"
            | "find-online"
            | "publish"
            | "refresh-online"
            | "mark-verified"
            | "qubes-import"
    ) || (action == "delete" && scope == "public")
}

async fn act(
    action: &str,
    a: &str,
    b: &str,
    weak: &slint::Weak<AppWindow>,
    pending: &PendingImport,
    secrets: Secrets,
) -> Result<String, String> {
    if split_gpg::role() == Role::Client && !local_action_allowed(action, b) {
        return Err("Manage private keys in the Split GPG backend qube.".into());
    }
    let gpg = if action == "passphrase" {
        engine()?
    } else {
        unlocked(engine()?, secrets.current.clone())
    };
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
            let keys = gpg
                .inspect_key_import(&data)
                .await
                .map_err(|e| e.to_string())?;
            if split_gpg::role() == Role::Client && keys.iter().any(|k| k.has_secret) {
                return Err("Private keys cannot be imported into a Split GPG client qube.".into());
            }
            *pending
                .lock()
                .map_err(|_| "The import buffer is unavailable.")? = Some(data);
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<GpgKeysUi>();
                ui.set_import_rows(ModelRc::new(VecModel::from(rows(&keys))));
                ui.set_import_open(true);
                ui.set_create_open(false);
                ui.set_editor("".into());
            });
            Ok("Review the keys, then confirm the import.".into())
        }
        "import-confirm" => {
            let data = pending
                .lock()
                .map_err(|_| "The import buffer is unavailable.")?
                .take()
                .ok_or("Choose a key file before importing.")?;
            if let Err(error) = gpg.import_keyring(&data).await {
                *pending
                    .lock()
                    .map_err(|_| "The import buffer is unavailable.")? = Some(data);
                return Err(error.to_string());
            }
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
            gpg.set_expiry(a, Lifetime::parse(b).map_err(|e| e.to_string())?)
                .await
                .map_err(|e| e.to_string())?;
            Ok("Expiry changed. Send the updated public key to the people who use it.".into())
        }
        "delete" => {
            if b == "secret-only" {
                gpg.delete_secret_key(a).await.map_err(|e| e.to_string())?;
            } else if matches!(b, "secret" | "public") {
                gpg.delete_key(a, b == "secret")
                    .await
                    .map_err(|e| e.to_string())?;
            } else {
                return Err("Choose which key material to delete.".into());
            }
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
            let name = format!("revocation-{}.asc", a.chars().take(16).collect::<String>());
            match rfd::AsyncFileDialog::new()
                .set_title("Save the revocation certificate")
                .set_file_name(name)
                .save_file()
                .await
            {
                Some(file) => {
                    gpg.save_revocation_certificate(a, file.path())
                        .await
                        .map_err(|e| e.to_string())?;
                    Ok("Revocation certificate saved. Keep it private and offline: anyone who has it can revoke this key.".into())
                }
                None => Ok("Cancelled.".into()),
            }
        }
        "export-secret" => {
            let Some(file) = rfd::AsyncFileDialog::new()
                .set_title("Back up private OpenPGP key")
                .set_file_name("private-key-backup.asc")
                .save_file()
                .await
            else {
                return Ok("Cancelled.".into());
            };
            gpg.export_secret_key_to(a, file.path())
                .await
                .map_err(|e| e.to_string())?;
            Ok("Private backup saved. Keep it offline and securely stored.".into())
        }
        "passphrase" => {
            if secrets.new.is_empty() || secrets.new != secrets.confirm {
                return Err("Enter the new passphrase twice.".into());
            }
            gpg.change_passphrase(a, &secrets.current, &secrets.new)
                .await
                .map_err(|e| e.to_string())?;
            Ok("Passphrase updated by GnuPG.".into())
        }
        "primary-uid" => {
            gpg.set_primary_user_id(a, b)
                .await
                .map_err(|e| e.to_string())?;
            Ok("Primary identity changed. Share the updated public key.".into())
        }
        "set-primary-expiry" => {
            gpg.set_primary_expiry(a, Lifetime::parse(b).map_err(|e| e.to_string())?)
                .await
                .map_err(|e| e.to_string())?;
            Ok("Primary key expiry changed. Share the updated public key.".into())
        }
        "set-subkey-expiry" => {
            let (subkey, expiry) = b.split_once('\n').ok_or("Choose a subkey and expiry.")?;
            gpg.set_subkey_expiry(
                a,
                subkey,
                Lifetime::parse(expiry).map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
            Ok("Subkey expiry changed. Share the updated public key.".into())
        }
        "add-subkey" => {
            let fields: Vec<_> = b.split('\n').collect();
            let [algorithm, usage, expiry] = fields.as_slice() else {
                return Err("Choose an algorithm, capability and expiry.".into());
            };
            let usage = match *usage {
                "0" => KeyUsage {
                    encrypt: true,
                    ..KeyUsage::default()
                },
                "1" => KeyUsage {
                    sign: true,
                    ..KeyUsage::default()
                },
                "2" => KeyUsage {
                    authenticate: true,
                    ..KeyUsage::default()
                },
                "3" => KeyUsage {
                    sign: true,
                    authenticate: true,
                    ..KeyUsage::default()
                },
                "4" => KeyUsage {
                    sign: true,
                    encrypt: true,
                    ..KeyUsage::default()
                },
                _ => return Err("Choose a valid subkey capability.".into()),
            };
            gpg.add_subkey(
                a,
                KeyAlgorithm::parse(algorithm).map_err(|e| e.to_string())?,
                usage,
                Lifetime::parse(expiry).map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
            Ok("Subkey added. Share the updated public key.".into())
        }
        "revoke-key" => {
            gpg.revoke_key(a).await.map_err(|e| e.to_string())?;
            Ok("Key revoked. Distribute the revoked public key to your contacts.".into())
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

async fn finish(
    weak: &slint::Weak<AppWindow>,
    result: Result<String, String>,
    preferred: Option<String>,
    creating: bool,
    importing: bool,
) {
    let succeeded = result.is_ok();
    let refreshed = refresh(weak, preferred).await;
    let (text, failed) = match (result, refreshed) {
        (Ok(text), Ok(())) => (text, false),
        (Err(error), Ok(())) => (error, true),
        (Ok(text), Err(error)) => (format!("{text}\nCould not refresh keys: {error}"), true),
        (Err(first), Err(second)) => (format!("{first}\nCould not refresh keys: {second}"), true),
    };
    let _ = weak.upgrade_in_event_loop(move |app| {
        let ui = app.global::<GpgKeysUi>();
        ui.set_busy(false);
        ui.set_status(text.into());
        ui.set_status_error(failed);
        if succeeded {
            ui.set_editor("".into());
            if creating {
                ui.set_create_open(false);
            }
            if importing {
                ui.set_import_open(false);
                ui.set_import_rows(ModelRc::default());
            }
        }
    });
}

fn identity_fields(value: &str) -> (String, String, String) {
    let (name, email) = match value
        .trim()
        .strip_suffix('>')
        .and_then(|v| v.rsplit_once('<'))
    {
        Some((name, email)) => (name.trim(), email.trim()),
        None => (value.trim(), ""),
    };
    let (name, comment) = match name.strip_suffix(')').and_then(|v| v.rsplit_once(" (")) {
        Some((name, comment)) => (name.trim(), comment.trim()),
        None => (name, ""),
    };
    (name.to_owned(), email.to_owned(), comment.to_owned())
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let ui = app.global::<GpgKeysUi>();
    let pending: PendingImport = Arc::new(Mutex::new(None));
    let (weak, rt, state) = (app.as_weak(), Rc::clone(runtime), Rc::clone(state));
    ui.on_command(move |action, a, b| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<GpgKeysUi>();
        let action = action.to_string();
        if ui.get_busy() { return; }
        match action.as_str() {
            "close" => {
                match pending.lock() {
                    Ok(mut data) => { *data = None; }
                    Err(_) => { ui.set_status("The import buffer is unavailable.".into()); ui.set_status_error(true); return; }
                }
                ui.set_open(false);
                ui.set_create_open(false);
                ui.set_import_open(false);
                ui.set_import_rows(ModelRc::default());
                ui.set_editor("".into());
                return;
            }
            "filter" => { filter(&ui, None); return; }
            "import-cancel" => {
                match pending.lock() {
                    Ok(mut data) => { *data = None; }
                    Err(_) => { ui.set_status("The import buffer is unavailable.".into()); ui.set_status_error(true); return; }
                }
                ui.set_import_open(false);
                ui.set_import_rows(ModelRc::default());
                return;
            }
            "prepare-identity" => {
                if split_gpg::role() == Role::Client {
                    ui.set_status("Manage private keys in the Split GPG backend qube.".into()); ui.set_status_error(true); return;
                }
                let (name, email, comment) = identity_fields(&b);
                ui.set_identity_name(name.into());
                ui.set_identity_email(email.into());
                ui.set_identity_comment(comment.into());
                ui.set_original_identity(b.clone());
                ui.set_target_fingerprint(a.clone());
                ui.set_editor("identity".into());
                ui.set_create_open(false);
                return;
            }
            "use-account" => {
                let (account_id, email, fingerprint) = (ui.get_account_id(), ui.get_account_email().to_string(), a.to_string());
                let weak = weak.clone();
                ui.set_busy(true);
                rt.spawn(async move {
                    let result = async {
                        let keys = engine()?.key_rows().await.map_err(|e| e.to_string())?;
                        let now = chrono::Utc::now().timestamp();
                        let remote = split_gpg::role() == Role::Client;
                        if !keys.iter().any(|k| k.fingerprint == fingerprint && if remote { k.signing_capable(now) } else { k.can_sign(now) }) {
                            return Err("Choose an unexpired signing key with available private material.".to_owned());
                        }
                        Ok(())
                    }.await;
                    let _ = weak.upgrade_in_event_loop(move |app| {
                        let ui = app.global::<GpgKeysUi>();
                        let account = app.global::<AccountMailPreferences>();
                        let result = result.and_then(|()| {
                            if account_id < 0 || account.get_account_id() != account_id
                                || account.get_account_label() != email || account.get_busy()
                                || account.get_privacy_system() == 2 {
                                return Err("The account changed or is not using OpenPGP. Reopen its key manager.".to_owned());
                            }
                            account.set_fingerprint(fingerprint.into());
                            Ok("Signing key selected. Save OpenPGP settings to apply it; signing and encryption policies have not changed.".to_owned())
                        });
                        ui.set_busy(false);
                        ui.set_status_error(result.is_err());
                        ui.set_status(result.unwrap_or_else(|e| e).into());
                    });
                });
                return;
            }
            "open" | "open-account" => {
                ui.set_search("".into());
                ui.set_editor("".into());
                ui.set_import_open(false);
                match pending.lock() {
                    Ok(mut data) => { *data = None; }
                    Err(_) => { ui.set_open(true); ui.set_status("The import buffer is unavailable.".into()); ui.set_status_error(true); return; }
                }
                if action == "open-account" {
                    let account = app.global::<AccountMailPreferences>();
                    ui.set_account_id(account.get_account_id());
                    ui.set_account_email(a.clone());
                } else {
                    ui.set_account_id(-1);
                    ui.set_account_email("".into());
                }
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
        let secrets = take_secrets(&ui);
        ui.set_busy(true);
        ui.set_status_error(false);
        let weak = weak.clone();
        let pending = Arc::clone(&pending);
        let (a, b) = (a.to_string(), b.to_string());
        // A key server that works is kept for next time.
        let remember = matches!(action.as_str(), "find-online" | "publish" | "refresh-online")
            .then(|| state.borrow().core.clone())
            .flatten()
            .filter(|_| keyserver(&b).is_ok());
        let server = b.trim().to_owned();
        rt.spawn(async move {
            let result = if let Some(core) = remember {
                core.set_gpg_keyserver(server).await.map_err(|e| e.to_string())
            } else { Ok(()) };
            let result = if let Err(error) = result { Err(error) }
            else if matches!(action.as_str(), "open" | "open-account" | "refresh") {
                Ok("Keys loaded. Verify fingerprints before trusting a key.".to_owned())
            } else {
                act(&action, &a, &b, &weak, &pending, secrets).await
            };
            let preferred = (action == "open-account" && !b.is_empty()).then_some(b);
            finish(&weak, result, preferred, false, action == "import-confirm").await;
        });
    });
    let (weak, rt) = (app.as_weak(), Rc::clone(runtime));
    ui.on_create(move |request| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<GpgKeysUi>();
        if ui.get_busy() {
            return;
        }
        if split_gpg::role() == Role::Client {
            ui.set_status("Create keys in the Split GPG backend qube.".into()); ui.set_status_error(true); return;
        }
        let options = match creation_options(&request) {
            Ok(options) => options,
            Err(error) => {
                ui.set_status(error.to_string().into());
                ui.set_status_error(true);
                return;
            }
        };
        let gpg = match engine() {
            Ok(gpg) => gpg,
            Err(error) => { ui.set_status(error.into()); ui.set_status_error(true); return; }
        };
        let secrets = take_secrets(&ui);
        if secrets.current.is_empty() || secrets.current != secrets.confirm {
            ui.set_status("Enter the new passphrase twice.".into());
            ui.set_status_error(true);
            return;
        }
        let gpg = unlocked(gpg, secrets.current);
        ui.set_busy(true);
        ui.set_status_error(false);
        let weak = weak.clone();
        rt.spawn(async move {
            let (result, preferred) = match gpg.create_key_with_options(&options).await {
                Ok(KeyCreationOutcome::Complete { fingerprint }) => (
                    Ok(format!("Key created ({}). Back up its private key and revocation certificate.", grouped(&fingerprint))),
                    Some(fingerprint)),
                Ok(KeyCreationOutcome::Partial { fingerprint, error }) => (
                    Err(format!("Primary key created ({}), but its encryption subkey was not added: {error}. Select this key and use Add subkey; do not create another primary key.", grouped(&fingerprint))),
                    Some(fingerprint)),
                Err(error) => (Err(format!("{error}. Check the refreshed key list before retrying; creation may have partially completed.")), None),
            };
            if preferred.is_some() {
                let _ = weak.upgrade_in_event_loop(|app| app.global::<GpgKeysUi>().set_create_open(false));
            }
            finish(&weak, result, preferred, true, false).await;
        });
    });
    let weak = app.as_weak();
    ui.on_validate_create(move |request| {
        let Some(app) = weak.upgrade() else {
            return false;
        };
        let ui = app.global::<GpgKeysUi>();
        let result = creation_options(&request).and_then(|options| {
            if !options.primary.can_sign() || split_gpg::role() == Role::Client {
                return Err(
                    "Choose a signing/certification algorithm on the key-owning computer.".into(),
                );
            }
            Ok(())
        });
        ui.set_status_error(result.is_err());
        match result {
            Ok(()) => {
                ui.set_status("".into());
                true
            }
            Err(error) => {
                ui.set_status(error.into());
                false
            }
        }
    });
    let (weak, rt) = (app.as_weak(), Rc::clone(runtime));
    ui.on_edit_identity(move |request| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<GpgKeysUi>();
        if ui.get_busy() {
            return;
        }
        if split_gpg::role() == Role::Client {
            ui.set_status("Manage private keys in the Split GPG backend qube.".into());
            ui.set_status_error(true);
            return;
        }
        let identity = match key_identity(&request.name, &request.email, &request.comment) {
            Ok(identity) => identity,
            Err(error) => {
                ui.set_status(error.to_string().into());
                ui.set_status_error(true);
                return;
            }
        };
        let gpg = match engine() {
            Ok(gpg) => gpg,
            Err(error) => {
                ui.set_status(error.into());
                ui.set_status_error(true);
                return;
            }
        };
        let gpg = unlocked(gpg, take_secrets(&ui).current);
        ui.set_busy(true);
        ui.set_status_error(false);
        let weak = weak.clone();
        rt.spawn(async move {
            let result = if request.original.is_empty() {
                gpg.add_user_id(&request.fingerprint, &identity).await
            } else {
                gpg.edit_user_id(
                    &request.fingerprint,
                    &request.original,
                    &identity,
                    request.make_primary,
                    request.revoke_previous,
                )
                .await
            }
            .map_err(|e| e.to_string());
            let result = if result.is_ok() && request.original.is_empty() && request.make_primary {
                gpg.set_primary_user_id(&request.fingerprint, &identity)
                    .await
                    .map_err(|e| format!("Identity added, but it could not be made primary: {e}"))
            } else {
                result
            };
            finish(
                &weak,
                result
                    .map(|()| "Identity saved. Share the updated public key.".into())
                    .map_err(|e| e.to_string()),
                None,
                false,
                false,
            )
            .await;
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
            user_ids: vec![
                "Ada <ada@example.org>".into(),
                "Ada <a@work.example>".into(),
            ],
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
                ..Default::default()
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
    fn imported_identities_are_prefilled_without_losing_comments() {
        assert_eq!(
            identity_fields("Ada (Work) <ada@example.org>"),
            ("Ada".into(), "ada@example.org".into(), "Work".into())
        );
        assert_eq!(identity_fields("Ada"), ("Ada".into(), "".into(), "".into()));
        let request = GpgCreateRequest {
            primary: "--command-fd".into(),
            expiry: "2y".into(),
            name: "Ada".into(),
            ..Default::default()
        };
        assert!(creation_options(&request).is_err());
    }
}
