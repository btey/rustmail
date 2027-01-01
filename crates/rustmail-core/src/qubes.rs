//! Qubes OS integration switches (Settings > "Qubes OS features").
//!
//! Everything here is optional and off by default: with the master switch off
//! the app behaves exactly as it does elsewhere. The settings are applied to a
//! few process-wide values (like the offline switch) so the network and link
//! code can read them without a database round trip.
//!
//! - **Neutral SMTP greeting:** the greeting of an outgoing mail session names
//!   the computer. In a qube that name is the qube's name, so with this option
//!   the greeting is the address literal `[127.0.0.1]` instead.
//! - **Links:** a web link of an opened message can go to another qube or a
//!   new disposable (`qvm-open-in-vm`) instead of this qube's browser.
//!
//! See ROADMAP Phase 16.

use crate::models::Settings;
use std::path::Path;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

/// Present in every Qubes qube.
pub const MARKER: &str = "/usr/share/qubes/marker-vm";

/// Qubes' own name for "a new disposable qube".
pub const DEFAULT_QUBE: &str = "@dispvm";

static NEUTRAL_HELLO: AtomicBool = AtomicBool::new(false);
static LINK_QUBE: Mutex<Option<String>> = Mutex::new(None);
/// The vault qube for passwords and tokens (Q2), when one is in use.
static VAULT_QUBE: Mutex<Option<String>> = Mutex::new(None);
/// A small file next to the data that remembers the vault qube, so the vault
/// is used from the first secret read at start, before Settings are loaded.
static VAULT_HINT: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);
static STRIP_METADATA: AtomicBool = AtomicBool::new(false);
static CLEAR_CLIPBOARD: AtomicBool = AtomicBool::new(false);
static CLIPBOARD_SECS: AtomicU64 = AtomicU64::new(CLIPBOARD_SECONDS);
static FEATURES_ON: AtomicBool = AtomicBool::new(false);
static TOR_MODE: AtomicBool = AtomicBool::new(false);
static LINK_RULES: Mutex<Vec<(String, LinkTarget)>> = Mutex::new(Vec::new());

static SENDER_RULES: Mutex<Vec<(String, LinkTarget)>> = Mutex::new(Vec::new());

/// The key of the rule for senders you have never written to.
const UNKNOWN_SENDER: &str = "unknown";

/// Where one site's links go, when a rule names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    /// This qube's own browser.
    Here,
    Qube(String),
}

/// Rules like `bank.example=banking; news.example=here`, separated by `;`,
/// `,` or new lines. A site matches itself and its subdomains; the longest
/// match wins. A target is `here` or a valid qube name (`@dispvm` for a new
/// disposable). Lines that are not understood are left out; 64 are kept.
pub fn parse_link_rules(text: &str) -> Vec<(String, LinkTarget)> {
    text.split([';', ',', '\n'])
        .filter_map(|part| {
            let (site, target) = part.split_once('=')?;
            let site = site
                .trim()
                .trim_start_matches("*.")
                .trim_start_matches('.')
                .to_ascii_lowercase();
            let target = target.trim();
            let site_ok = !site.is_empty()
                && site.len() <= 253
                && site.contains('.')
                && !site.starts_with(['-', '.'])
                && !site.contains("..")
                && site
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
            if !site_ok {
                return None;
            }
            if target.eq_ignore_ascii_case("here") {
                Some((site, LinkTarget::Here))
            } else if valid_qube(target) {
                Some((site, LinkTarget::Qube(target.to_owned())))
            } else {
                None
            }
        })
        .take(64)
        .collect()
}

/// The rule for a host: the longest site that is the host or a parent of it.
pub fn rule_for_host(rules: &[(String, LinkTarget)], host: &str) -> Option<LinkTarget> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    rules
        .iter()
        .filter(|(site, _)| host == *site || host.ends_with(&format!(".{site}")))
        .max_by_key(|(site, _)| site.len())
        .map(|(_, target)| target.clone())
}

/// Rules like `bob@example.org=work; bank.example=banking; unknown=@dispvm`.
/// A key is an address, a domain (with its subdomains) or `unknown`; targets
/// are as for links. Lines that are not understood are left out; 64 are kept.
pub fn parse_sender_rules(text: &str) -> Vec<(String, LinkTarget)> {
    text.split([';', ',', '\n'])
        .filter_map(|part| {
            let (who, target) = part.split_once('=')?;
            let who = who.trim().to_ascii_lowercase();
            let (key, site) = match who.split_once('@') {
                Some(("", domain)) => (domain.to_owned(), domain),
                Some((local, domain))
                    if local.len() <= 64
                        && !local.contains(char::is_whitespace)
                        && !local.chars().any(char::is_control) =>
                {
                    (who.clone(), domain)
                }
                Some(_) => return None,
                None => (who.clone(), who.as_str()),
            };
            if site == UNKNOWN_SENDER && key == UNKNOWN_SENDER {
                let (_, target) = parse_link_rules(&format!("unknown.invalid={target}")).pop()?;
                return Some((key, target));
            }
            // The domain part and the target follow the rules for links.
            let (_, target) = parse_link_rules(&format!("{site}={target}")).pop()?;
            Some((key, target))
        })
        .take(64)
        .collect()
}

/// Where the links and attachments of one sender's message go, or `None` for
/// the usual settings. An address rule wins over a domain rule. A message with
/// a warning against it gets no trust: it is treated like one from a stranger,
/// who goes to a new disposable qube unless the `unknown` rule says otherwise.
pub fn sender_target(
    rules: &[(String, LinkTarget)],
    address: &str,
    known: bool,
    suspicious: bool,
) -> Option<LinkTarget> {
    if rules.is_empty() {
        return None;
    }
    if !suspicious {
        let address = address.trim().to_ascii_lowercase();
        if let Some((_, target)) = rules.iter().find(|(key, _)| *key == address) {
            return Some(target.clone());
        }
        let domains: Vec<_> = rules
            .iter()
            .filter(|(key, _)| !key.contains('@') && key != UNKNOWN_SENDER)
            .cloned()
            .collect();
        let host = address.rsplit_once('@').map_or("", |(_, host)| host);
        if let Some(target) = rule_for_host(&domains, host) {
            return Some(target);
        }
        if known {
            return None;
        }
    }
    Some(
        rules
            .iter()
            .find(|(key, _)| key == UNKNOWN_SENDER)
            .map_or_else(
                || LinkTarget::Qube(DEFAULT_QUBE.to_owned()),
                |(_, target)| target.clone(),
            ),
    )
}

/// The trust profiles in use (none unless the Qubes features are on).
pub fn sender_rules() -> Vec<(String, LinkTarget)> {
    SENDER_RULES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Tests change the process-wide switches, so they take turns.
#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

/// `RUSTMAIL_QUBES=on|off` wins over looking for the marker file.
pub fn decide(override_value: Option<&str>, marker_exists: bool) -> bool {
    match override_value.map(str::trim) {
        Some("on") => true,
        Some("off") => false,
        _ => marker_exists,
    }
}

/// True when the Qubes settings should be offered on this system.
pub fn is_qubes() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        decide(
            std::env::var("RUSTMAIL_QUBES").ok().as_deref(),
            Path::new(MARKER).exists(),
        )
    })
}

/// Qube names are letters, digits, `-`, `_`, `.` and `:`; `@dispvm` and
/// `@dispvm:name` select a disposable. A name never starts with `-`, so it
/// cannot be read as an option.
pub fn valid_qube(name: &str) -> bool {
    let rest = name.strip_prefix('@').unwrap_or(name);
    !name.is_empty()
        && name.len() <= 64
        && !rest.starts_with('-')
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

/// Takes the saved settings: nothing is active unless the master switch is on.
pub fn apply(settings: &Settings) {
    let on = settings.qubes_features;
    NEUTRAL_HELLO.store(on && settings.qubes_neutral_hello, Ordering::Relaxed);
    let link = (on && settings.qubes_link_mode == 1).then(|| {
        let qube = settings.qubes_link_qube.trim();
        if qube.is_empty() {
            DEFAULT_QUBE.to_owned()
        } else {
            qube.to_owned()
        }
    });
    *LINK_QUBE.lock().unwrap_or_else(|e| e.into_inner()) = link;
    let vault = (on && is_qubes())
        .then(|| settings.qubes_vault_qube.trim().to_owned())
        .filter(|name| valid_qube(name) && !name.starts_with('@'));
    set_vault(vault);
    STRIP_METADATA.store(on && settings.qubes_strip_metadata, Ordering::Relaxed);
    CLEAR_CLIPBOARD.store(on && settings.qubes_clear_clipboard, Ordering::Relaxed);
    CLIPBOARD_SECS.store(
        allowed_clipboard_seconds(settings.qubes_clipboard_seconds),
        Ordering::Relaxed,
    );
    FEATURES_ON.store(on, Ordering::Relaxed);
    TOR_MODE.store(on && settings.qubes_tor_mode, Ordering::Relaxed);
    *SENDER_RULES.lock().unwrap_or_else(|e| e.into_inner()) = if on {
        parse_sender_rules(&settings.qubes_sender_rules)
    } else {
        Vec::new()
    };
    *LINK_RULES.lock().unwrap_or_else(|e| e.into_inner()) = if on {
        parse_link_rules(&settings.qubes_link_rules)
    } else {
        Vec::new()
    };
}

/// True while the Tor-friendly mode is on: remote content stays off.
pub fn tor_mode() -> bool {
    TOR_MODE.load(Ordering::Relaxed)
}

/// Whether these settings keep remote content off for the Tor-friendly mode.
pub fn blocks_remote_content(settings: &Settings) -> bool {
    settings.qubes_features && settings.qubes_tor_mode
}

/// The vault qube secrets go to, when one is chosen and the Qubes switch is on.
pub fn vault_qube() -> Option<String> {
    VAULT_QUBE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_vault(vault: Option<String>) {
    let changed = {
        let mut current = VAULT_QUBE.lock().unwrap_or_else(|e| e.into_inner());
        let changed = *current != vault;
        *current = vault.clone();
        changed
    };
    if !changed {
        return;
    }
    if let Some(path) = VAULT_HINT.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        match vault {
            Some(name) => {
                let _ = std::fs::write(&path, name);
            }
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Reads the remembered vault qube from `path` (written by a past run) and
/// keeps writing changes there. Call once at start, before secrets are read.
/// A name that is not valid is ignored.
pub fn use_vault_hint(path: std::path::PathBuf) {
    if is_qubes() {
        let remembered = std::fs::read_to_string(&path)
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|name| valid_qube(name) && !name.starts_with('@'));
        *VAULT_QUBE.lock().unwrap_or_else(|e| e.into_inner()) = remembered;
    }
    *VAULT_HINT.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
}

/// True when pictures that are sent lose their hidden details.
pub fn strip_metadata() -> bool {
    STRIP_METADATA.load(Ordering::Relaxed)
}

/// The usual time after which something the app put on the clipboard is removed.
pub const CLIPBOARD_SECONDS: u64 = 30;

/// The times the setting offers.
pub const CLIPBOARD_CHOICES: [u32; 4] = [15, 30, 60, 120];

/// A saved time as it is used: one of the offered times, else 30.
pub fn allowed_clipboard_seconds(saved: u32) -> u64 {
    if CLIPBOARD_CHOICES.contains(&saved) {
        u64::from(saved)
    } else {
        CLIPBOARD_SECONDS
    }
}

/// The time in force now.
pub fn clipboard_seconds() -> u64 {
    CLIPBOARD_SECS.load(Ordering::Relaxed)
}

/// `~/QubesIncoming`, when the Qubes features are on and the folder exists:
/// where file pickers for imports start.
pub fn incoming_dir() -> Option<std::path::PathBuf> {
    if !FEATURES_ON.load(Ordering::Relaxed) || !is_qubes() {
        return None;
    }
    let dir = std::path::Path::new(&std::env::var_os("HOME")?).join("QubesIncoming");
    dir.is_dir().then_some(dir)
}

/// True when the master switch is on (and, as everywhere, only then are the
/// options in force).
pub fn features_on() -> bool {
    FEATURES_ON.load(Ordering::Relaxed)
}

/// True when what the app copies for the user (a sign-in link) is removed
/// from the clipboard again after `clipboard_seconds()`.
pub fn clear_clipboard() -> bool {
    CLEAR_CLIPBOARD.load(Ordering::Relaxed)
}

/// The clipboard is cleared only while it still holds what the app put there;
/// anything the user copied since stays untouched.
pub fn clipboard_still_ours(current: Option<&str>, put: &str) -> bool {
    !put.is_empty() && current == Some(put)
}

/// A file another qube copied here (`~/QubesIncoming/<qube>/<file>`).
#[derive(Debug, PartialEq, Eq)]
pub struct Incoming {
    pub qube: String,
    pub path: std::path::PathBuf,
}

/// The files of `root/<qube>/` with one of `extensions`, for the import of
/// what other qubes sent. Only regular files directly inside a qube's folder
/// are listed (no links, no sub-folders), at most `MAX_INCOMING` of them and
/// none larger than `max_bytes`; the qube name must be a valid name.
pub fn incoming_files(root: &Path, extensions: &[&str], max_bytes: u64) -> Vec<Incoming> {
    let mut found = Vec::new();
    let Ok(qubes) = std::fs::read_dir(root) else {
        return found;
    };
    let mut qubes: Vec<_> = qubes.flatten().collect();
    qubes.sort_by_key(|entry| entry.file_name());
    for qube in qubes {
        let name = qube.file_name().to_string_lossy().into_owned();
        let is_dir = qube.file_type().is_ok_and(|kind| kind.is_dir());
        if !is_dir || !valid_qube(&name) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(qube.path()) else {
            continue;
        };
        let mut files: Vec<_> = files.flatten().collect();
        files.sort_by_key(|entry| entry.file_name());
        for file in files {
            let path = file.path();
            let wanted = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| extensions.iter().any(|want| ext.eq_ignore_ascii_case(want)));
            // `symlink_metadata` does not follow a link.
            let regular = std::fs::symlink_metadata(&path)
                .is_ok_and(|meta| meta.is_file() && meta.len() <= max_bytes);
            if wanted && regular {
                if found.len() >= MAX_INCOMING {
                    return found;
                }
                found.push(Incoming {
                    qube: name.clone(),
                    path,
                });
            }
        }
    }
    found
}

/// The most files taken from `~/QubesIncoming` in one import.
pub const MAX_INCOMING: usize = 200;

/// True when outgoing mail sessions must not name this computer.
pub fn neutral_hello() -> bool {
    NEUTRAL_HELLO.load(Ordering::Relaxed)
}

/// The qube links go to, when that is switched on.
pub fn link_target() -> Option<String> {
    LINK_QUBE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The program and arguments that send a web address to a qube. Without a
/// shell; only `http` and `https` addresses go.
pub fn link_command(qube: &str, url: &str) -> Result<(String, Vec<String>), String> {
    if !valid_qube(qube) {
        return Err("The qube name for links is not valid.".into());
    }
    let parsed = url::Url::parse(url.trim()).map_err(|_| "The link is not valid.".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("Only web links are sent to another qube.".into());
    }
    Ok((
        "qvm-open-in-vm".into(),
        vec![qube.to_owned(), parsed.as_str().to_owned()],
    ))
}

/// Sends a web link to the chosen qube. `None` when links are not routed to a
/// qube (the caller then opens it as before). When they are, a failure is an
/// error: the link is never opened in this qube instead.
pub fn open_link(url: &str) -> Option<Result<(), String>> {
    open_link_for(url, None)
}

/// [`open_link`] for a link in a message whose sender has a trust profile,
/// which wins over the choices per site.
pub fn open_link_for(url: &str, profile: Option<LinkTarget>) -> Option<Result<(), String>> {
    // Other schemes (mailto, tel) are handled here as before.
    let parsed = url::Url::parse(url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let rule = profile.or_else(|| {
        parsed.host_str().and_then(|host| {
            let rules = LINK_RULES.lock().unwrap_or_else(|e| e.into_inner());
            rule_for_host(&rules, host)
        })
    });
    let qube = match rule {
        // A rule for this site wins over the general choice.
        Some(LinkTarget::Here) => return None,
        Some(LinkTarget::Qube(qube)) => qube,
        None => link_target()?,
    };
    Some(link_command(&qube, url).and_then(|(program, args)| {
        std::process::Command::new(&program)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|mut child| {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            })
            .map_err(|error| format!("Could not send the link to {qube}: {error}"))
    }))
}

/// What kind of qube this is, as Qubes reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Unknown,
    App,
    Template,
    Standalone,
    Disposable,
}

impl Kind {
    /// A small number for the UI: 0 unknown, 1 app, 2 template, 3 standalone,
    /// 4 disposable.
    pub fn code(self) -> i32 {
        match self {
            Kind::Unknown => 0,
            Kind::App => 1,
            Kind::Template => 2,
            Kind::Standalone => 3,
            Kind::Disposable => 4,
        }
    }
}

/// Reads the text `qubesdb-read /qubes-vm-type` prints (`AppVM`, `TemplateVM`,
/// `StandaloneVM`, `DispVM`).
pub fn parse_kind(text: &str) -> Kind {
    match text.trim() {
        "AppVM" => Kind::App,
        "TemplateVM" => Kind::Template,
        "StandaloneVM" => Kind::Standalone,
        "DispVM" => Kind::Disposable,
        _ => Kind::Unknown,
    }
}

/// The kind of this qube; `Unknown` outside Qubes or when it cannot be read.
pub fn kind() -> Kind {
    if !is_qubes() {
        return Kind::Unknown;
    }
    std::process::Command::new("qubesdb-read")
        .arg("/qubes-vm-type")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| parse_kind(&String::from_utf8_lossy(&out.stdout)))
        .unwrap_or(Kind::Unknown)
}

/// Whether this qube is part of Whonix (traffic goes through Tor).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whonix {
    No,
    Workstation,
    Gateway,
}

/// The Whonix role from the marker files its base packages install
/// (`exists` answers for a path; injected so it can be tested).
pub fn whonix_from(exists: impl Fn(&str) -> bool) -> Whonix {
    if exists("/usr/share/anon-ws-base-files/workstation") {
        Whonix::Workstation
    } else if exists("/usr/share/anon-gw-base-files/gateway") {
        Whonix::Gateway
    } else {
        Whonix::No
    }
}

/// The Whonix role of this computer; `No` outside Qubes OS.
pub fn whonix() -> Whonix {
    if !is_qubes() {
        return Whonix::No;
    }
    whonix_from(|path| Path::new(path).exists())
}

/// A sentence for a Whonix qube, else nothing.
pub fn whonix_notice(role: Whonix) -> Option<&'static str> {
    match role {
        Whonix::Workstation => Some(
            "This is a Whonix workstation: mail goes through Tor, so connections are slow and some servers refuse them. Keep \"Load remote images\" off.",
        ),
        Whonix::Gateway => Some(
            "This is a Whonix gateway: it should not run a mail app. Use a Whonix workstation.",
        ),
        Whonix::No => None,
    }
}

/// A sentence about this qube when it matters, else nothing.
pub fn kind_notice(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Template => Some(
            "This is a template qube: whatever is saved here is shared with every qube based on it. Run the mail app in an app qube instead.",
        ),
        Kind::Disposable => Some(
            "This is a disposable qube: the mailbox, settings and keys are lost when it closes. Use it for reading one message, not as your mail qube.",
        ),
        _ => None,
    }
}

/// True when the routing table text (`/proc/net/route`) has a default route:
/// a line whose destination and mask are both zero and whose flags say "up".
pub fn parse_has_default_route(table: &str) -> bool {
    table.lines().skip(1).any(|line| {
        let mut columns = line.split_whitespace();
        let (_, dest, _, flags, mask) = (
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
            columns.nth(3),
        );
        let up = flags
            .and_then(|flags| u32::from_str_radix(flags, 16).ok())
            .is_some_and(|flags| flags & 1 != 0);
        dest == Some("00000000") && mask == Some("00000000") && up
    })
}

/// True when this computer has a way out to the network (a default route).
/// An unreadable table counts as "yes", so nothing is claimed without a reason.
pub fn has_network() -> bool {
    std::fs::read_to_string("/proc/net/route")
        .map(|table| parse_has_default_route(&table))
        .unwrap_or(true)
}

/// Said when a qube has no network qube attached.
pub const NO_NETWORK_NOTICE: &str = "No network is attached to this qube (no default route), so mail cannot be fetched or sent. Choose a network qube in this qube's settings, or work offline.";

/// The name of this qube: the host name Qubes gives it.
pub fn this_qube() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| valid_qube(name))
        .unwrap_or_else(|| "this-qube".to_owned())
}

/// True when `program` is an executable file on `PATH`.
pub fn tool_found(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

/// What the setup check looks at.
pub struct SetupFacts<'a> {
    pub this_qube: &'a str,
    pub kind: Kind,
    pub open_in_vm: bool,
    pub copy: bool,
    pub convert_pdf: bool,
    pub list: bool,
    /// `none`, `client` or `backend` (Split GPG 2).
    pub split_gpg: &'a str,
    /// The qubes the app sends links, files and previews to (valid names).
    pub targets: &'a [String],
    /// The vault qube for passwords (empty: none chosen).
    pub vault: &'a str,
    /// `qrexec-client-vm` is in this qube.
    pub qrexec_client: bool,
}

/// A readable report: which Qubes programs this qube has, and the dom0 policy
/// lines each enabled feature needs. Nothing is written anywhere; policy is
/// edited in dom0 by the person. The service names other than Split GPG's are
/// from memory of Qubes' defaults: compare them with the policy in dom0.
pub fn setup_report(facts: &SetupFacts<'_>) -> String {
    let mark = |found: bool| if found { "found" } else { "missing" };
    let mut out = format!(
        "Qubes OS setup check for the qube \"{}\"\n\n",
        facts.this_qube
    );
    if let Some(notice) = kind_notice(facts.kind) {
        out.push_str(notice);
        out.push_str("\n\n");
    }
    out.push_str("Programs in this qube:\n");
    for (found, name, what) in [
        (
            facts.open_in_vm,
            "qvm-open-in-vm",
            "open files and web links in another qube",
        ),
        (facts.copy, "qvm-copy", "send a file to another qube"),
        (
            facts.convert_pdf,
            "qvm-convert-pdf",
            "convert a PDF in a disposable before showing it",
        ),
        (facts.list, "qvm-ls", "check that a named qube exists"),
    ] {
        out.push_str(&format!("  {name}: {} ({what})\n", mark(found)));
    }
    out.push_str(&format!("  Split GPG 2: {}\n\n", facts.split_gpg));
    out.push_str(
        "Policy lines to review in dom0 (file /etc/qubes/policy.d/30-user.policy; the first matching line wins). Start with ask, then change to allow for a fixed target you trust: every extra prompt is a chance for a mistake, and never allow a service for every qube.\n",
    );
    let me = facts.this_qube;
    for target in facts.targets {
        if facts.open_in_vm {
            out.push_str(&format!("  qubes.OpenInVM * {me} {target} ask\n"));
            out.push_str(&format!("  qubes.OpenURL * {me} {target} ask\n"));
        }
    }
    if facts.copy {
        out.push_str(&format!("  qubes.Filecopy * {me} @default ask\n"));
    }
    if facts.convert_pdf {
        out.push_str(&format!("  qubes.PdfConvert * {me} @dispvm allow\n"));
    }
    if facts.split_gpg == "client" {
        out.push_str(&format!(
            "  qubes.Gpg2 + {me} @default allow target=<backend-qube>   (from the Split GPG 2 guide; the backend asks you on each use)\n"
        ));
    }
    if !facts.vault.is_empty() {
        let vault = facts.vault;
        out.push_str(&format!(
            "\nVault qube \"{vault}\" for passwords and tokens (qrexec-client-vm: {}). One line per operation, so each can be allowed or asked on its own (`+get` reads a secret):\n",
            mark(facts.qrexec_client)
        ));
        for operation in crate::accounts::secrets::vault::OPERATIONS {
            out.push_str(&format!(
                "  {} +{operation} {me} {vault} ask\n",
                crate::accounts::secrets::vault::SERVICE
            ));
        }
        out.push_str(&format!(
            "In the qube \"{vault}\" (it needs Rustmail installed), create the executable file /etc/qubes-rpc/{} holding exactly these two lines:\n  #!/bin/sh\n  exec rustmail vault-service\nThe vault keeps what it is given in ~/.local/share/rustmail-vault/vault.json (mode 600), separately for each calling qube. It does not need network access.\n",
            crate::accounts::secrets::vault::SERVICE
        ));
    }
    out.push_str("\nNothing was changed. Never use qubes.VMShell for any of this.\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sender_profile_needs_an_unsuspicious_sender() {
        let rules = parse_sender_rules(
            "Bob@Example.org=work; @bank.example=banking; friends.example=here; \
             bad line; x y@a.example=work; unknown=@dispvm:strangers",
        );
        assert_eq!(rules.len(), 4, "{rules:?}");
        let qube = |name: &str| Some(LinkTarget::Qube(name.to_owned()));
        let target = |address, known, suspicious| sender_target(&rules, address, known, suspicious);
        assert_eq!(target("bob@example.org", false, false), qube("work"));
        assert_eq!(target("a@mail.bank.example", false, false), qube("banking"));
        assert_eq!(
            target("a@friends.example", false, false),
            Some(LinkTarget::Here)
        );
        assert_eq!(target("known@else.example", true, false), None);
        assert_eq!(
            target("new@else.example", false, false),
            qube("@dispvm:strangers")
        );
        // A forged-looking message gets no trust from its From line.
        assert_eq!(
            target("bob@example.org", true, true),
            qube("@dispvm:strangers")
        );
        assert_eq!(sender_target(&[], "bob@example.org", false, true), None);
        assert_eq!(
            sender_target(
                &parse_sender_rules("a@b.example=work"),
                "n@c.example",
                false,
                false
            ),
            qube(DEFAULT_QUBE)
        );
    }

    #[test]
    fn qubes_is_found_by_the_marker_unless_the_variable_says_otherwise() {
        assert!(decide(None, true));
        assert!(!decide(None, false));
        assert!(decide(Some("on"), false));
        assert!(!decide(Some("off"), true));
        assert!(decide(Some("maybe"), true));
    }

    #[test]
    fn nothing_is_active_with_the_master_switch_off() {
        let _turn = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut settings = Settings {
            qubes_neutral_hello: true,
            qubes_link_mode: 1,
            qubes_link_qube: "viewer".into(),
            ..Settings::default()
        };
        apply(&settings);
        assert!(!neutral_hello());
        assert_eq!(link_target(), None);
        assert!(open_link("https://example.org/").is_none());
        settings.qubes_features = true;
        apply(&settings);
        assert!(neutral_hello());
        assert_eq!(link_target().as_deref(), Some("viewer"));
        settings.qubes_link_qube = "  ".into();
        apply(&settings);
        assert_eq!(link_target().as_deref(), Some(DEFAULT_QUBE));
        // A mail link is not routed; only web links are.
        assert!(open_link("mailto:a@example.org").is_none());
        settings.qubes_link_mode = 0;
        settings.qubes_neutral_hello = false;
        apply(&settings);
        assert!(!neutral_hello());
        assert_eq!(link_target(), None);
    }

    #[test]
    fn the_kind_is_read_and_only_template_and_disposable_get_a_notice() {
        assert_eq!(parse_kind("AppVM\n"), Kind::App);
        assert_eq!(parse_kind("TemplateVM"), Kind::Template);
        assert_eq!(parse_kind("DispVM"), Kind::Disposable);
        assert_eq!(parse_kind("StandaloneVM"), Kind::Standalone);
        assert_eq!(parse_kind("dom0"), Kind::Unknown);
        assert!(kind_notice(Kind::Template).is_some());
        assert!(kind_notice(Kind::Disposable).is_some());
        assert!(kind_notice(Kind::App).is_none());
        assert!(kind_notice(Kind::Unknown).is_none());
        assert_eq!(
            [
                Kind::Unknown,
                Kind::App,
                Kind::Template,
                Kind::Standalone,
                Kind::Disposable
            ]
            .map(Kind::code),
            [0, 1, 2, 3, 4]
        );
    }

    #[test]
    fn whonix_is_told_from_its_marker_files() {
        let ws = |p: &str| p == "/usr/share/anon-ws-base-files/workstation";
        let gw = |p: &str| p == "/usr/share/anon-gw-base-files/gateway";
        assert_eq!(whonix_from(ws), Whonix::Workstation);
        assert_eq!(whonix_from(gw), Whonix::Gateway);
        assert_eq!(whonix_from(|_| false), Whonix::No);
        assert!(whonix_notice(Whonix::Workstation).unwrap().contains("Tor"));
        assert!(whonix_notice(Whonix::Gateway).is_some());
        assert!(whonix_notice(Whonix::No).is_none());
    }

    #[test]
    fn the_tor_friendly_mode_blocks_remote_content_only_with_the_master_switch_on() {
        let _turn = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut settings = Settings {
            qubes_tor_mode: true,
            ..Settings::default()
        };
        assert!(
            !blocks_remote_content(&settings),
            "master switch off: nothing changes"
        );
        apply(&settings);
        assert!(!tor_mode());
        settings.qubes_features = true;
        assert!(blocks_remote_content(&settings));
        apply(&settings);
        assert!(tor_mode());
        settings.qubes_tor_mode = false;
        apply(&settings);
        assert!(!tor_mode());
        apply(&Settings::default());
    }

    #[test]
    fn the_incoming_folder_is_offered_only_with_the_switch_on() {
        let _turn = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        apply(&Settings::default());
        assert!(incoming_dir().is_none());
    }

    #[test]
    fn a_default_route_is_found_only_when_it_is_up() {
        let head =
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n";
        let up = format!("{head}eth0\t00000000\t0100000A\t0003\t0\t0\t0\t00000000\t0\t0\t0\n");
        assert!(parse_has_default_route(&up));
        let down = format!("{head}eth0\t00000000\t0100000A\t0002\t0\t0\t0\t00000000\t0\t0\t0\n");
        assert!(!parse_has_default_route(&down));
        let local = format!("{head}eth0\t0000000A\t00000000\t0001\t0\t0\t0\t000000FF\t0\t0\t0\n");
        assert!(!parse_has_default_route(&local));
        assert!(!parse_has_default_route(head));
        assert!(!parse_has_default_route(""));
    }

    #[test]
    fn the_setup_report_lists_tools_and_policy_for_the_named_targets_only() {
        let targets = vec!["viewer".to_owned(), "@dispvm".to_owned()];
        let report = setup_report(&SetupFacts {
            this_qube: "mail",
            kind: Kind::App,
            open_in_vm: true,
            copy: false,
            convert_pdf: true,
            list: false,
            split_gpg: "client",
            targets: &targets,
            vault: "",
            qrexec_client: false,
        });
        assert!(report.contains("qvm-open-in-vm: found"));
        assert!(report.contains("qvm-copy: missing"));
        assert!(report.contains("qubes.OpenInVM * mail viewer ask"));
        assert!(report.contains("qubes.OpenURL * mail @dispvm ask"));
        assert!(report.contains("qubes.PdfConvert * mail @dispvm allow"));
        assert!(report.contains("qubes.Gpg2 + mail @default allow target=<backend-qube>"));
        assert!(!report.contains("qubes.Filecopy"));
        assert!(report.contains("Nothing was changed"));
        assert!(
            !report.contains("rustmail.Credential"),
            "no vault, no vault lines"
        );
        let with_vault = setup_report(&SetupFacts {
            this_qube: "mail",
            kind: Kind::App,
            open_in_vm: false,
            copy: false,
            convert_pdf: false,
            list: false,
            split_gpg: "none",
            targets: &[],
            vault: "vault",
            qrexec_client: true,
        });
        assert!(with_vault.contains("rustmail.Credential +get mail vault ask"));
        assert!(with_vault.contains("rustmail.Credential +delete_all mail vault ask"));
        assert!(with_vault.contains("exec rustmail vault-service"));
        assert!(with_vault.contains("qrexec-client-vm: found"));
        // A template qube is warned about first.
        let template = setup_report(&SetupFacts {
            this_qube: "fedora",
            kind: Kind::Template,
            open_in_vm: false,
            copy: false,
            convert_pdf: false,
            list: false,
            split_gpg: "none",
            targets: &[],
            vault: "",
            qrexec_client: false,
        });
        assert!(template.contains("template qube"));
        assert!(!template.contains("qubes.OpenInVM"));
    }

    #[test]
    fn site_rules_pick_a_qube_by_the_longest_matching_site() {
        let rules = parse_link_rules(
            "bank.example=banking; .Shop.example = @dispvm, deep.bank.example=here;bad=work;x.example=-no;=work",
        );
        assert_eq!(rules.len(), 3);
        assert_eq!(
            rule_for_host(&rules, "www.bank.example"),
            Some(LinkTarget::Qube("banking".into()))
        );
        assert_eq!(
            rule_for_host(&rules, "login.deep.bank.example"),
            Some(LinkTarget::Here)
        );
        assert_eq!(
            rule_for_host(&rules, "SHOP.example."),
            Some(LinkTarget::Qube("@dispvm".into()))
        );
        // A look-alike is not a subdomain.
        assert_eq!(rule_for_host(&rules, "notbank.example"), None);
        assert_eq!(rule_for_host(&rules, "example"), None);
        assert!(parse_link_rules(&"a.b=c;".repeat(200)).len() <= 64);
    }

    #[test]
    fn the_clipboard_is_cleared_only_when_it_still_holds_what_we_put_there() {
        let _turn = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(clipboard_still_ours(Some("a"), "a"));
        assert!(!clipboard_still_ours(Some("b"), "a"));
        assert!(!clipboard_still_ours(None, "a"));
        assert!(!clipboard_still_ours(Some(""), ""));
        let mut settings = Settings {
            qubes_clear_clipboard: true,
            ..Settings::default()
        };
        apply(&settings);
        assert!(!clear_clipboard());
        settings.qubes_features = true;
        apply(&settings);
        assert!(clear_clipboard());
        settings.qubes_features = false;
        apply(&settings);
        assert!(!clear_clipboard());
        assert_eq!(allowed_clipboard_seconds(60), 60);
        assert_eq!(allowed_clipboard_seconds(0), 30);
        assert_eq!(allowed_clipboard_seconds(7), 30);
        settings.qubes_clipboard_seconds = 120;
        settings.qubes_features = true;
        apply(&settings);
        assert_eq!(clipboard_seconds(), 120);
        assert!(features_on());
        settings.qubes_features = false;
        apply(&settings);
        assert!(!features_on());
    }

    #[test]
    fn incoming_files_skip_links_folders_big_files_and_other_types() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let work = root.join("work");
        std::fs::create_dir_all(work.join("sub")).unwrap();
        std::fs::create_dir_all(root.join("-bad")).unwrap();
        std::fs::write(work.join("a.vcf"), "x").unwrap();
        std::fs::write(work.join("B.VCF"), "x").unwrap();
        std::fs::write(work.join("c.txt"), "x").unwrap();
        std::fs::write(work.join("big.vcf"), vec![b'x'; 50]).unwrap();
        std::fs::write(work.join("sub").join("d.vcf"), "x").unwrap();
        std::fs::write(root.join("-bad").join("e.vcf"), "x").unwrap();
        std::fs::write(root.join("loose.vcf"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(work.join("a.vcf"), work.join("link.vcf")).unwrap();
        let found = incoming_files(root, &["vcf"], 10);
        let names: Vec<_> = found
            .iter()
            .map(|f| {
                (
                    f.qube.as_str(),
                    f.path.file_name().unwrap().to_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(names, [("work", "B.VCF"), ("work", "a.vcf")]);
        assert!(incoming_files(&root.join("missing"), &["vcf"], 10).is_empty());
    }

    #[test]
    fn a_site_rule_applies_only_with_the_master_switch_on() {
        let _turn = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut settings = Settings {
            qubes_link_rules: "news.example=here; bank.example=banking".into(),
            qubes_strip_metadata: true,
            ..Settings::default()
        };
        apply(&settings);
        // Master switch off: nothing is routed and nothing is stripped.
        assert!(open_link("https://bank.example/a").is_none());
        assert!(!strip_metadata());
        settings.qubes_features = true;
        settings.qubes_link_mode = 1;
        apply(&settings);
        assert!(strip_metadata());
        // A rule keeps this site here although links otherwise go away.
        assert!(open_link("https://news.example/a").is_none());
        assert!(link_target().is_some());
        settings.qubes_features = false;
        apply(&settings);
        assert!(!strip_metadata());
        assert!(open_link("https://bank.example/a").is_none());
    }

    #[test]
    fn a_link_command_has_no_shell_and_only_web_links() {
        let (program, args) = link_command("@dispvm", "https://example.org/a b?x=1").unwrap();
        assert_eq!(program, "qvm-open-in-vm");
        assert_eq!(args, ["@dispvm", "https://example.org/a%20b?x=1"]);
        assert!(link_command("-x", "https://example.org/").is_err());
        assert!(link_command("work", "file:///etc/passwd").is_err());
        assert!(link_command("work", "javascript:alert(1)").is_err());
        assert!(link_command("work", "mailto:a@example.org").is_err());
        assert!(link_command("work", "not a url").is_err());
        assert!(valid_qube("sys-net.1") && valid_qube("@dispvm:viewer"));
        assert!(!valid_qube("") && !valid_qube("a b") && !valid_qube("@-x"));
    }
}
