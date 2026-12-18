use rustmail_core::accounts::secrets::{CredentialStore, Slot};
use rustmail_core::config::Paths;
use rustmail_core::error::{CoreError, Result};
use rustmail_core::{Core, network_proxy};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Memory(Mutex<HashMap<(i64, &'static str), String>>);

impl CredentialStore for Memory {
    fn store(&self, a: i64, s: Slot, secret: &str) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .insert((a, s.as_str()), secret.into());
        Ok(())
    }
    fn load(&self, a: i64, s: Slot) -> Result<String> {
        self.0
            .lock()
            .unwrap()
            .get(&(a, s.as_str()))
            .cloned()
            .ok_or_else(|| CoreError::Auth("no stored credential".into()))
    }
    fn delete(&self, a: i64, s: Slot) -> Result<()> {
        self.0.lock().unwrap().remove(&(a, s.as_str()));
        Ok(())
    }
    fn delete_all(&self, a: i64) -> Result<()> {
        self.0.lock().unwrap().retain(|(id, _), _| *id != a);
        Ok(())
    }
}

#[tokio::test]
async fn the_proxy_login_is_kept_apart_applied_kept_on_empty_and_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(Memory::default());
    let core = Core::start_mail_ui_with_credentials(Paths::for_tests(tmp.path()), store.clone())
        .await
        .unwrap();
    core.set_network_proxy("http://proxy.example:3128")
        .await
        .unwrap();
    assert_eq!(
        network_proxy::url().as_deref(),
        Some("http://proxy.example:3128")
    );

    // A login: the name is in the settings, the password only in the store.
    let settings = core
        .set_network_proxy_login(" ann ", Some("p@ss".into()))
        .await
        .unwrap();
    assert_eq!(settings.network_proxy_username, "ann");
    assert_eq!(
        settings.network_proxy, "http://proxy.example:3128",
        "no login in the setting"
    );
    assert_eq!(store.load(0, Slot::ProxyPassword).unwrap(), "p@ss");
    let url = url::Url::parse(&network_proxy::url().unwrap()).unwrap();
    assert_eq!(url.username(), "ann");
    assert!(url.password().is_some());

    // No new password keeps the saved one.
    core.set_network_proxy_login("ann", None).await.unwrap();
    assert_eq!(store.load(0, Slot::ProxyPassword).unwrap(), "p@ss");

    // Bad names are refused and change nothing.
    assert!(
        core.set_network_proxy_login("a:b", Some("x".into()))
            .await
            .is_err()
    );
    assert_eq!(store.load(0, Slot::ProxyPassword).unwrap(), "p@ss");

    // An empty name removes the login and its password.
    let settings = core.set_network_proxy_login("", None).await.unwrap();
    assert_eq!(settings.network_proxy_username, "");
    assert!(store.load(0, Slot::ProxyPassword).is_err());
    assert_eq!(
        network_proxy::url().as_deref(),
        Some("http://proxy.example:3128")
    );
    core.set_network_proxy("").await.unwrap();
}
