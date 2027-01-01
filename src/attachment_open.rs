//! Open a mail attachment outside the app: with the system's program for its
//! type, or, on Qubes OS, in another qube (`qvm-open-in-vm`), by default a
//! disposable one. The attachment is first copied to a private folder under its
//! own name so the viewer sees the real file type; those folders are removed
//! after a day. Nothing is ever run: an attachment is only handed to a viewer,
//! and program-like types are refused for the system opener.
use super::*;
use std::path::{Path, PathBuf};

const FOLDER_PREFIX: &str = "rustmail-open-";
const KEEP_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
/// Qubes' own name for "a new disposable qube".
pub(crate) const DEFAULT_QUBE: &str = "@dispvm";

/// The mode saved in settings: 0 the system's program, 1 another qube.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    System,
    Qube(String),
}

impl Target {
    pub(crate) fn from_settings(mode: u8, qube: &str) -> Result<Self, String> {
        if mode != 1 {
            return Ok(Target::System);
        }
        let qube = qube.trim();
        let qube = if qube.is_empty() { DEFAULT_QUBE } else { qube };
        if valid_qube(qube) {
            Ok(Target::Qube(qube.to_owned()))
        } else {
            Err("The qube name is not valid.".into())
        }
    }
}

/// Per-type choices from the settings text `pdf=@dispvm:viewer; docx=office;
/// png=system`, separated by `;`, `,` or new lines. A target is `system` or a
/// qube name; a line that is not understood is left out (at most 64 are kept).
pub(crate) fn parse_rules(text: &str) -> Vec<(String, Target)> {
    text.split([';', ',', '\n'])
        .filter_map(|part| {
            let (ext, target) = part.split_once('=')?;
            let ext = ext.trim().trim_start_matches(['.', '*']).to_ascii_lowercase();
            let target = target.trim();
            // `tar.gz` is one type of two parts.
            let ext_ok = !ext.is_empty()
                && ext.len() <= 24
                && !ext.ends_with('.')
                && !ext.contains("..")
                && ext
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'));
            if !ext_ok {
                return None;
            }
            if target.eq_ignore_ascii_case("system") {
                Some((ext, Target::System))
            } else if valid_qube(target) {
                Some((ext, Target::Qube(target.to_owned())))
            } else {
                None
            }
        })
        .take(64)
        .collect()
}

/// The target for one file: the rule for its type (the longest ending wins,
/// so `tar.gz` beats `gz`), or the general choice.
pub(crate) fn target_for(file_name: &str, rules: &str, general: Target) -> Target {
    let name = file_name
        .trim_end_matches([' ', '.'])
        .to_ascii_lowercase();
    let rules = parse_rules(rules);
    // Every ending after a dot, from the longest to the shortest.
    for (at, _) in name.match_indices('.') {
        let ext = &name[at + 1..];
        if let Some((_, target)) = rules.iter().find(|(rule, _)| rule == ext) {
            return target.clone();
        }
    }
    general
}

/// The qubes the rules and the general choice name that the system does not
/// know (`known` is what `qvm-ls` lists). A disposable-qube template after
/// `@dispvm:` is checked; plain `@dispvm` is always there.
pub(crate) fn unknown_qubes(
    general: &str,
    rules: &str,
    known: &[String],
) -> Vec<String> {
    let mut wanted: Vec<String> = parse_rules(rules)
        .into_iter()
        .filter_map(|(_, target)| match target {
            Target::Qube(name) => Some(name),
            Target::System => None,
        })
        .collect();
    if valid_qube(general.trim()) {
        wanted.push(general.trim().to_owned());
    }
    let mut missing: Vec<String> = wanted
        .into_iter()
        .filter_map(|name| {
            let name = name.strip_prefix("@dispvm").unwrap_or(&name).to_owned();
            let name = name.strip_prefix(':').unwrap_or(&name).to_owned();
            (!name.is_empty() && !known.contains(&name)).then_some(name)
        })
        .collect();
    missing.sort();
    missing.dedup();
    missing
}

/// The names `qvm-ls --raw-list` prints, or nothing when it is not there.
async fn known_qubes() -> Vec<String> {
    let run = tokio::process::Command::new("qvm-ls")
        .arg("--raw-list")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(5), run).await {
        Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Tells the person which named qubes do not exist (Qubes only; nothing is
/// said when `qvm-ls` is not available).
async fn warn_unknown(weak: slint::Weak<AppWindow>, general: String, rules: String) {
    if !qubes_available() {
        return;
    }
    let known = known_qubes().await;
    if known.is_empty() {
        return;
    }
    let missing = unknown_qubes(&general, &rules, &known);
    if missing.is_empty() {
        return;
    }
    let _ = weak.upgrade_in_event_loop(move |app| {
        use crate::ui_message::AppWindowMessages;
        app.set_sync_status(UiMessage::detail(
            "No qube with this name: {}",
            missing.join(", "),
        ));
    });
}

/// Qube names are letters, digits, `-`, `_` and `.`; `@dispvm` and
/// `@dispvm:name` select a disposable qube. A name never starts with `-`, so
/// it cannot be read as an option.
pub(crate) fn valid_qube(name: &str) -> bool {
    let rest = name.strip_prefix('@').unwrap_or(name);
    !name.is_empty()
        && name.len() <= 64
        && !rest.starts_with('-')
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

/// Types a desktop would run, install or script instead of showing.
pub(crate) fn runs_code(name: &str) -> bool {
    const RISKY: &[&str] = &[
        "exe", "com", "bat", "cmd", "msi", "scr", "pif", "lnk", "ps1", "psm1", "vbs", "vbe", "js",
        "jse", "wsf", "wsh", "hta", "cpl", "dll", "reg", "jar", "sh", "bash", "zsh", "command",
        "desktop", "app", "appimage", "run", "bin", "dmg", "pkg", "deb", "rpm", "scf", "url",
        "terminal", "workflow", "action", "gadget",
    ];
    let lower = name.trim_end_matches([' ', '.']).to_ascii_lowercase();
    lower
        .rsplit('.')
        .next()
        .filter(|_| lower.contains('.'))
        .is_some_and(|ext| RISKY.contains(&ext))
}

/// Removes this app's private folders older than a day. Links are never
/// followed: a link in the way is skipped.
fn purge_old(root: &Path, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(FOLDER_PREFIX) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > KEEP_FOR);
        if meta.is_dir() && !meta.file_type().is_symlink() && old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Copies the cached attachment to a new private folder under its own name.
/// The copy is `0600`, so it is never executable.
pub(crate) fn private_copy(source: &Path, name: &str, root: &Path) -> Result<PathBuf, String> {
    purge_old(root, std::time::SystemTime::now());
    let folder = tempfile::Builder::new()
        .prefix(FOLDER_PREFIX)
        .tempdir_in(root)
        .map_err(|error| error.to_string())?
        .keep();
    let target = folder.join(crate::documents::safe_name(name));
    std::fs::copy(source, &target).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    Ok(target)
}

/// Writes `bytes` to a new private folder as `name` (`0600`, never
/// executable), for handing a whole message to another qube.
pub(crate) fn private_write(bytes: &[u8], name: &str, root: &Path) -> Result<PathBuf, String> {
    purge_old(root, std::time::SystemTime::now());
    let folder = tempfile::Builder::new()
        .prefix(FOLDER_PREFIX)
        .tempdir_in(root)
        .map_err(|error| error.to_string())?
        .keep();
    let target = folder.join(crate::documents::safe_name(name));
    std::fs::write(&target, bytes).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    Ok(target)
}

/// Hands `copy` to `qvm-copy` on its own thread (Qubes asks which qube and
/// whether to allow it); `report` hears about a failure.
pub(crate) fn run_qvm_copy(copy: PathBuf, report: impl Fn(String) + Send + 'static) {
    std::thread::spawn(move || {
        match std::process::Command::new("qvm-copy")
            .arg(&copy)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => report(format!("qvm-copy ended with {status}")),
            Err(error) => report(error.to_string()),
        }
    });
}

/// Sends the whole message `message_id` (its original `.eml`) to another qube
/// with `qvm-copy`. Runs on the Tokio runtime.
pub(crate) async fn send_message_to_qube(
    core: Arc<rustmail_core::Core>,
    message_id: i64,
    report: impl Fn(String) + Send + 'static,
) {
    let result: Result<PathBuf, String> = async {
        if !rustmail_core::qubes::tool_found("qvm-copy") {
            return Err("qvm-copy was not found; this works only inside a Qubes OS qube.".into());
        }
        let raw = core
            .original_message(message_id)
            .await
            .map_err(|error| error.to_string())?;
        tokio::task::spawn_blocking(move || {
            private_write(&raw, &format!("message-{message_id}.eml"), &std::env::temp_dir())
        })
        .await
        .map_err(|error| error.to_string())?
    }
    .await;
    match result {
        Err(error) => report(error),
        Ok(copy) => run_qvm_copy(copy, report),
    }
}

/// The program and arguments for one launch. Without a shell.
pub(crate) fn command_line(target: &Target, file: &Path) -> (String, Vec<std::ffi::OsString>) {
    match target {
        Target::Qube(qube) => (
            "qvm-open-in-vm".into(),
            vec![qube.into(), file.as_os_str().to_owned()],
        ),
        Target::System => {
            #[cfg(target_os = "macos")]
            let program = "open";
            #[cfg(windows)]
            let program = "explorer.exe";
            #[cfg(not(any(target_os = "macos", windows)))]
            let program = "xdg-open";
            (program.into(), vec![file.as_os_str().to_owned()])
        }
    }
}

/// True when this system has Qubes' `qvm-open-in-vm` on its path.
pub(crate) fn qubes_available() -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir.join("qvm-open-in-vm").is_file())
    })
}

fn start(program: &str, args: &[std::ffi::OsString]) -> std::io::Result<std::process::Child> {
    #[cfg(not(linux_desktop))]
    use std::process::Stdio;
    #[cfg(linux_desktop)]
    let mut command = crate::browser::host_command(program);
    #[cfg(not(linux_desktop))]
    let mut command = std::process::Command::new(program);
    #[cfg(not(linux_desktop))]
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.args(args).spawn()
}

/// Starts the viewer and returns at once. A non-zero exit later (the opener
/// reports it when no program handles the type, or when Qubes refuses) is
/// handed to `failed` from a helper thread.
fn launch(target: &Target, file: &Path, failed: impl FnOnce(String) + Send + 'static) {
    let (program, args) = command_line(target, file);
    match start(&program, &args) {
        Err(error) => failed(format!("{program}: {error}")),
        Ok(mut child) => {
            std::thread::spawn(move || match child.wait() {
                Ok(status) if status.success() => {}
                Ok(status) => failed(format!("{program} exited with {status}")),
                Err(error) => failed(error.to_string()),
            });
        }
    }
}

/// Opens one stored attachment. Runs on the Tokio runtime; `report` shows a
/// failure and must be safe to call from any thread.
pub(crate) async fn open(
    core: Arc<rustmail_core::Core>,
    attachment_id: i64,
    file_name: String,
    report: impl Fn(String) + Clone + Send + 'static,
) {
    let result: Result<(Target, PathBuf), String> = async {
        let settings = core
            .get_settings()
            .await
            .map_err(|error| error.to_string())?;
        let general =
            Target::from_settings(settings.attachment_open_mode, &settings.attachment_open_qube)?;
        // The sender's trust profile wins over the choice for the file type.
        let profile = core
            .attachment_trust_target(attachment_id)
            .await
            .map_err(|error| error.to_string())?;
        let target = match profile {
            Some(rustmail_core::qubes::LinkTarget::Qube(qube)) => Target::Qube(qube),
            Some(rustmail_core::qubes::LinkTarget::Here) => Target::System,
            None => target_for(&file_name, &settings.attachment_open_rules, general),
        };
        if target == Target::System && runs_code(&file_name) {
            return Err(
                "This type of file would run on this computer. Save it, or open it in a qube."
                    .into(),
            );
        }
        let cached = core
            .get_attachment(attachment_id)
            .await
            .map_err(|error| error.to_string())?;
        let copy = tokio::task::spawn_blocking(move || {
            private_copy(Path::new(&cached), &file_name, &std::env::temp_dir())
        })
        .await
        .map_err(|error| error.to_string())??;
        Ok((target, copy))
    }
    .await;
    match result {
        Err(error) => report(error),
        Ok((target, copy)) => {
            let on_failure = report.clone();
            launch(&target, &copy, on_failure);
        }
    }
}

/// Sends one stored attachment to another qube with `qvm-copy`: a private
/// copy under its own name is handed over, and Qubes asks which qube and
/// whether to allow it. Nothing is opened or run. Runs on the Tokio runtime.
pub(crate) async fn send_to_qube(
    core: Arc<rustmail_core::Core>,
    attachment_id: i64,
    file_name: String,
    report: impl Fn(String) + Send + 'static,
) {
    let result: Result<PathBuf, String> = async {
        if !rustmail_core::qubes::tool_found("qvm-copy") {
            return Err("qvm-copy was not found; this works only inside a Qubes OS qube.".into());
        }
        let cached = core
            .get_attachment(attachment_id)
            .await
            .map_err(|error| error.to_string())?;
        tokio::task::spawn_blocking(move || {
            private_copy(Path::new(&cached), &file_name, &std::env::temp_dir())
        })
        .await
        .map_err(|error| error.to_string())?
    }
    .await;
    match result {
        Err(error) => report(error),
        // qvm-copy shows its own dialog and waits for the answer.
        Ok(copy) => run_qvm_copy(copy, report),
    }
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let ui = app.global::<AttachmentOpenUi>();
    ui.set_qubes_found(qubes_available());
    let (weak, state_for_load, runtime_for_load) =
        (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_load(move || {
        let Some(core) = state_for_load.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let weak = weak.clone();
        runtime_for_load.spawn(async move {
            let Ok(settings) = core.get_settings().await else {
                return;
            };
            let _ = weak.upgrade_in_event_loop(move |app| {
                let ui = app.global::<AttachmentOpenUi>();
                ui.set_mode(i32::from(settings.attachment_open_mode.min(1)));
                ui.set_qube(settings.attachment_open_qube.into());
                ui.set_rules(settings.attachment_open_rules.into());
            });
        });
    });
    let (rules_state, rules_runtime, rules_weak) =
        (Rc::clone(state), Rc::clone(runtime), app.as_weak());
    ui.on_save_rules(move |rules| {
        let Some(core) = rules_state.borrow().core.clone() else {
            return;
        };
        let rules = rules.trim().to_owned();
        let weak = rules_weak.clone();
        let general = rules_weak
            .upgrade()
            .map(|app| {
                let ui = app.global::<AttachmentOpenUi>();
                if ui.get_mode() == 1 {
                    ui.get_qube().to_string()
                } else {
                    String::new()
                }
            })
            .unwrap_or_default();
        rules_runtime.spawn(async move {
            let _ = core.set_attachment_open_rules(rules.clone()).await;
            warn_unknown(weak, general, rules).await;
        });
    });
    let (state, runtime, save_weak) = (Rc::clone(state), Rc::clone(runtime), app.as_weak());
    ui.on_save(move |mode, qube| {
        let Some(core) = state.borrow().core.clone() else {
            return;
        };
        let mode = u8::try_from(mode).unwrap_or(0).min(1);
        let qube = qube.trim().to_owned();
        let weak = save_weak.clone();
        let rules = save_weak
            .upgrade()
            .map(|app| app.global::<AttachmentOpenUi>().get_rules().to_string())
            .unwrap_or_default();
        runtime.spawn(async move {
            let _ = core.set_attachment_open(mode, qube.clone()).await;
            if mode == 1 {
                warn_unknown(weak, qube, rules).await;
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_picks_the_target_for_a_file_type() {
        let rules = "pdf=@dispvm:viewer; .DOCX = office, png=system;bad;x=-no;=work;exe=ok";
        let parsed = parse_rules(rules);
        assert_eq!(
            parsed,
            [
                ("pdf".to_owned(), Target::Qube("@dispvm:viewer".into())),
                ("docx".to_owned(), Target::Qube("office".into())),
                ("png".to_owned(), Target::System),
                ("exe".to_owned(), Target::Qube("ok".into())),
            ]
        );
        let general = Target::Qube("@dispvm".into());
        assert_eq!(
            target_for("Report.PDF", rules, general.clone()),
            Target::Qube("@dispvm:viewer".into())
        );
        assert_eq!(target_for("pic.png", rules, general.clone()), Target::System);
        assert_eq!(target_for("notes.txt", rules, general.clone()), general);
        assert_eq!(target_for("README", rules, general.clone()), general);
        // The longest ending wins.
        let tar = "gz=system; tar.gz=archiver";
        assert_eq!(
            target_for("backup.TAR.GZ", tar, general.clone()),
            Target::Qube("archiver".into())
        );
        assert_eq!(target_for("data.gz", tar, general.clone()), Target::System);
        assert!(parse_rules("a..b=x; .=y; tar.=z").is_empty());
        assert_eq!(target_for("a.pdf", "", Target::System), Target::System);
        assert!(parse_rules(&"a=b;".repeat(200)).len() <= 64);
    }

    #[test]
    fn unknown_qubes_are_named_once() {
        let known = ["work".to_owned(), "viewer".to_owned()];
        assert!(unknown_qubes("@dispvm", "pdf=@dispvm:viewer; doc=work", &known).is_empty());
        assert_eq!(
            unknown_qubes("vault", "pdf=@dispvm:gone; doc=gone; png=system", &known),
            ["gone", "vault"]
        );
        assert!(unknown_qubes("", "", &known).is_empty());
    }

    #[test]
    fn qube_names_cannot_become_options() {
        assert!(valid_qube("work"));
        assert!(valid_qube("sys-net.1"));
        assert!(valid_qube("@dispvm"));
        assert!(valid_qube("@dispvm:viewer"));
        assert!(!valid_qube(""));
        assert!(!valid_qube("-x"));
        assert!(!valid_qube("@-x"));
        assert!(!valid_qube("a b"));
        assert!(!valid_qube("a;b"));
        assert!(!valid_qube(&"a".repeat(65)));
    }

    #[test]
    fn the_target_follows_the_saved_mode() {
        assert_eq!(Target::from_settings(0, "work"), Ok(Target::System));
        assert_eq!(Target::from_settings(9, "work"), Ok(Target::System));
        assert_eq!(
            Target::from_settings(1, "  "),
            Ok(Target::Qube("@dispvm".into()))
        );
        assert_eq!(
            Target::from_settings(1, " work "),
            Ok(Target::Qube("work".into()))
        );
        assert!(Target::from_settings(1, "-bad").is_err());
    }

    #[test]
    fn program_like_files_are_not_given_to_the_system() {
        for name in [
            "setup.exe",
            "Invoice.PDF.exe",
            "run.sh",
            "x.desktop",
            "a.JAR",
            "script.js ",
            "x.bat.",
        ] {
            assert!(runs_code(name), "{name}");
        }
        for name in ["report.pdf", "photo.jpg", "notes.txt", "exe", "archive.zip"] {
            assert!(!runs_code(name), "{name}");
        }
    }

    #[test]
    fn the_qube_command_has_no_shell_and_ends_with_the_file() {
        let (program, args) = command_line(&Target::Qube("work".into()), Path::new("/t/a b.pdf"));
        assert_eq!(program, "qvm-open-in-vm");
        assert_eq!(args, ["work", "/t/a b.pdf"]);
    }

    #[test]
    fn a_message_is_written_to_a_private_folder_under_a_safe_name() {
        let root = tempfile::tempdir().unwrap();
        let file = private_write(b"From: a@b\r\n\r\nhi", "../message-7.eml", root.path()).unwrap();
        assert!(file.starts_with(root.path()));
        assert_eq!(std::fs::read(&file).unwrap(), b"From: a@b\r\n\r\nhi");
        assert!(!file.to_string_lossy().contains(".."));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn the_copy_is_private_named_and_old_ones_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("cache-17");
        std::fs::write(&source, b"data").unwrap();
        let root = dir.path().join("tmp");
        std::fs::create_dir(&root).unwrap();
        let copy = private_copy(&source, "Report 2026.pdf", &root).unwrap();
        assert_eq!(copy.file_name().unwrap(), "Report 2026.pdf");
        assert_eq!(std::fs::read(&copy).unwrap(), b"data");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
            assert_eq!(mode & 0o177, 0, "not executable and not shared");
        }
        // Nothing is removed while it is fresh, and unrelated folders stay.
        std::fs::create_dir(root.join("other")).unwrap();
        purge_old(&root, std::time::SystemTime::now());
        assert!(copy.exists());
        purge_old(
            &root,
            std::time::SystemTime::now() + KEEP_FOR + std::time::Duration::from_secs(60),
        );
        assert!(!copy.exists());
        assert!(root.join("other").exists());
    }
}
