use super::*;

const PASSPHRASE: &str = "correct horse battery";

fn profile() -> (tempfile::TempDir, Paths) {
    let root = tempfile::tempdir().unwrap();
    let paths = Paths::for_tests(&root.path().join("profile"));
    paths.ensure().unwrap();
    (root, paths)
}

fn unlock_and_activate(paths: &Paths) {
    let key = unlock(&paths.data_dir, PASSPHRASE).unwrap();
    activate(paths, key).unwrap();
}

#[test]
fn the_passphrase_unlocks_and_can_be_changed() {
    let (_root, paths) = profile();
    let dir = &paths.data_dir;
    assert_eq!(state(dir).unwrap(), None);
    assert!(request_enable(dir, "short").is_err());
    request_enable(dir, PASSPHRASE).unwrap();
    assert!(request_enable(dir, PASSPHRASE).is_err());
    assert!(unlock(dir, "wrong passphrase").is_err());
    let before = unlock(dir, PASSPHRASE).unwrap();
    change_passphrase(dir, PASSPHRASE, "another passphrase").unwrap();
    assert!(unlock(dir, PASSPHRASE).is_err());
    let after = unlock(dir, "another passphrase").unwrap();
    assert_eq!(before.bytes(), after.bytes());
}

#[test]
fn a_damaged_header_is_an_error_and_never_means_unencrypted() {
    let (_root, paths) = profile();
    std::fs::write(paths.data_dir.join(HEADER_FILE), b"{}").unwrap();
    assert!(state(&paths.data_dir).is_err());
    assert!(is_enabled(&paths.data_dir));
}

#[test]
fn sealed_files_round_trip_and_reject_changes() {
    let key = MasterKey::new(&[7; 32]);
    for length in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK] {
        let plain = vec![42u8; length];
        let sealed = seal_with(&key, &plain);
        assert!(sealed.len() <= sealed_limit(length));
        assert_eq!(open_with(&key, &sealed).unwrap(), plain);

        let mut changed = sealed.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert!(open_with(&key, &changed).is_err());
        assert!(open_with(&key, &sealed[..sealed.len() - 1]).is_err());
    }
    // Cutting at a chunk boundary is noticed too.
    let sealed = seal_with(&key, &vec![1u8; 2 * CHUNK]);
    assert!(open_with(&key, &sealed[..PREFIX_LEN + CHUNK + TAG]).is_err());
}

#[test]
fn an_existing_profile_is_encrypted_used_and_decrypted() {
    let (_root, paths) = profile();
    let mail = paths.mail_dir(1).join("1.eml");
    std::fs::create_dir_all(mail.parent().unwrap()).unwrap();
    std::fs::write(&mail, b"Subject: secret\r\n\r\nbody").unwrap();
    let db = crate::db::Db::open(&paths.db_file()).unwrap();
    drop(db);
    let plain = Connection::open(paths.db_file()).unwrap();
    plain
        .execute_batch(
            "INSERT INTO app_settings(key, value) VALUES ('probe', 'findme');
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    let version: i64 = plain
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    drop(plain);
    std::fs::create_dir_all(paths.cache_dir.join("attachments")).unwrap();
    let queued = paths.temp_dir().join("local-import").join("queued.eml");
    std::fs::create_dir_all(queued.parent().unwrap()).unwrap();
    std::fs::write(&queued, b"waiting").unwrap();

    request_enable(&paths.data_dir, PASSPHRASE).unwrap();
    unlock_and_activate(&paths);

    assert_eq!(state(&paths.data_dir).unwrap(), Some(State::Encrypted));
    assert!(!paths.cache_dir.join("attachments").exists());
    // Mail still queued for a local folder is not thrown away.
    assert!(queued.exists());
    assert!(is_sealed(&std::fs::read(&mail).unwrap()));
    assert_eq!(read(&mail).unwrap(), b"Subject: secret\r\n\r\nbody");
    assert!(!is_plain_database(&paths.db_file()).unwrap());
    let stored = std::fs::read(paths.db_file()).unwrap();
    assert!(!stored.windows(6).any(|window| window == b"findme"));

    // The app's own connections open the encrypted store and keep migrating.
    let db = crate::db::Db::open(&paths.db_file()).unwrap();
    drop(db);
    // Full-text search works on the encrypted store.
    let keyed = Connection::open(paths.db_file()).unwrap();
    let key = database_key(&paths.db_file()).unwrap();
    keyed
        .execute_batch(&format!("PRAGMA key = \"x'{}'\";", key.as_str()))
        .unwrap();
    keyed
        .execute_batch(
            "CREATE VIRTUAL TABLE probe_fts USING fts5(body);
             INSERT INTO probe_fts VALUES ('hidden words');",
        )
        .unwrap();
    let hits: i64 = keyed
        .query_row(
            "SELECT count(*) FROM probe_fts WHERE probe_fts MATCH 'hidden'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(hits, 1);
    drop(keyed);
    let fresh = paths.data_dir.join("rustmail-files.db");
    let conn = Connection::open(&fresh).unwrap();
    drop(conn);

    request_disable(&paths.data_dir, PASSPHRASE).unwrap();
    unlock_and_activate(&paths);

    assert_eq!(state(&paths.data_dir).unwrap(), None);
    assert_eq!(
        std::fs::read(&mail).unwrap(),
        b"Subject: secret\r\n\r\nbody"
    );
    let conn = Connection::open(paths.db_file()).unwrap();
    let value: String = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'probe'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "findme");
    let after: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(after, version);
}

#[tokio::test]
async fn app_file_helpers_seal_only_mail_of_an_unlocked_profile() {
    let (_root, paths) = profile();
    request_enable(&paths.data_dir, PASSPHRASE).unwrap();
    unlock_and_activate(&paths);
    let mail = paths.mail_dir(1).join("2.eml");
    let message = [b"Subject: a\r\n\r\n".as_slice(), &vec![b'x'; 2 * CHUNK]].concat();
    crate::file_io::write_atomic(&mail, &message, "test")
        .await
        .unwrap();
    assert!(is_sealed(&std::fs::read(&mail).unwrap()));
    assert_eq!(
        crate::file_io::read(&mail, message.len(), "test")
            .await
            .unwrap(),
        message
    );
    assert!(
        crate::file_io::read(&mail, message.len() - 1, "test")
            .await
            .is_err()
    );
    assert_eq!(
        crate::file_io::read_headers(&mail, 1024, "test")
            .await
            .unwrap(),
        b"Subject: a\r\n\r\n"
    );
    let other = paths.data_dir.join("renderer.json");
    write(&other, b"{}").unwrap();
    assert_eq!(std::fs::read(other).unwrap(), b"{}");
    forget(&paths.data_dir);
}

fn setting(paths: &Paths) -> String {
    let db = crate::db::Db::open(&paths.db_file()).unwrap();
    drop(db);
    let key = database_key(&paths.db_file());
    open_keyed(&paths.db_file(), key.as_ref().map(|k| k.as_str()))
        .unwrap()
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'probe'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

/// An encrypted profile with one setting and one message file.
fn encrypted_profile() -> (tempfile::TempDir, Paths, PathBuf) {
    let (root, paths) = profile();
    drop(crate::db::Db::open(&paths.db_file()).unwrap());
    Connection::open(paths.db_file())
        .unwrap()
        .execute_batch("INSERT INTO app_settings(key, value) VALUES ('probe', 'findme');")
        .unwrap();
    let mail = paths.mail_dir(1).join("1.eml");
    std::fs::create_dir_all(mail.parent().unwrap()).unwrap();
    std::fs::write(&mail, b"Subject: secret\r\n\r\nbody").unwrap();
    request_enable(&paths.data_dir, PASSPHRASE).unwrap();
    unlock_and_activate(&paths);
    (root, paths, mail)
}

#[test]
fn a_new_key_re_encrypts_everything_and_the_recovery_key_follows() {
    let (_root, paths, mail) = encrypted_profile();
    let dir = &paths.data_dir;
    // A database an earlier restore set aside is re-keyed with the rest.
    let parked = dir.join("before-restore-1").join("rustmail.db");
    std::fs::create_dir_all(parked.parent().unwrap()).unwrap();
    std::fs::copy(paths.db_file(), &parked).unwrap();
    let code = create_recovery_key(dir, PASSPHRASE).unwrap();
    assert!(has_recovery_key(dir));
    let old = unlock(dir, PASSPHRASE).unwrap();
    let old_file = std::fs::read(&mail).unwrap();

    request_rotate(dir, PASSPHRASE).unwrap();
    assert_eq!(state(dir).unwrap(), Some(State::Rotating));
    // One file already done, as after an interrupted run.
    let new = unlock(dir, PASSPHRASE).unwrap();
    assert_ne!(old.bytes(), new.bytes());
    activate(&paths, new).unwrap();

    assert_eq!(state(dir).unwrap(), Some(State::Encrypted));
    let new = unlock(dir, PASSPHRASE).unwrap();
    assert!(open_with(&old, &std::fs::read(&mail).unwrap()).is_err());
    assert_ne!(std::fs::read(&mail).unwrap(), old_file);
    assert_eq!(read(&mail).unwrap(), b"Subject: secret\r\n\r\nbody");
    assert_eq!(setting(&paths), "findme");
    let parked_key = database_key_hex(&new, "rustmail.db");
    open_keyed(&parked, Some(&parked_key))
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
        .unwrap();

    // Forgotten passphrase: the code from before the rotation still works.
    assert!(recover(dir, &code, "short").is_err());
    let recovered = recover(dir, &code, "another passphrase").unwrap();
    assert_eq!(recovered.bytes(), new.bytes());
    assert!(unlock(dir, PASSPHRASE).is_err());
    change_passphrase(dir, "another passphrase", PASSPHRASE).unwrap();
    assert!(has_recovery_key(dir));
    remove_recovery_key(dir, PASSPHRASE).unwrap();
    assert!(recover(dir, &code, "another passphrase").is_err());
    forget(dir);
}

#[test]
fn an_export_opens_with_the_passphrase_or_recovery_key_of_its_day() {
    let (_root, paths, _mail) = encrypted_profile();
    let dir = &paths.data_dir;
    let code = create_recovery_key(dir, PASSPHRASE).unwrap();
    let sealed = seal_export(dir, b"account settings").unwrap();
    assert!(is_sealed_export(&sealed));
    assert!(!is_sealed_export(
        b"{\"format\":\"rustmail-account-backup\"}"
    ));
    assert!(!sealed.windows(16).any(|w| w == b"account settings"));
    change_passphrase(dir, PASSPHRASE, "another passphrase").unwrap();
    for secret in [PASSPHRASE, code.as_str()] {
        assert_eq!(open_export(&sealed, secret).unwrap(), b"account settings");
    }
    assert!(open_export(&sealed, "another passphrase").is_err());
    forget(dir);
}

#[test]
fn only_our_own_leftovers_are_swept() {
    let (_root, paths) = profile();
    let dir = &paths.data_dir;
    let mail = paths.mail_dir(1);
    std::fs::create_dir_all(&mail).unwrap();
    std::fs::create_dir_all(paths.temp_dir().join("local-import")).unwrap();
    let gone = [
        mail.join(".1.eml.0123456789abcdef.partial"),
        dir.join("vault.0123456789abcdef.partial"),
        dir.join("rustmail.db.converting"),
        paths.temp_dir().join("export.json"),
    ];
    let kept = [
        mail.join("report.partial"),
        mail.join("1.eml"),
        dir.join("notes.converting"),
        paths.temp_dir().join("local-import").join("queued.eml"),
    ];
    for path in gone.iter().chain(&kept) {
        std::fs::write(path, b"x").unwrap();
    }
    sweep_leftovers(&paths);
    assert!(gone.iter().all(|path| !path.exists()));
    assert!(kept.iter().all(|path| path.exists()));
}
