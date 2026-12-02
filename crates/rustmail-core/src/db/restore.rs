//! Restoring a verified database snapshot (see `snapshot.rs`).
//!
//! The live databases are open for the whole life of the process, so a
//! restore is **staged** and applied by the next start, before any database
//! is opened:
//!
//! 1. `inspect` checks a snapshot folder without changing anything (manifest,
//!    schema versions, integrity, no links).
//! 2. `stage` repeats the check, copies the three stores into
//!    `<data>/pending-restore` (renamed into place only once complete) and
//!    checks the copies again.
//! 3. `apply_pending`, called at the start of `Core` startup, moves the
//!    current databases (and their `-wal`/`-shm` files) into
//!    `<data>/before-restore-<time>` and moves the staged ones in. Any failure
//!    puts the old files back. The old data is never deleted.
//!
//! Only the databases are restored. Raw message files (`mail/`), attachment
//! caches, drafts' staged files and the credentials in the system keyring are
//! not part of a snapshot.

use super::snapshot::{
    CALENDAR_FILE, DatabaseSnapshotManifest, FILES_FILE, MAIL_FILE, MANIFEST_FILE, SNAPSHOT_FORMAT,
    SNAPSHOT_VERSION, verify_store,
};
use super::{calendar_migrations, files_migrations, migrations};
use crate::config::Paths;
use crate::error::{CoreError, Result};
use rusqlite::{Connection, OpenFlags};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};

const PENDING_DIR: &str = "pending-restore";
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;

fn error(message: impl Into<String>) -> CoreError {
    CoreError::Other(message.into())
}

/// What a snapshot folder holds, for the confirmation shown to the user.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotSummary {
    pub created_at: String,
    pub core_version: String,
    /// Accounts in the snapshot's mail database.
    pub accounts: i64,
    /// The snapshot has the files database (older snapshots do not).
    pub has_files: bool,
}

/// What the start of the core did about a staged restore.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RestoreOutcome {
    /// The databases were replaced; the old ones are in `backup_dir`.
    Applied {
        created_at: String,
        backup_dir: PathBuf,
    },
    /// The staged restore failed its checks or could not be applied; the
    /// current data was left (or put back) as it was.
    Rejected { reason: String },
}

fn pending_dir(paths: &Paths) -> PathBuf {
    paths.data_dir.join(PENDING_DIR)
}

fn real_directory(path: &Path, what: &str) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| error(format!("{what} {} cannot be read: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(error(format!(
            "{what} {} is not a plain folder (links are not followed)",
            path.display()
        )));
    }
    Ok(())
}

fn regular_file(path: &Path, what: &str) -> Result<u64> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| error(format!("{what} {} cannot be read: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(error(format!(
            "{what} {} is not a plain file (links are not followed)",
            path.display()
        )));
    }
    Ok(meta.len())
}

fn read_manifest(dir: &Path) -> Result<DatabaseSnapshotManifest> {
    let path = dir.join(MANIFEST_FILE);
    let size = regular_file(&path, "the snapshot manifest")?;
    if size > MAX_MANIFEST_BYTES {
        return Err(error("the snapshot manifest is unreasonably large"));
    }
    let manifest: DatabaseSnapshotManifest = serde_json::from_slice(&std::fs::read(&path)?)
        .map_err(|e| error(format!("the snapshot manifest is not valid: {e}")))?;
    if manifest.format != SNAPSHOT_FORMAT {
        return Err(error("this folder is not a Rustmail database snapshot"));
    }
    if manifest.version > SNAPSHOT_VERSION {
        return Err(error(
            "this snapshot was made by a newer Rustmail; update Rustmail to restore it",
        ));
    }
    if manifest.version == 0 {
        return Err(error("this snapshot has an unknown version"));
    }
    Ok(manifest)
}

fn check_store(
    dir: &Path,
    file: &str,
    expected: &super::snapshot::DatabaseSnapshotStore,
    latest: i64,
    name: &str,
) -> Result<()> {
    if expected.file != file {
        return Err(error(format!(
            "the {name} database is listed under an unexpected name"
        )));
    }
    let path = dir.join(file);
    regular_file(&path, &format!("the {name} database"))?;
    if expected.schema_version > latest {
        return Err(error(format!(
            "the {name} database in this snapshot is from a newer Rustmail (schema {} > {latest}); update Rustmail to restore it",
            expected.schema_version
        )));
    }
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| error(format!("the {name} database cannot be opened: {e}")))?;
    let found: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if found > latest {
        return Err(error(format!(
            "the {name} database in this snapshot is from a newer Rustmail (schema {found} > {latest}); update Rustmail to restore it"
        )));
    }
    drop(conn);
    verify_store(&path, expected, name)
}

/// Check a snapshot folder without changing anything.
pub fn inspect(dir: &Path) -> Result<SnapshotSummary> {
    real_directory(dir, "the snapshot")?;
    let manifest = read_manifest(dir)?;
    check_store(
        dir,
        MAIL_FILE,
        &manifest.mail,
        migrations::LATEST_VERSION,
        "mail",
    )?;
    check_store(
        dir,
        CALENDAR_FILE,
        &manifest.calendar,
        calendar_migrations::LATEST_VERSION,
        "calendar",
    )?;
    if let Some(files) = &manifest.files {
        check_store(
            dir,
            FILES_FILE,
            files,
            files_migrations::LATEST_VERSION,
            "files",
        )?;
    }
    let conn = Connection::open_with_flags(dir.join(MAIL_FILE), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let accounts: i64 = conn
        .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
        .map_err(|e| error(format!("the mail database is not a Rustmail database: {e}")))?;
    Ok(SnapshotSummary {
        created_at: manifest.created_at,
        core_version: manifest.core_version,
        accounts,
        has_files: manifest.files.is_some(),
    })
}

fn copy_new(from: &Path, to: &Path) -> Result<()> {
    let mut source = std::fs::File::open(from)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut target = options.open(to)?;
    std::io::copy(&mut source, &mut target)?;
    target.flush()?;
    target.sync_all()?;
    Ok(())
}

/// Copy a snapshot into the data folder for the next start. Nothing live is
/// touched. A snapshot taken from inside the application folders is refused.
pub fn stage(paths: &Paths, snapshot: &Path) -> Result<SnapshotSummary> {
    let summary = inspect(snapshot)?;
    let canonical = std::fs::canonicalize(snapshot)?;
    for root in [&paths.data_dir, &paths.cache_dir] {
        if let Ok(root) = std::fs::canonicalize(root)
            && canonical.starts_with(&root)
        {
            return Err(error(
                "choose a snapshot outside Rustmail's own data and cache folders",
            ));
        }
    }
    std::fs::create_dir_all(&paths.data_dir)?;
    let pending = pending_dir(paths);
    let partial = paths
        .data_dir
        .join(format!("{PENDING_DIR}.partial-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&partial);
    std::fs::create_dir(&partial)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o700))?;
    }
    let result = (|| -> Result<()> {
        let manifest = read_manifest(snapshot)?;
        let mut names = vec![MAIL_FILE, CALENDAR_FILE];
        if manifest.files.is_some() {
            names.push(FILES_FILE);
        }
        for name in names {
            copy_new(&snapshot.join(name), &partial.join(name))?;
        }
        copy_new(&snapshot.join(MANIFEST_FILE), &partial.join(MANIFEST_FILE))?;
        // The copies must be as good as the originals before they replace anything.
        inspect(&partial)?;
        if pending.exists() {
            std::fs::remove_dir_all(&pending)?;
        }
        std::fs::rename(&partial, &pending)?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&partial);
        return Err(e);
    }
    Ok(summary)
}

/// Creation time of the staged restore, if one is waiting.
pub fn pending(paths: &Paths) -> Option<String> {
    let dir = pending_dir(paths);
    real_directory(&dir, "the staged restore").ok()?;
    read_manifest(&dir).ok().map(|m| m.created_at)
}

/// Drop a staged restore before the next start.
pub fn cancel(paths: &Paths) -> Result<()> {
    let dir = pending_dir(paths);
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            std::fs::remove_dir_all(&dir)?
        }
        Ok(_) => std::fs::remove_file(&dir)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn live_files(paths: &Paths) -> Vec<(PathBuf, &'static str)> {
    let mut files = Vec::new();
    for (path, name) in [
        (paths.db_file(), MAIL_FILE),
        (paths.calendar_db_file(), CALENDAR_FILE),
        (paths.files_db_file(), FILES_FILE),
    ] {
        files.push((path, name));
    }
    files
}

fn sidecars(path: &Path) -> [PathBuf; 3] {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let mut shm = path.as_os_str().to_owned();
    shm.push("-shm");
    [path.to_path_buf(), wal.into(), shm.into()]
}

fn unique_dir(parent: &Path, stem: &str) -> Result<PathBuf> {
    let time = chrono::Local::now().format("%Y%m%d-%H%M%S");
    for n in 0..100 {
        let name = if n == 0 {
            format!("{stem}-{time}")
        } else {
            format!("{stem}-{time}-{n}")
        };
        let dir = parent.join(name);
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(error("could not find a free folder name for the old data"))
}

fn put_back(moved: &[(PathBuf, PathBuf)], placed: &[PathBuf]) {
    for path in placed {
        let _ = std::fs::remove_file(path);
    }
    for (original, parked) in moved.iter().rev() {
        let _ = std::fs::rename(parked, original);
    }
}

fn apply_staged(paths: &Paths, pending: &Path) -> Result<(PathBuf, String)> {
    let summary = inspect(pending)?;
    let backup = unique_dir(&paths.data_dir, "before-restore")?;
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut placed: Vec<PathBuf> = Vec::new();
    let result = (|| -> Result<()> {
        for (live, _) in live_files(paths) {
            for file in sidecars(&live) {
                if std::fs::symlink_metadata(&file).is_err() {
                    continue;
                }
                let name = file
                    .file_name()
                    .ok_or_else(|| error("a database file has no name"))?;
                let parked = backup.join(name);
                std::fs::rename(&file, &parked)?;
                moved.push((file, parked));
            }
        }
        for (live, name) in live_files(paths) {
            let staged = pending.join(name);
            if std::fs::symlink_metadata(&staged).is_ok() {
                std::fs::rename(&staged, &live)?;
                placed.push(live);
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        put_back(&moved, &placed);
        let _ = std::fs::remove_dir(&backup);
        return Err(e);
    }
    let _ = std::fs::remove_dir_all(pending);
    // The warm-start projection of the last mailbox page belongs to the old data.
    let _ = std::fs::remove_file(paths.warm_start_file());
    Ok((backup, summary.created_at))
}

/// Apply a staged restore. Call before any database is opened. `Ok(None)`
/// when nothing is staged.
pub fn apply_pending(paths: &Paths) -> Result<Option<RestoreOutcome>> {
    let pending = pending_dir(paths);
    match std::fs::symlink_metadata(&pending) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    match apply_staged(paths, &pending) {
        Ok((backup_dir, created_at)) => Ok(Some(RestoreOutcome::Applied {
            created_at,
            backup_dir,
        })),
        Err(e) => {
            // A staged restore that cannot be used must not be retried at every start.
            let time = chrono::Local::now().format("%Y%m%d-%H%M%S");
            let rejected = paths.data_dir.join(format!("restore-rejected-{time}"));
            if std::fs::rename(&pending, &rejected).is_err() {
                let _ = cancel(paths);
            }
            Ok(Some(RestoreOutcome::Rejected {
                reason: e.to_string(),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    async fn live_core_files(root: &Path, email: &str) -> Paths {
        let paths = Paths::for_tests(root);
        paths.ensure().unwrap();
        let mail = Db::open(&paths.db_file()).unwrap();
        let email = email.to_owned();
        mail.write(move |conn| {
            conn.execute(
                "INSERT INTO accounts (
                   id, email, provider, auth_kind, username, imap_host, imap_port,
                   smtp_host, smtp_port, created_at
                 ) VALUES (1, ?1, 'imap', 'password', 'u',
                           'imap.example.test', 993, 'smtp.example.test', 465, 0)",
                [&email],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        paths
    }

    async fn snapshot_of(paths: &Paths, destination: &Path) {
        let mail = Db::open(&paths.db_file()).unwrap();
        let calendar = Db::open_calendar(&paths.calendar_db_file()).unwrap();
        let files = Db::open_files(&paths.files_db_file()).unwrap();
        crate::db::snapshot::create(&mail, &calendar, &files, None, destination)
            .await
            .unwrap();
    }

    fn account_email(path: &Path) -> String {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        conn.query_row("SELECT email FROM accounts WHERE id = 1", [], |r| r.get(0))
            .unwrap()
    }

    #[tokio::test]
    async fn a_staged_snapshot_replaces_the_databases_at_the_next_start_and_keeps_the_old_ones() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = live_core_files(source_dir.path(), "from-snapshot@example.test").await;
        let out = tempfile::tempdir().unwrap();
        let snapshot = out.path().join("snap");
        snapshot_of(&source, &snapshot).await;

        let live_dir = tempfile::tempdir().unwrap();
        let live = live_core_files(live_dir.path(), "current@example.test").await;

        let summary = inspect(&snapshot).unwrap();
        assert_eq!(summary.accounts, 1);
        let staged = stage(&live, &snapshot).unwrap();
        assert_eq!(staged, summary);
        assert!(pending(&live).is_some());
        // Staging changed nothing that is live.
        assert_eq!(account_email(&live.db_file()), "current@example.test");

        let outcome = apply_pending(&live).unwrap().unwrap();
        let RestoreOutcome::Applied { backup_dir, .. } = outcome else {
            panic!("expected the restore to be applied");
        };
        assert_eq!(account_email(&live.db_file()), "from-snapshot@example.test");
        assert_eq!(
            account_email(&backup_dir.join(live.db_file().file_name().unwrap())),
            "current@example.test"
        );
        assert!(pending(&live).is_none());
        assert!(!pending_dir(&live).exists());
        // Nothing is staged any more, so the next start does nothing.
        assert_eq!(apply_pending(&live).unwrap(), None);
    }

    #[tokio::test]
    async fn a_snapshot_from_a_newer_schema_is_refused() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = live_core_files(source_dir.path(), "a@example.test").await;
        let out = tempfile::tempdir().unwrap();
        let snapshot = out.path().join("snap");
        snapshot_of(&source, &snapshot).await;
        {
            let conn = Connection::open(snapshot.join(MAIL_FILE)).unwrap();
            conn.pragma_update(None, "user_version", migrations::LATEST_VERSION + 1)
                .unwrap();
        }
        let manifest_path = snapshot.join(MANIFEST_FILE);
        let mut manifest: DatabaseSnapshotManifest =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        manifest.mail.schema_version = migrations::LATEST_VERSION + 1;
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let message = inspect(&snapshot).unwrap_err().to_string();
        assert!(message.contains("newer Rustmail"), "{message}");

        // A manifest of a newer snapshot format is refused too.
        manifest.version = SNAPSHOT_VERSION + 1;
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(
            inspect(&snapshot)
                .unwrap_err()
                .to_string()
                .contains("newer Rustmail")
        );
    }

    #[tokio::test]
    async fn a_damaged_or_foreign_folder_is_refused_and_nothing_is_staged() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = live_core_files(source_dir.path(), "a@example.test").await;
        let out = tempfile::tempdir().unwrap();
        let snapshot = out.path().join("snap");
        snapshot_of(&source, &snapshot).await;
        let live_dir = tempfile::tempdir().unwrap();
        let live = live_core_files(live_dir.path(), "current@example.test").await;

        // Not a snapshot at all.
        let empty = out.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(stage(&live, &empty).is_err());

        // A changed database no longer matches the manifest.
        let bytes = std::fs::read(snapshot.join(MAIL_FILE)).unwrap();
        std::fs::write(snapshot.join(MAIL_FILE), &bytes[..bytes.len() / 2]).unwrap();
        assert!(stage(&live, &snapshot).is_err());
        assert!(pending(&live).is_none());
        assert!(!pending_dir(&live).exists());
        assert_eq!(account_email(&live.db_file()), "current@example.test");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_inside_a_snapshot_are_not_followed() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = live_core_files(source_dir.path(), "a@example.test").await;
        let out = tempfile::tempdir().unwrap();
        let snapshot = out.path().join("snap");
        snapshot_of(&source, &snapshot).await;
        let real = out.path().join("elsewhere.db");
        std::fs::rename(snapshot.join(CALENDAR_FILE), &real).unwrap();
        std::os::unix::fs::symlink(&real, snapshot.join(CALENDAR_FILE)).unwrap();
        let message = inspect(&snapshot).unwrap_err().to_string();
        assert!(message.contains("links are not followed"), "{message}");
    }

    #[tokio::test]
    async fn a_snapshot_inside_the_application_folders_is_refused_and_cancel_drops_a_staged_one() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = live_core_files(source_dir.path(), "a@example.test").await;
        let out = tempfile::tempdir().unwrap();
        let snapshot = out.path().join("snap");
        snapshot_of(&source, &snapshot).await;
        let live_dir = tempfile::tempdir().unwrap();
        let live = live_core_files(live_dir.path(), "current@example.test").await;

        let inside = live.data_dir.join("snap");
        std::fs::create_dir(&inside).unwrap();
        for entry in std::fs::read_dir(&snapshot).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                std::fs::copy(entry.path(), inside.join(entry.file_name())).unwrap();
            }
        }
        assert!(
            stage(&live, &inside)
                .unwrap_err()
                .to_string()
                .contains("outside")
        );

        stage(&live, &snapshot).unwrap();
        assert!(pending(&live).is_some());
        cancel(&live).unwrap();
        assert!(pending(&live).is_none());
        assert_eq!(apply_pending(&live).unwrap(), None);
    }

    #[tokio::test]
    async fn a_staged_restore_that_fails_its_checks_is_set_aside_and_the_data_is_untouched() {
        let live_dir = tempfile::tempdir().unwrap();
        let live = live_core_files(live_dir.path(), "current@example.test").await;
        std::fs::create_dir(pending_dir(&live)).unwrap();
        std::fs::write(pending_dir(&live).join(MANIFEST_FILE), b"{}").unwrap();
        let outcome = apply_pending(&live).unwrap().unwrap();
        assert!(matches!(outcome, RestoreOutcome::Rejected { .. }));
        assert_eq!(account_email(&live.db_file()), "current@example.test");
        // It is not retried at the next start.
        assert!(!pending_dir(&live).exists());
        assert_eq!(apply_pending(&live).unwrap(), None);
    }
}
