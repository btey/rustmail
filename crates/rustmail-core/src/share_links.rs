//! Large files shared as links (A8): the file goes to the person's own
//! Nextcloud or ownCloud server, over the WebDAV connection set up under Files,
//! and a public read-only link to it (the server's share API) goes into the
//! message instead of the file. The file and the link exist only on the server
//! the person chose; nothing is sent anywhere else.
//!
//! The server must be a Nextcloud or ownCloud one: its WebDAV address has the
//! form `https://host/remote.php/dav/files/<user>/`. Google Drive and OneDrive
//! are not offered.

use crate::Core;
use crate::error::{CoreError, Result};
use crate::files::{self, FileClient};
use std::path::PathBuf;

/// The folder the files are put in, below the connection's root.
const FOLDER: &str = "Rustmail shares";
/// Largest file shared this way.
pub const MAX_SHARE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// What the person chose for the links they make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareOptions {
    /// Days until the link stops working; 0 means it does not expire.
    pub expiry_days: u32,
    /// Protect the link with a password made for it.
    pub password: bool,
}

/// A link that was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedLink {
    pub name: String,
    pub size: u64,
    pub url: String,
    pub password: Option<String>,
    /// The last day the link works, `YYYY-MM-DD`.
    pub expires: Option<String>,
}

/// A file name that is safe to store and to show: no path, no control
/// characters or bidirectional marks, not hidden, at most 120 characters.
pub fn share_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = crate::mime::without_bidi_controls(base)
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_owned();
    let cleaned: String = cleaned.chars().take(120).collect();
    if cleaned.is_empty() {
        "file".into()
    } else {
        cleaned
    }
}

/// A random password of 14 letters and digits (no look-alike characters).
fn make_password() -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::rng();
    (0..14)
        .map(|_| char::from(CHARS[rng.random_range(0..CHARS.len())]))
        .collect()
}

impl Core {
    /// The mail account whose Files connection is a Nextcloud or ownCloud
    /// WebDAV one, with its settings; the first when there are several.
    async fn share_connection(&self) -> Result<(i64, files::ConnectionSettings)> {
        for config in self.list_account_configs().await? {
            let settings = self.file_connection_settings(config.id).await?;
            if settings.webdav && settings.endpoint.contains("/remote.php/dav/files/") {
                return Ok((config.id, settings));
            }
        }
        Err(CoreError::Other(
            "Connect a Nextcloud or ownCloud server under Files first (its address looks like https://host/remote.php/dav/files/<user>/).".into(),
        ))
    }

    /// Whether a Nextcloud or ownCloud connection is set up, so that the
    /// composer can offer to share a file as a link.
    pub async fn share_links_available(&self) -> bool {
        self.share_connection().await.is_ok()
    }

    /// Puts the file on the person's Nextcloud or ownCloud server and makes a
    /// public link to it.
    pub async fn share_large_file(
        &self,
        path: PathBuf,
        options: ShareOptions,
    ) -> Result<SharedLink> {
        let meta = tokio::fs::symlink_metadata(&path).await?;
        if !meta.is_file() {
            return Err(CoreError::Other("Choose a file, not a folder.".into()));
        }
        if meta.len() == 0 || meta.len() > MAX_SHARE_BYTES {
            return Err(CoreError::Other(
                "A file shared as a link must be between 1 byte and 2 GB.".into(),
            ));
        }
        let name = share_file_name(
            &path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        let (account, settings) = self.share_connection().await?;
        let FileClient::Dav(client) = self.connect_files(account, &settings).await? else {
            return Err(CoreError::Other("That connection is not WebDAV.".into()));
        };
        // The folder: made when it is not there.
        let folder_url = client.child_url(&client.root, FOLDER, true)?;
        if client.properties(&folder_url).await.is_err() {
            client
                .create_folder(&client.root, FOLDER)
                .await
                .map_err(|e| CoreError::Other(format!("Could not make the folder: {e}")))?;
        }
        // A random prefix keeps two files of the same name apart and makes the
        // address of the file itself hard to guess.
        let stored_name = {
            use rand::Rng;
            let prefix: u32 = rand::rng().random();
            format!("{prefix:08x}-{name}")
        };
        client
            .upload(&folder_url, &stored_name, &path, None)
            .await
            .map_err(|e| CoreError::Other(format!("Could not upload the file: {e}")))?;
        let node_url = client.child_url(&folder_url, &stored_name, false)?;
        let expires = (options.expiry_days > 0).then(|| {
            (chrono::Local::now().date_naive()
                + chrono::Duration::days(i64::from(options.expiry_days)))
            .format("%Y-%m-%d")
            .to_string()
        });
        let password = options.password.then(make_password);
        let url = client
            .public_link(&node_url, expires.as_deref(), password.as_deref())
            .await
            .map_err(|e| CoreError::Other(e.to_string()))?;
        Ok(SharedLink {
            name,
            size: meta.len(),
            url,
            password,
            expires,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The call runs on the runtime from the app, so its future must be `Send`.
    #[allow(dead_code)]
    fn the_share_future_is_send(core: &Core) {
        fn is_send<T: Send>(_: T) {}
        is_send(core.share_large_file(
            PathBuf::new(),
            ShareOptions {
                expiry_days: 0,
                password: false,
            },
        ));
    }

    #[test]
    fn a_shared_name_has_no_path_or_odd_characters() {
        assert_eq!(share_file_name("/home/me/report.pdf"), "report.pdf");
        assert_eq!(share_file_name("C:\\Users\\me\\a:b*c.txt"), "abc.txt");
        assert_eq!(share_file_name(".hidden"), "hidden");
        assert_eq!(share_file_name("a\nb\u{202e}c.txt"), "abc.txt");
        assert_eq!(share_file_name("///"), "file");
        assert_eq!(share_file_name(&"x".repeat(300)).len(), 120);
    }

    #[test]
    fn a_password_is_long_and_plain() {
        let one = make_password();
        assert_eq!(one.len(), 14);
        assert!(one.chars().all(|c| c.is_ascii_alphanumeric()));
        assert!(!one.contains(['l', 'I', 'O', '0', '1']));
        assert_ne!(one, make_password());
    }

    #[tokio::test]
    async fn a_file_is_put_on_the_server_and_a_link_comes_back() {
        use crate::accounts::secrets::{self, Slot};
        use crate::config::Paths;
        let answer = r#"{"ocs":{"meta":{"statuscode":200},"data":{"url":"https://cloud.example.org/s/abc"}}}"#;
        let (base, requests) = crate::files::protocol_tests::server(vec![
            (200, "DAV: 1\r\n".into(), String::new()),
            (404, String::new(), String::new()),
            (201, String::new(), String::new()),
            (201, String::new(), String::new()),
            (
                200,
                "Content-Type: application/json\r\n".into(),
                answer.into(),
            ),
        ])
        .await;
        let temp = tempfile::tempdir().unwrap();
        // A file store in the temporary folder: the test never touches the
        // computer's keyring (a build machine may have none).
        let store: secrets::CredentialStoreHandle = std::sync::Arc::new(
            secrets::DevelopmentFileCredentialStore::new(temp.path().join("credentials.json")),
        );
        let core = Core::start_mail_ui_with_credentials(
            Paths::for_tests(&temp.path().join("profile")),
            store,
        )
        .await
        .unwrap();
        core.db
            .write(|c| {
                crate::db::testutil::seed_account(c);
                Ok(())
            })
            .await
            .unwrap();
        secrets::store_async(core.credentials.clone(), 1, Slot::Password, "secret".into())
            .await
            .unwrap();
        // No Nextcloud connection yet.
        assert!(!core.share_links_available().await);
        core.save_file_connection_settings(
            1,
            files::ConnectionSettings {
                endpoint: format!("{base}/remote.php/dav/files/me/"),
                webdav: true,
            },
        )
        .await
        .unwrap();
        assert!(core.share_links_available().await);
        let file = temp.path().join("Big Report.pdf");
        std::fs::write(&file, b"%PDF-1.4 pretend").unwrap();
        let link = core
            .share_large_file(
                file,
                ShareOptions {
                    expiry_days: 7,
                    password: true,
                },
            )
            .await
            .unwrap();
        assert_eq!(link.url, "https://cloud.example.org/s/abc");
        assert_eq!(link.name, "Big Report.pdf");
        assert_eq!(link.size, 16);
        assert_eq!(link.password.as_ref().map(String::len), Some(14));
        assert!(link.expires.is_some());
        let requests = requests.await.unwrap();
        assert!(
            requests[2].starts_with("MKCOL /remote.php/dav/files/me/Rustmail%20shares/"),
            "{}",
            requests[2]
        );
        assert!(
            requests[3].starts_with("PUT /remote.php/dav/files/me/Rustmail%20shares/"),
            "{}",
            requests[3]
        );
        assert!(requests[3].contains("-Big%20Report.pdf"), "{}", requests[3]);
        assert!(requests[3].ends_with("%PDF-1.4 pretend"), "{}", requests[3]);
        let post = &requests[4];
        assert!(post.contains("path=%2FRustmail+shares%2F"), "{post}");
        assert!(
            post.contains(&format!("password={}", link.password.as_ref().unwrap())),
            "{post}"
        );
        // A folder or a missing file is refused before anything is sent.
        assert!(
            core.share_large_file(
                temp.path().to_path_buf(),
                ShareOptions {
                    expiry_days: 0,
                    password: false
                }
            )
            .await
            .is_err()
        );
    }
}
