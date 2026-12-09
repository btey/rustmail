//! The saved configuration of an Exchange ActiveSync account (public data
//! only: the password lives in the credential store, the proxy and the
//! certificate options are the account's normal connection settings).

use crate::error::{CoreError, Result};
use serde::{Deserialize, Serialize};

/// The path every ActiveSync server answers on.
pub const ENDPOINT_PATH: &str = "/Microsoft-Server-ActiveSync";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ActiveSyncSettings {
    /// Marks the account as an ActiveSync account.
    pub enabled: bool,
    /// The service address, saved in the form [`normalize_server`] returns
    /// (`https://host[:port]/Microsoft-Server-ActiveSync`).
    pub server: String,
    /// Windows domain for servers that want `DOMAIN\user`; empty for none.
    pub domain: String,
    /// Protocol version in use ("14.1", "16.1", ...); empty until the first
    /// successful connection.
    pub protocol_version: String,
    /// How many days of past events the calendar keeps; 0 means 90.
    pub calendar_past_days: u32,
    /// How many days ahead the calendar keeps; 0 means 400.
    pub calendar_future_days: u32,
    /// "Work offline" for this account: no request is made, changes wait in
    /// the queue and are sent when the switch is turned off.
    pub work_offline: bool,
}

impl ActiveSyncSettings {
    /// Whether the account must stay off the network: its own switch or the
    /// global "Work offline" switch of the Settings dialog.
    pub fn is_work_offline(&self) -> bool {
        self.work_offline || crate::exchange::global_work_offline()
    }

    /// How far back and ahead the calendar is kept, in milliseconds.
    pub fn calendar_window_ms(&self) -> (i64, i64) {
        const DAY: i64 = 86_400_000;
        let days = |set: u32, default: i64| {
            if set == 0 {
                default
            } else {
                i64::from(set.min(3650))
            }
        };
        (
            days(self.calendar_past_days, 90) * DAY,
            days(self.calendar_future_days, 400) * DAY,
        )
    }

    /// Check what the form handed over.
    pub fn validate(&self) -> Result<()> {
        normalize_server(&self.server)?;
        if self.domain.chars().any(|c| c.is_control() || c == '\\') {
            return Err(CoreError::Other(
                "The domain must not contain a backslash or control characters.".into(),
            ));
        }
        if self.domain.len() > 255 {
            return Err(CoreError::Other("The domain is too long.".into()));
        }
        Ok(())
    }

    /// The service address as a URL.
    pub fn endpoint(&self) -> Result<url::Url> {
        normalize_server(&self.server)
    }

    /// The name sent with the password: `DOMAIN\user` when a domain is set and
    /// the user name does not already carry one.
    pub fn login_name(&self, username: &str) -> String {
        let username = username.trim();
        let domain = self.domain.trim();
        if domain.is_empty() || username.contains('\\') || username.contains('@') {
            username.to_owned()
        } else {
            format!("{domain}\\{username}")
        }
    }
}

/// Is `url` on this computer (`localhost`, `127.0.0.0/8`, `::1`)? Only such
/// an address may be reached without TLS, which is what the tests use.
pub fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// Turn what the user typed into the service URL: a host name, `host:port` or
/// a full address. The scheme defaults to https; a plain `http` address is
/// refused unless it is on this computer, because the password travels in a
/// header. Credentials in the address, a query and a fragment are refused.
pub fn normalize_server(input: &str) -> Result<url::Url> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Other("Enter the server address.".into()));
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let mut url = url::Url::parse(&with_scheme)
        .map_err(|_| CoreError::Other("The server address is not valid.".into()))?;
    if url.host_str().is_none_or(str::is_empty) {
        return Err(CoreError::Other("The server address has no host.".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CoreError::Other(
            "Do not put a user name or password in the server address.".into(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(CoreError::Other(
            "The server address must not have a query or a fragment.".into(),
        ));
    }
    match url.scheme() {
        "https" => {}
        "http" if is_loopback(&url) => {}
        "http" => {
            return Err(CoreError::Tls(
                "The server address must use https; the password is sent to it.".into(),
            ));
        }
        _ => {
            return Err(CoreError::Other(
                "The server address must start with https://.".into(),
            ));
        }
    }
    if url.path().is_empty() || url.path() == "/" {
        url.set_path(ENDPOINT_PATH);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_host_becomes_the_service_address() {
        assert_eq!(
            normalize_server("mail.example.com").unwrap().as_str(),
            "https://mail.example.com/Microsoft-Server-ActiveSync"
        );
        assert_eq!(
            normalize_server(" https://mail.example.com:8443/ ")
                .unwrap()
                .as_str(),
            "https://mail.example.com:8443/Microsoft-Server-ActiveSync"
        );
        assert_eq!(
            normalize_server("https://eas.example.com/custom/path")
                .unwrap()
                .path(),
            "/custom/path"
        );
    }

    #[test]
    fn unsafe_or_odd_addresses_are_refused() {
        for bad in [
            "",
            "   ",
            "http://mail.example.com",
            "ftp://mail.example.com",
            "https://user:pw@mail.example.com",
            "https://mail.example.com/?a=b",
            "https://mail.example.com/#x",
            "https://",
        ] {
            assert!(normalize_server(bad).is_err(), "{bad:?}");
        }
        // Plain http is for this computer only.
        assert!(normalize_server("http://127.0.0.1:8080").is_ok());
        assert!(normalize_server("http://localhost").is_ok());
        assert!(normalize_server("http://[::1]:9").is_ok());
        assert!(normalize_server("http://127.0.0.1.example.com").is_err());
    }

    #[test]
    fn the_login_name_carries_the_domain_only_when_it_is_needed() {
        let settings = ActiveSyncSettings {
            domain: "CORP".into(),
            ..Default::default()
        };
        assert_eq!(settings.login_name("ann"), "CORP\\ann");
        assert_eq!(settings.login_name("OTHER\\ann"), "OTHER\\ann");
        assert_eq!(settings.login_name("ann@corp.example"), "ann@corp.example");
        assert_eq!(ActiveSyncSettings::default().login_name(" ann "), "ann");
    }

    #[test]
    fn the_calendar_window_defaults_and_is_bounded() {
        const DAY: i64 = 86_400_000;
        let mut settings = ActiveSyncSettings::default();
        assert_eq!(settings.calendar_window_ms(), (90 * DAY, 400 * DAY));
        settings.calendar_past_days = 30;
        settings.calendar_future_days = 99_999;
        assert_eq!(settings.calendar_window_ms(), (30 * DAY, 3650 * DAY));
    }

    #[test]
    fn settings_validate_the_domain_and_survive_a_json_round_trip() {
        let mut settings = ActiveSyncSettings {
            enabled: true,
            server: "https://mail.example.com/Microsoft-Server-ActiveSync".into(),
            domain: "CORP".into(),
            protocol_version: "14.1".into(),
            ..Default::default()
        };
        settings.validate().unwrap();
        let json = serde_json::to_string(&settings).unwrap();
        assert_eq!(
            serde_json::from_str::<ActiveSyncSettings>(&json).unwrap(),
            settings
        );
        settings.domain = "CO\\RP".into();
        assert!(settings.validate().is_err());
        // Missing fields fall back to defaults (an account saved before a
        // field existed).
        let old: ActiveSyncSettings = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert!(old.enabled && old.server.is_empty());
    }
}
