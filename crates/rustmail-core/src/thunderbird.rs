//! Reading the mail accounts out of a Thunderbird profile's `prefs.js`, so a
//! person moving over does not have to type the servers again. Only the
//! settings are read (host, port, encryption, user name, address): Thunderbird
//! keeps passwords in its own store, which is not touched, and the person
//! types the password when adding the account.

use crate::models::ConnectionSecurity;
use std::collections::HashMap;

/// The largest `prefs.js` read; a real one is a few hundred KB.
pub const MAX_PREFS_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ACCOUNTS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Imap,
    Pop3,
}

impl Protocol {
    /// The name the account form uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Imap => "imap",
            Self::Pop3 => "pop3",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub host: String,
    pub port: u16,
    pub security: ConnectionSecurity,
    pub username: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThunderbirdAccount {
    /// The name Thunderbird shows for it.
    pub name: String,
    pub email: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub security: ConnectionSecurity,
    pub username: String,
    pub outgoing: Option<Outgoing>,
    /// Minutes between checks for new mail, when Thunderbird checks on a timer
    /// (`check_time` while `check_new_mail` is not false), 1 to 1440.
    pub check_minutes: Option<u32>,
    /// POP3: `Some(0)` leaves mail on the server for good, `Some(n)` deletes it
    /// after `n` days, `None` takes it off the server (`leave_on_server` off).
    pub pop3_leave_days: Option<u32>,
    /// POP3: skip messages larger than this many KiB (Claws Mail's size limit).
    pub pop3_max_size_kb: Option<u32>,
    /// The sign-in methods an account names (Claws Mail's `imap_auth_method`
    /// and `smtp_auth_method`); `None` leaves the form's choice (Automatic).
    pub imap_auth: Option<crate::models::ImapAuthMethod>,
    pub smtp_auth: Option<crate::models::SmtpAuthMethod>,
}

/// The value of a `user_pref("name", value);` line: a string, or a number or
/// boolean written as it is.
fn parse_value(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(inner) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                '/' => out.push('/'),
                // \uXXXX, with a surrogate pair for a character beyond the
                // first plane; a malformed escape makes the value unusable.
                'u' => {
                    let unit = |chars: &mut std::str::Chars<'_>| -> Option<u32> {
                        let hex: String = chars.by_ref().take(4).collect();
                        (hex.len() == 4).then(|| u32::from_str_radix(&hex, 16).ok())?
                    };
                    let first = unit(&mut chars)?;
                    let code = if (0xD800..0xDC00).contains(&first) {
                        if chars.next()? != '\\' || chars.next()? != 'u' {
                            return None;
                        }
                        let second = unit(&mut chars)?;
                        if !(0xDC00..0xE000).contains(&second) {
                            return None;
                        }
                        0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                    } else {
                        first
                    };
                    out.push(char::from_u32(code)?);
                }
                other => out.push(other),
            }
        }
        return Some(out);
    }
    (!text.is_empty() && !text.contains(['"', '(', ')'])).then(|| text.to_owned())
}

fn parse_prefs_map(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("user_pref(\"") else {
            continue;
        };
        let Some((name, value)) = rest.split_once("\",") else {
            continue;
        };
        let Some(value) = value.trim().strip_suffix(");").and_then(parse_value) else {
            continue;
        };
        map.insert(name.to_owned(), value);
    }
    map
}

/// Tag names and colours of a Thunderbird profile, by tag key. The five
/// default tags (`$label1` to `$label5`) are always there; `prefs.js` renames
/// them and adds the user's own (`mailnews.tags.<key>.tag` and `.color`).
pub fn tag_definitions(prefs: &str) -> HashMap<String, (String, String)> {
    let mut tags: HashMap<String, (String, String)> = [
        ("$label1", "Important", "#FF0000"),
        ("$label2", "Work", "#FF9900"),
        ("$label3", "Personal", "#009900"),
        ("$label4", "To Do", "#3333FF"),
        ("$label5", "Later", "#993399"),
    ]
    .into_iter()
    .map(|(key, name, color)| (key.to_owned(), (name.to_owned(), color.to_owned())))
    .collect();
    let map = parse_prefs_map(prefs);
    for (name, value) in &map {
        let Some(key) = name
            .strip_prefix("mailnews.tags.")
            .and_then(|rest| rest.strip_suffix(".tag"))
        else {
            continue;
        };
        let key_ok = !key.is_empty()
            && key.len() <= 64
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '$' | '_' | '-' | '.'));
        let tag = value.trim();
        if !key_ok
            || tag.is_empty()
            || tag.chars().count() > 60
            || tag.chars().any(char::is_control)
        {
            continue;
        }
        let color = map
            .get(&format!("mailnews.tags.{key}.color"))
            .map(|c| c.trim())
            .filter(|c| {
                c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|d| d.is_ascii_hexdigit())
            })
            .map(str::to_owned)
            .or_else(|| tags.get(key).map(|(_, color)| color.clone()))
            .unwrap_or_else(|| "#6b7280".to_owned());
        tags.insert(key.to_owned(), (tag.to_owned(), color));
    }
    tags
}

fn host_ok(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
}

fn socket_security(value: Option<&String>) -> ConnectionSecurity {
    // 0 none, 1 STARTTLS when offered, 2 STARTTLS, 3 SSL/TLS.
    match value.map(String::as_str) {
        Some("3") => ConnectionSecurity::Tls,
        Some("1") | Some("2") => ConnectionSecurity::Starttls,
        Some("0") => ConnectionSecurity::None,
        _ => ConnectionSecurity::Auto,
    }
}

fn smtp_security(value: Option<&String>) -> ConnectionSecurity {
    // 0 none, 1 STARTTLS when offered, 2 STARTTLS, 3 SSL/TLS.
    socket_security(value)
}

/// The IMAP and POP3 accounts of a `prefs.js`, in the order Thunderbird lists
/// them. News, local-folder and other servers are left out, as is anything with
/// a host name that cannot be one.
pub fn parse_prefs(text: &str) -> Vec<ThunderbirdAccount> {
    let map = parse_prefs_map(text);
    let get = |key: &str| map.get(key);
    let default_smtp = get("mail.smtp.defaultserver").cloned();
    let mut accounts = Vec::new();
    let listed = get("mail.accountmanager.accounts")
        .cloned()
        .unwrap_or_default();
    for account in listed.split(',').map(str::trim).filter(|a| !a.is_empty()) {
        let Some(server) = get(&format!("mail.account.{account}.server")) else {
            continue;
        };
        let protocol = match get(&format!("mail.server.{server}.type")).map(String::as_str) {
            Some("imap") => Protocol::Imap,
            Some("pop3") => Protocol::Pop3,
            _ => continue,
        };
        let host = get(&format!("mail.server.{server}.hostname"))
            .cloned()
            .unwrap_or_default();
        if !host_ok(&host) {
            continue;
        }
        let port = get(&format!("mail.server.{server}.port"))
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|p| *p > 0)
            .unwrap_or(match protocol {
                Protocol::Imap => 993,
                Protocol::Pop3 => 995,
            });
        let identity = get(&format!("mail.account.{account}.identities"))
            .and_then(|ids| ids.split(',').next().map(str::trim).map(str::to_owned))
            .unwrap_or_default();
        let email = get(&format!("mail.identity.{identity}.useremail"))
            .cloned()
            .unwrap_or_default();
        let username = get(&format!("mail.server.{server}.userName"))
            .cloned()
            .unwrap_or_else(|| email.clone());
        let name = get(&format!("mail.server.{server}.name"))
            .cloned()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| email.clone());
        let smtp_id = get(&format!("mail.identity.{identity}.smtpServer"))
            .cloned()
            .or_else(|| default_smtp.clone());
        let outgoing = smtp_id.and_then(|id| {
            let host = get(&format!("mail.smtpserver.{id}.hostname"))?.clone();
            if !host_ok(&host) {
                return None;
            }
            let security = smtp_security(get(&format!("mail.smtpserver.{id}.try_ssl")));
            let port = get(&format!("mail.smtpserver.{id}.port"))
                .and_then(|p| p.parse::<u16>().ok())
                .filter(|p| *p > 0)
                .unwrap_or(if security == ConnectionSecurity::Tls {
                    465
                } else {
                    587
                });
            Some(Outgoing {
                host,
                port,
                security,
                username: get(&format!("mail.smtpserver.{id}.username"))
                    .cloned()
                    .unwrap_or_default(),
            })
        });
        accounts.push(ThunderbirdAccount {
            name,
            email,
            protocol,
            host,
            port,
            security: socket_security(get(&format!("mail.server.{server}.socketType"))),
            username,
            outgoing,
            check_minutes: get(&format!("mail.server.{server}.check_new_mail"))
                .is_none_or(|v| v != "false")
                .then(|| {
                    get(&format!("mail.server.{server}.check_time"))
                        .and_then(|v| v.parse::<u32>().ok())
                })
                .flatten()
                .filter(|m| (1..=1440).contains(m)),
            pop3_leave_days: (protocol == Protocol::Pop3
                && get(&format!("mail.server.{server}.leave_on_server"))
                    .is_some_and(|v| v == "true"))
            .then(|| {
                if get(&format!("mail.server.{server}.delete_by_age_from_server"))
                    .is_some_and(|v| v == "true")
                {
                    get(&format!("mail.server.{server}.num_days_to_leave_on_server"))
                        .and_then(|v| v.parse::<u32>().ok())
                        .filter(|d| (1..=3650).contains(d))
                        .unwrap_or(0)
                } else {
                    0
                }
            }),
            pop3_max_size_kb: None,
            // `authMethod` 4 is Thunderbird's "encrypted password" (an
            // nsMsgAuthMethod value); for IMAP that is CRAM-MD5.
            imap_auth: (protocol == Protocol::Imap
                && get(&format!("mail.server.{server}.authMethod")).is_some_and(|v| v == "4"))
            .then_some(crate::models::ImapAuthMethod::CramMd5),
            smtp_auth: None,
        });
        if accounts.len() >= MAX_ACCOUNTS {
            break;
        }
    }
    accounts
}

/// The IMAP and POP3 accounts of a Claws Mail `accountrc`: sections headed
/// `[Account: N]` with `key=value` lines. The keys and numbers are from Claws
/// Mail's own source (`prefs_account.c`, `prefs_account.h`, `ssl.h`):
/// `protocol` 0 is POP and 1 is IMAP (NNTP, local mbox and SMTP-only accounts
/// are left out), `ssl_pop`/`ssl_imap`/`ssl_smtp` 0 is none, 1 a TLS tunnel and
/// 2 STARTTLS, `receive_server`, `smtp_server`, `user_id`, `smtp_user_id`, and
/// a port counts only when its `set_*port` switch is TRUE. No password is
/// ever read (Claws keeps them in a separate store).
pub fn parse_claws_accounts(text: &str) -> Vec<ThunderbirdAccount> {
    let mut sections: Vec<HashMap<&str, &str>> = Vec::new();
    for line in text.lines().take(50_000) {
        let line = line.trim();
        if line.starts_with("[Account:") {
            sections.push(HashMap::new());
        } else if line.starts_with('[') {
            sections.push(HashMap::new());
            // Another kind of section: its keys are not an account's.
            sections.last_mut().map(|s| s.insert("\0other", "1"));
        } else if let (Some(section), Some((key, value))) =
            (sections.last_mut(), line.split_once('='))
        {
            section.insert(key.trim(), value.trim());
        }
    }
    let security = |value: Option<&&str>| match value.copied() {
        Some("1") => ConnectionSecurity::Tls,
        Some("2") => ConnectionSecurity::Starttls,
        _ => ConnectionSecurity::None,
    };
    let port = |section: &HashMap<&str, &str>, set: &str, key: &str, default: u16| {
        let custom = section
            .get(set)
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        custom
            .then(|| section.get(key).and_then(|p| p.parse::<u16>().ok()))
            .flatten()
            .filter(|p| *p > 0)
            .unwrap_or(default)
    };
    let mut accounts = Vec::new();
    for section in sections.iter().filter(|s| !s.contains_key("\0other")) {
        let protocol = match section.get("protocol").copied() {
            Some("0") => Protocol::Pop3,
            Some("1") => Protocol::Imap,
            _ => continue,
        };
        let host = section.get("receive_server").copied().unwrap_or("");
        if !host_ok(host) {
            continue;
        }
        let (ssl_key, set_key, port_key, plain, secure) = match protocol {
            Protocol::Imap => ("ssl_imap", "set_imapport", "imap_port", 143, 993),
            Protocol::Pop3 => ("ssl_pop", "set_popport", "pop_port", 110, 995),
        };
        let sec = security(section.get(ssl_key));
        let default = if sec == ConnectionSecurity::Tls {
            secure
        } else {
            plain
        };
        let email = section.get("address").copied().unwrap_or("").to_owned();
        let username = section
            .get("user_id")
            .copied()
            .filter(|u| !u.is_empty())
            .unwrap_or(&email)
            .to_owned();
        let outgoing = section
            .get("smtp_server")
            .copied()
            .filter(|h| host_ok(h))
            .map(|host| {
                let sec = security(section.get("ssl_smtp"));
                let default = match sec {
                    ConnectionSecurity::Tls => 465,
                    ConnectionSecurity::Starttls => 587,
                    _ => 25,
                };
                Outgoing {
                    host: host.to_owned(),
                    port: port(section, "set_smtpport", "smtp_port", default),
                    security: sec,
                    username: section
                        .get("smtp_user_id")
                        .copied()
                        .unwrap_or("")
                        .to_owned(),
                }
            });
        accounts.push(ThunderbirdAccount {
            name: section
                .get("account_name")
                .copied()
                .filter(|n| !n.is_empty())
                .unwrap_or(&email)
                .to_owned(),
            email,
            protocol,
            host: host.to_owned(),
            port: port(section, set_key, port_key, default),
            security: sec,
            username,
            outgoing,
            // Only a custom interval is the account's own; it is kept in seconds.
            check_minutes: (section
                .get("autochk_use_custom")
                .is_some_and(|v| v.eq_ignore_ascii_case("true")))
            .then(|| {
                section
                    .get("autochk_interval")
                    .and_then(|v| v.parse::<u32>().ok())
            })
            .flatten()
            .map(|seconds| seconds / 60)
            .filter(|m| (1..=1440).contains(m)),
            // `remove_mail=FALSE` leaves mail on the server for good. (What
            // `message_leave_time` means beside `remove_mail=TRUE` was not
            // confirmed in the source, so it is not read.)
            pop3_leave_days: (protocol == Protocol::Pop3
                && section
                    .get("remove_mail")
                    .is_some_and(|v| v.eq_ignore_ascii_case("false")))
            .then_some(0),
            pop3_max_size_kb: (protocol == Protocol::Pop3
                && section
                    .get("enable_size_limit")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true")))
            .then(|| {
                section
                    .get("size_limit")
                    .and_then(|v| v.parse::<u32>().ok())
            })
            .flatten()
            .filter(|kb| *kb > 0),
            // The numbers are the bits of Claws Mail's `IMAPAuthType` and
            // `SMTPAuthType`; 0 is automatic. Methods we cannot do are left.
            imap_auth: (protocol == Protocol::Imap)
                .then(|| match section.get("imap_auth_method").copied() {
                    Some("128") => Some(crate::models::ImapAuthMethod::Login),
                    Some("64") => Some(crate::models::ImapAuthMethod::Plain),
                    Some("2") => Some(crate::models::ImapAuthMethod::CramMd5),
                    Some("16") => Some(crate::models::ImapAuthMethod::DigestMd5),
                    _ => None,
                })
                .flatten(),
            smtp_auth: match section.get("smtp_auth_method").copied() {
                Some("1") => Some(crate::models::SmtpAuthMethod::Login),
                Some("16") => Some(crate::models::SmtpAuthMethod::Plain),
                _ => None,
            },
        });
        if accounts.len() >= MAX_ACCOUNTS {
            break;
        }
    }
    accounts
}

/// One key file of Evolution (`~/.config/evolution/sources/<uid>.source`):
/// groups in brackets, `Key=value` lines.
type EvolutionFile = HashMap<String, HashMap<String, String>>;

fn evolution_file(text: &str) -> EvolutionFile {
    let mut file = EvolutionFile::new();
    let mut group = None::<String>;
    for line in text.lines().take(5_000) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            group = Some(name.to_owned());
            file.entry(name.to_owned()).or_default();
        } else if let (Some(group), Some((key, value))) = (group.as_ref(), line.split_once('=')) {
            file.entry(group.clone())
                .or_default()
                .insert(key.trim().to_owned(), value.trim().to_owned());
        }
    }
    file
}

/// Camel's `CamelNetworkSecurityMethod` names.
fn evolution_security(value: Option<&String>) -> ConnectionSecurity {
    match value.map(String::as_str) {
        Some("ssl-on-alternate-port") => ConnectionSecurity::Tls,
        Some("starttls-on-standard-port") => ConnectionSecurity::Starttls,
        _ => ConnectionSecurity::None,
    }
}

/// The IMAP and POP3 accounts of an Evolution `sources` folder. `files` maps a
/// file's uid (its name without `.source`) to its text. The layout is from the
/// GNOME wiki page "ESourceFileFormat": an account file (`[Mail Account]`
/// with `BackendName` and `IdentityUid`, `[Authentication]` with `Host`,
/// `Port`, `User`; `[Security]` `Method`; `[Refresh]`), its identity file
/// (`[Mail Identity]` `Name`, `Address`; `[Mail Submission]` `TransportUid`) and
/// the transport file (`[Mail Transport]` `BackendName=smtp`, the same
/// `[Authentication]` and `[Security]`). No password is read.
pub fn parse_evolution_accounts(files: &HashMap<String, String>) -> Vec<ThunderbirdAccount> {
    let parsed: HashMap<&str, EvolutionFile> = files
        .iter()
        .map(|(uid, text)| (uid.as_str(), evolution_file(text)))
        .collect();
    let mut uids: Vec<&str> = parsed.keys().copied().collect();
    uids.sort_unstable();
    let get = |file: &EvolutionFile, group: &str, key: &str| -> Option<String> {
        file.get(group)?.get(key).cloned().filter(|v| !v.is_empty())
    };
    let mut accounts = Vec::new();
    for uid in uids {
        let file = &parsed[uid];
        let Some(backend) = get(file, "Mail Account", "BackendName") else {
            continue;
        };
        let protocol = match backend.as_str() {
            "imapx" | "imap" => Protocol::Imap,
            "pop3" => Protocol::Pop3,
            _ => continue,
        };
        if get(file, "Data Source", "Enabled").is_some_and(|v| v == "false") {
            continue;
        }
        let Some(host) = get(file, "Authentication", "Host").filter(|h| host_ok(h)) else {
            continue;
        };
        let security = evolution_security(file.get("Security").and_then(|g| g.get("Method")));
        let port = get(file, "Authentication", "Port")
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|p| *p > 0)
            .unwrap_or(match (protocol, security == ConnectionSecurity::Tls) {
                (Protocol::Imap, true) => 993,
                (Protocol::Imap, false) => 143,
                (Protocol::Pop3, true) => 995,
                (Protocol::Pop3, false) => 110,
            });
        let identity =
            get(file, "Mail Account", "IdentityUid").and_then(|id| parsed.get(id.as_str()));
        let email = identity
            .and_then(|i| get(i, "Mail Identity", "Address"))
            .unwrap_or_default();
        let username = get(file, "Authentication", "User").unwrap_or_else(|| email.clone());
        let outgoing = identity
            .and_then(|i| get(i, "Mail Submission", "TransportUid"))
            .and_then(|id| parsed.get(id.as_str()))
            .filter(|t| get(t, "Mail Transport", "BackendName").is_some_and(|b| b == "smtp"))
            .and_then(|t| {
                let host = get(t, "Authentication", "Host").filter(|h| host_ok(h))?;
                let security = evolution_security(t.get("Security").and_then(|g| g.get("Method")));
                let port = get(t, "Authentication", "Port")
                    .and_then(|p| p.parse::<u16>().ok())
                    .filter(|p| *p > 0)
                    .unwrap_or(match security {
                        ConnectionSecurity::Tls => 465,
                        ConnectionSecurity::Starttls => 587,
                        _ => 25,
                    });
                Some(Outgoing {
                    host,
                    port,
                    security,
                    username: get(t, "Authentication", "User").unwrap_or_default(),
                })
            });
        accounts.push(ThunderbirdAccount {
            name: get(file, "Data Source", "DisplayName").unwrap_or_else(|| email.clone()),
            email,
            protocol,
            host,
            port,
            security,
            username,
            outgoing,
            // Only when Evolution checks on a timer.
            check_minutes: get(file, "Refresh", "Enabled")
                .is_some_and(|v| v == "true")
                .then(|| {
                    get(file, "Refresh", "IntervalMinutes").and_then(|v| v.parse::<u32>().ok())
                })
                .flatten()
                .filter(|m| (1..=1440).contains(m)),
            pop3_leave_days: None,
            pop3_max_size_kb: None,
            imap_auth: None,
            smtp_auth: None,
        });
        if accounts.len() >= MAX_ACCOUNTS {
            break;
        }
    }
    accounts
}

/// The `.source` files next to one the person picked, as Evolution keeps its
/// accounts: at most 300 files of up to 64 KiB, regular files only (never a
/// link), keyed by their name without `.source`.
pub fn read_evolution_sources(picked: &std::path::Path) -> HashMap<String, String> {
    let mut files = HashMap::new();
    let Some(dir) = picked.parent() else {
        return files;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten().take(1_000) {
        let path = entry.path();
        let Some(uid) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".source"))
        else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 64 * 1024 {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path) {
            files.insert(uid.to_owned(), String::from_utf8_lossy(&bytes).into_owned());
        }
        if files.len() >= 300 {
            break;
        }
    }
    files
}

fn k9_security(value: &str) -> ConnectionSecurity {
    match value.trim().to_ascii_uppercase().as_str() {
        "SSL_TLS_REQUIRED" => ConnectionSecurity::Tls,
        "STARTTLS_REQUIRED" => ConnectionSecurity::Starttls,
        "NONE" => ConnectionSecurity::None,
        _ => ConnectionSecurity::Auto,
    }
}

/// The IMAP and POP3 accounts of a K-9 Mail / Thunderbird for Android
/// settings export (an XML file). Only servers, ports, encryption, user names
/// and addresses are read; a password the export may hold (K-9 can write them
/// encrypted) is never read. Other server kinds (WebDAV) and hosts that cannot
/// be one are left out.
pub fn parse_k9_settings(text: &str) -> Vec<ThunderbirdAccount> {
    use quick_xml::{Reader, events::Event};
    #[derive(Default)]
    struct Server {
        kind: String,
        host: String,
        port: u16,
        security: String,
        username: String,
    }
    #[derive(Default)]
    struct Draft {
        name: String,
        email: String,
        incoming: Option<Server>,
        outgoing: Option<Server>,
    }
    let mut reader = Reader::from_str(text);
    let mut path: Vec<String> = Vec::new();
    let mut accounts = Vec::new();
    let mut draft: Option<Draft> = None;
    let mut server: Option<(bool, Server)> = None;
    let mut chars = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(element)) => {
                let name = element.local_name().into_inner().to_owned();
                if name == "account" && path.last().is_some_and(|p| p == "accounts") {
                    draft = Some(Draft::default());
                } else if draft.is_some()
                    && matches!(name.as_str(), "incoming-server" | "outgoing-server")
                {
                    let kind = element
                        .attributes()
                        .flatten()
                        .find(|a| a.key.as_ref() == "type")
                        .map(|a| a.value.to_ascii_uppercase())
                        .unwrap_or_default();
                    server = Some((
                        name == "incoming-server",
                        Server {
                            kind,
                            ..Server::default()
                        },
                    ));
                }
                path.push(name);
                chars.clear();
            }
            Ok(Event::Text(text)) => {
                if chars.len() < 1024 {
                    chars.push_str(&text.xml10_content());
                }
            }
            Ok(Event::End(_)) => {
                let name = path.pop().unwrap_or_default();
                let value = chars.trim().to_owned();
                chars.clear();
                let parent = path.last().map(String::as_str).unwrap_or_default();
                if let Some((_, s)) = server.as_mut().filter(|_| parent.ends_with("-server")) {
                    match name.as_str() {
                        "host" => s.host = value,
                        "port" => s.port = value.parse().unwrap_or(0),
                        "connection-security" => s.security = value,
                        "username" => s.username = value,
                        _ => {}
                    }
                } else if let Some(d) = draft.as_mut() {
                    match (parent, name.as_str()) {
                        ("account", "name") => d.name = value,
                        ("identity", "email") if d.email.is_empty() => d.email = value,
                        _ => {}
                    }
                }
                if name.ends_with("-server")
                    && let (Some((incoming, s)), Some(d)) = (server.take(), draft.as_mut())
                {
                    if incoming {
                        d.incoming = Some(s);
                    } else {
                        d.outgoing = Some(s);
                    }
                }
                if name == "account"
                    && let Some(d) = draft.take()
                    && let Some(account) = k9_account(d.name, d.email, d.incoming, d.outgoing)
                {
                    accounts.push(account);
                    if accounts.len() >= MAX_ACCOUNTS {
                        break;
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    return accounts;

    fn k9_account(
        name: String,
        email: String,
        incoming: Option<Server>,
        outgoing: Option<Server>,
    ) -> Option<ThunderbirdAccount> {
        let incoming = incoming?;
        let protocol = match incoming.kind.as_str() {
            "IMAP" => Protocol::Imap,
            "POP3" => Protocol::Pop3,
            _ => return None,
        };
        if !host_ok(&incoming.host) {
            return None;
        }
        let security = k9_security(&incoming.security);
        let port = if incoming.port > 0 {
            incoming.port
        } else {
            match (protocol, security) {
                (Protocol::Imap, ConnectionSecurity::Tls) => 993,
                (Protocol::Imap, _) => 143,
                (Protocol::Pop3, ConnectionSecurity::Tls) => 995,
                (Protocol::Pop3, _) => 110,
            }
        };
        let outgoing = outgoing
            .filter(|o| o.kind == "SMTP" && host_ok(&o.host))
            .map(|o| {
                let security = k9_security(&o.security);
                Outgoing {
                    port: if o.port > 0 {
                        o.port
                    } else if security == ConnectionSecurity::Tls {
                        465
                    } else {
                        587
                    },
                    host: o.host,
                    security,
                    username: o.username,
                }
            });
        Some(ThunderbirdAccount {
            username: if incoming.username.is_empty() {
                email.clone()
            } else {
                incoming.username
            },
            name: if name.is_empty() { email.clone() } else { name },
            email,
            protocol,
            host: incoming.host,
            port,
            security,
            outgoing,
            check_minutes: None,
            pop3_leave_days: None,
            pop3_max_size_kb: None,
            imap_auth: None,
            smtp_auth: None,
        })
    }
}

#[cfg(test)]
mod tag_tests {
    use super::*;

    #[test]
    fn tags_have_defaults_that_the_profile_can_rename_and_extend() {
        let tags = tag_definitions(
            "user_pref(\"mailnews.tags.$label1.tag\", \"Urgent\");\n\
             user_pref(\"mailnews.tags.family.tag\", \"Family\");\n\
             user_pref(\"mailnews.tags.family.color\", \"#112233\");\n\
             user_pref(\"mailnews.tags.bad key.tag\", \"Bad\");\n\
             user_pref(\"mailnews.tags.x.tag\", \"\");\n",
        );
        assert_eq!(tags["$label1"], ("Urgent".into(), "#FF0000".into()));
        assert_eq!(tags["$label4"].0, "To Do");
        assert_eq!(tags["family"], ("Family".into(), "#112233".into()));
        assert!(!tags.contains_key("bad key"));
        assert!(!tags.contains_key("x"));
        assert_eq!(tag_definitions("")["$label5"].0, "Later");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const K9: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<k9settings version="95" format="1">
  <global><settings><value key="theme">dark</value></settings></global>
  <accounts>
    <account uuid="a1">
      <name>Work</name>
      <incoming-server type="IMAP">
        <host>imap.example.org</host><port>993</port>
        <connection-security>SSL_TLS_REQUIRED</connection-security>
        <authentication-type>PLAIN</authentication-type>
        <username>me@example.org</username>
        <password>SECRET</password>
      </incoming-server>
      <outgoing-server type="SMTP">
        <host>smtp.example.org</host><port>587</port>
        <connection-security>STARTTLS_REQUIRED</connection-security>
        <username>me@example.org</username>
      </outgoing-server>
      <identities><identity><name>Me</name><email>me@example.org</email></identity></identities>
    </account>
    <account uuid="a2">
      <name>Web</name>
      <incoming-server type="WebDAV"><host>dav.example.org</host></incoming-server>
    </account>
    <account uuid="a3">
      <incoming-server type="POP3"><host>pop.example.net</host><connection-security>NONE</connection-security></incoming-server>
      <identities><identity><email>old@example.net</email></identity></identities>
    </account>
    <account uuid="a4">
      <incoming-server type="IMAP"><host>bad host!</host></incoming-server>
    </account>
  </accounts>
</k9settings>"#;

    #[test]
    fn k9_accounts_are_read_with_their_servers_and_never_a_password() {
        let accounts = parse_k9_settings(K9);
        assert_eq!(accounts.len(), 2, "{accounts:?}");
        let work = &accounts[0];
        assert_eq!(
            (work.name.as_str(), work.email.as_str()),
            ("Work", "me@example.org")
        );
        assert_eq!(
            (work.protocol, work.host.as_str(), work.port),
            (Protocol::Imap, "imap.example.org", 993)
        );
        assert_eq!(work.security, ConnectionSecurity::Tls);
        assert_eq!(work.username, "me@example.org");
        let out = work.outgoing.as_ref().unwrap();
        assert_eq!(
            (out.host.as_str(), out.port, out.security),
            ("smtp.example.org", 587, ConnectionSecurity::Starttls)
        );
        // POP3 with no port or name: the usual port, the address as the name.
        let pop = &accounts[1];
        assert_eq!(
            (pop.protocol, pop.port, pop.name.as_str()),
            (Protocol::Pop3, 110, "old@example.net")
        );
        assert!(!format!("{accounts:?}").contains("SECRET"));
    }

    #[test]
    fn broken_or_foreign_xml_gives_no_accounts_and_never_panics() {
        for bad in [
            "",
            "not xml",
            "<k9settings><accounts><account><incoming-server type=\"IMAP\">",
            "<html><body>hi</body></html>",
        ] {
            assert!(parse_k9_settings(bad).is_empty(), "{bad}");
        }
    }

    const PREFS: &str = r#"// Mozilla User Preferences
user_pref("mail.accountmanager.accounts", "account1,account2,account3,account4");
user_pref("mail.account.account1.identities", "id1");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.account.account2.identities", "id2");
user_pref("mail.account.account2.server", "server2");
user_pref("mail.account.account3.server", "server3");
user_pref("mail.account.account4.identities", "id4");
user_pref("mail.account.account4.server", "server4");
user_pref("mail.identity.id1.useremail", "me@example.org");
user_pref("mail.identity.id1.smtpServer", "smtp1");
user_pref("mail.identity.id2.useremail", "old@example.net");
user_pref("mail.identity.id4.useremail", "x@example.org");
user_pref("mail.server.server1.type", "imap");
user_pref("mail.server.server1.hostname", "imap.example.org");
user_pref("mail.server.server1.port", 993);
user_pref("mail.server.server1.socketType", 3);
user_pref("mail.server.server1.userName", "me");
user_pref("mail.server.server1.name", "Work \"main\" mail");
user_pref("mail.server.server2.type", "pop3");
user_pref("mail.server.server2.hostname", "pop.example.net");
user_pref("mail.server.server2.socketType", 2);
user_pref("mail.server.server1.check_time", 15);
user_pref("mail.server.server1.authMethod", 4);
user_pref("mail.server.server2.authMethod", 4);
user_pref("mail.server.server2.check_new_mail", false);
user_pref("mail.server.server2.check_time", 5);
user_pref("mail.server.server2.leave_on_server", true);
user_pref("mail.server.server2.delete_by_age_from_server", true);
user_pref("mail.server.server2.num_days_to_leave_on_server", 14);
user_pref("mail.server.server3.type", "none");
user_pref("mail.server.server3.hostname", "Local Folders");
user_pref("mail.server.server4.type", "imap");
user_pref("mail.server.server4.hostname", "evil host;rm -rf");
user_pref("mail.smtp.defaultserver", "smtp1");
user_pref("mail.smtpserver.smtp1.hostname", "smtp.example.org");
user_pref("mail.smtpserver.smtp1.port", 587);
user_pref("mail.smtpserver.smtp1.try_ssl", 2);
user_pref("mail.smtpserver.smtp1.username", "me");
"#;

    #[test]
    fn the_check_interval_and_pop3_leave_on_server_are_carried() {
        let accounts = parse_prefs(PREFS);
        // IMAP: a timer of 15 minutes, no POP3 setting.
        assert_eq!(accounts[0].check_minutes, Some(15));
        assert_eq!(accounts[0].pop3_leave_days, None);
        // "Encrypted password" is CRAM-MD5 for IMAP and nothing for POP3.
        assert_eq!(
            accounts[0].imap_auth,
            Some(crate::models::ImapAuthMethod::CramMd5)
        );
        assert_eq!(accounts[1].imap_auth, None);
        // POP3: checking is off, mail stays 14 days.
        assert_eq!(accounts[1].check_minutes, None);
        assert_eq!(accounts[1].pop3_leave_days, Some(14));
        // Leaving mail for ever, and an interval out of range.
        let text = PREFS
            .replace(
                "\"mail.server.server2.delete_by_age_from_server\", true",
                "\"mail.server.server2.delete_by_age_from_server\", false",
            )
            .replace(
                "\"mail.server.server1.check_time\", 15",
                "\"mail.server.server1.check_time\", 99999",
            );
        let accounts = parse_prefs(&text);
        assert_eq!(accounts[1].pop3_leave_days, Some(0));
        assert_eq!(accounts[0].check_minutes, None);
    }

    #[test]
    fn imap_and_pop3_accounts_are_read_with_their_servers() {
        let accounts = parse_prefs(PREFS);
        assert_eq!(accounts.len(), 2, "{accounts:#?}");
        let first = &accounts[0];
        assert_eq!(first.protocol, Protocol::Imap);
        assert_eq!(first.email, "me@example.org");
        assert_eq!(first.name, "Work \"main\" mail");
        assert_eq!((first.host.as_str(), first.port), ("imap.example.org", 993));
        assert_eq!(first.security, ConnectionSecurity::Tls);
        assert_eq!(first.username, "me");
        let smtp = first.outgoing.as_ref().unwrap();
        assert_eq!((smtp.host.as_str(), smtp.port), ("smtp.example.org", 587));
        assert_eq!(smtp.security, ConnectionSecurity::Starttls);
        assert_eq!(smtp.username, "me");

        // POP3: default port, the account's address as the name, the default
        // outgoing server taken.
        let second = &accounts[1];
        assert_eq!(second.protocol, Protocol::Pop3);
        assert_eq!(second.port, 995);
        assert_eq!(second.security, ConnectionSecurity::Starttls);
        assert_eq!(second.username, "old@example.net");
        assert_eq!(second.outgoing.as_ref().unwrap().host, "smtp.example.org");
    }

    #[test]
    fn local_folders_odd_hosts_and_junk_are_left_out() {
        assert!(parse_prefs("").is_empty());
        assert!(parse_prefs("not a prefs file\nuser_pref(\"broken").is_empty());
        // The list names accounts that have no server, or a host that is not one.
        let text = "user_pref(\"mail.accountmanager.accounts\", \"a,b\");\nuser_pref(\"mail.account.b.server\", \"s\");\nuser_pref(\"mail.server.s.type\", \"imap\");\nuser_pref(\"mail.server.s.hostname\", \"a b\");\n";
        assert!(parse_prefs(text).is_empty());
    }

    #[test]
    fn values_with_escapes_are_read_and_malformed_unicode_escapes_are_refused() {
        let map = parse_prefs_map(
            "user_pref(\"a\", \"x\\\\y\\\"z\");\nuser_pref(\"b\", \"caf\\u00e9 \\ud83d\\ude00\");\nuser_pref(\"c\", true);\nuser_pref(\"d\", 12);\nuser_pref(\"e\", \"x\\u12\");\nuser_pref(\"f\", \"\\ud83dx\");\n",
        );
        assert_eq!(map.get("a").map(String::as_str), Some("x\\y\"z"));
        assert_eq!(map.get("b").map(String::as_str), Some("café 😀"));
        assert!(!map.contains_key("e") && !map.contains_key("f"));
        assert_eq!(map.get("c").map(String::as_str), Some("true"));
        assert_eq!(map.get("d").map(String::as_str), Some("12"));
    }

    #[test]
    fn claws_accounts_are_read_from_the_numbers_in_claws_source() {
        let text = "[Account: 1]\naccount_name=Work\nname=Ann\naddress=ann@example.org\nprotocol=1\nreceive_server=imap.example.org\nsmtp_server=smtp.example.org\nuser_id=ann\nsmtp_user_id=ann@example.org\nssl_imap=1\nssl_smtp=2\nset_smtpport=TRUE\nsmtp_port=2525\n\n\
[Account: 2]\naccount_name=Old\naddress=old@example.org\nprotocol=0\nreceive_server=pop.example.org\nssl_pop=0\nset_popport=TRUE\npop_port=1110\n\n\
[Account: 3]\nprotocol=2\nreceive_server=news.example.org\n\n\
[Account: 4]\nprotocol=1\nreceive_server=bad host\n\n\
[Other]\nprotocol=1\nreceive_server=imap.other.example\n";
        let found = parse_claws_accounts(text);
        assert_eq!(found.len(), 2, "{found:?}");
        let work = &found[0];
        assert_eq!(
            (work.protocol, work.host.as_str(), work.port),
            (Protocol::Imap, "imap.example.org", 993)
        );
        assert_eq!(work.security, ConnectionSecurity::Tls);
        assert_eq!(
            (work.name.as_str(), work.username.as_str()),
            ("Work", "ann")
        );
        let out = work.outgoing.as_ref().unwrap();
        assert_eq!(
            (out.host.as_str(), out.port, out.security),
            ("smtp.example.org", 2525, ConnectionSecurity::Starttls)
        );
        assert_eq!(out.username, "ann@example.org");
        let old = &found[1];
        assert_eq!(
            (old.protocol, old.port, old.security),
            (Protocol::Pop3, 1110, ConnectionSecurity::None)
        );
        // The user name falls back to the address; no server means none.
        assert_eq!(old.username, "old@example.org");
        assert!(old.outgoing.is_none());
        assert!(parse_claws_accounts("").is_empty());
        // Receive settings: a custom interval in seconds, mail left on the
        // server for good, and a size limit in KiB.
        let pop = "[Account: 1]\naddress=a@example.org\nprotocol=0\nreceive_server=pop.example.org\nssl_pop=1\nautochk_use_custom=TRUE\nautochk_interval=900\nremove_mail=FALSE\nenable_size_limit=TRUE\nsize_limit=2048\n\n[Account: 2]\naddress=b@example.org\nprotocol=0\nreceive_server=pop.example.org\nautochk_use_custom=FALSE\nautochk_interval=900\nremove_mail=TRUE\nenable_size_limit=FALSE\nsize_limit=2048\n";
        let found = parse_claws_accounts(pop);
        assert_eq!(found[0].check_minutes, Some(15));
        assert_eq!(found[0].pop3_leave_days, Some(0));
        assert_eq!(found[0].pop3_max_size_kb, Some(2048));
        assert_eq!(found[1].check_minutes, None);
        assert_eq!(found[1].pop3_leave_days, None);
        assert_eq!(found[1].pop3_max_size_kb, None);
        // Sign-in methods by the bits of Claws's enums; the rest stay automatic.
        let auth = "[Account: 1]\nprotocol=1\nreceive_server=imap.example.org\nimap_auth_method=2\nsmtp_server=smtp.example.org\nsmtp_auth_method=16\n\n[Account: 2]\nprotocol=1\nreceive_server=imap.example.org\nimap_auth_method=0\nsmtp_server=smtp.example.org\nsmtp_auth_method=4\n";
        let found = parse_claws_accounts(auth);
        assert_eq!(
            found[0].imap_auth,
            Some(crate::models::ImapAuthMethod::CramMd5)
        );
        assert_eq!(
            found[0].smtp_auth,
            Some(crate::models::SmtpAuthMethod::Plain)
        );
        assert_eq!((found[1].imap_auth, found[1].smtp_auth), (None, None));
        assert!(parse_claws_accounts("[Account: 1]\nprotocol=1\n=\n\0\n").is_empty());
    }

    #[test]
    fn evolution_accounts_are_joined_from_their_three_files() {
        let mut files = HashMap::new();
        files.insert("acct1".to_owned(), "[Data Source]\nDisplayName=Work\nEnabled=true\nParent=\n\n[Mail Account]\nIdentityUid=ident1\nBackendName=imapx\n\n[Authentication]\nHost=imap.example.org\nPort=993\nUser=ann\nMethod=none\n\n[Security]\nMethod=ssl-on-alternate-port\n\n[Refresh]\nEnabled=true\nIntervalMinutes=15\n".to_owned());
        files.insert("ident1".to_owned(), "[Data Source]\nParent=acct1\n\n[Mail Identity]\nName=Ann\nAddress=ann@example.org\n\n[Mail Submission]\nTransportUid=trans1\n".to_owned());
        files.insert("trans1".to_owned(), "[Mail Transport]\nBackendName=smtp\n\n[Authentication]\nHost=smtp.example.org\nPort=587\nUser=ann@example.org\n\n[Security]\nMethod=starttls-on-standard-port\n".to_owned());
        // A POP3 account, a disabled one, a bad host, a local one and junk.
        files.insert("acct2".to_owned(), "[Data Source]\nDisplayName=Old\n\n[Mail Account]\nBackendName=pop3\n\n[Authentication]\nHost=pop.example.org\nUser=bob\n\n[Security]\nMethod=none\n".to_owned());
        files.insert("acct3".to_owned(), "[Data Source]\nEnabled=false\n\n[Mail Account]\nBackendName=imapx\n\n[Authentication]\nHost=imap.example.org\n".to_owned());
        files.insert(
            "acct4".to_owned(),
            "[Mail Account]\nBackendName=imapx\n\n[Authentication]\nHost=bad host;x\n".to_owned(),
        );
        files.insert(
            "local".to_owned(),
            "[Mail Account]\nBackendName=maildir\n".to_owned(),
        );
        files.insert("junk".to_owned(), "\0\0 = [ ]".to_owned());
        let found = parse_evolution_accounts(&files);
        assert_eq!(found.len(), 2, "{found:?}");
        let work = &found[0];
        assert_eq!(
            (work.name.as_str(), work.email.as_str()),
            ("Work", "ann@example.org")
        );
        assert_eq!(
            (work.protocol, work.host.as_str(), work.port, work.security),
            (
                Protocol::Imap,
                "imap.example.org",
                993,
                ConnectionSecurity::Tls
            )
        );
        assert_eq!(work.username, "ann");
        assert_eq!(work.check_minutes, Some(15));
        let out = work.outgoing.as_ref().unwrap();
        assert_eq!(
            (out.host.as_str(), out.port, out.security),
            ("smtp.example.org", 587, ConnectionSecurity::Starttls)
        );
        assert_eq!(out.username, "ann@example.org");
        let old = &found[1];
        assert_eq!(
            (old.protocol, old.port, old.security),
            (Protocol::Pop3, 110, ConnectionSecurity::None)
        );
        assert!(old.outgoing.is_none() && old.check_minutes.is_none());
        assert!(parse_evolution_accounts(&HashMap::new()).is_empty());
    }
}
