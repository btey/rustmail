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
        let target =
            Target::from_settings(settings.attachment_open_mode, &settings.attachment_open_qube)?;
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
            });
        });
    });
    let (state, runtime) = (Rc::clone(state), Rc::clone(runtime));
    ui.on_save(move |mode, qube| {
        let Some(core) = state.borrow().core.clone() else {
            return;
        };
        let mode = u8::try_from(mode).unwrap_or(0).min(1);
        let qube = qube.trim().to_owned();
        runtime.spawn(async move {
            let _ = core.set_attachment_open(mode, qube).await;
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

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
