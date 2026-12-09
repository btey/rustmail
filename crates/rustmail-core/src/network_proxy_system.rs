//! The proxy the computer names, for the profile proxy setting `system`:
//! the environment (`HTTPS_PROXY`, `ALL_PROXY`, `HTTP_PROXY`, `NO_PROXY`), and
//! when it names none, the desktop's own setting: macOS (`scutil --proxy`),
//! Windows (the Internet Settings registry key, read with `reg query`), GNOME
//! (`gsettings`) and KDE (`kioslaverc`).
//!
//! Each reader has a pure parser, so what it understands is tested without
//! the system. A proxy that needs a login, or that is set by an automatic
//! configuration script (PAC) or discovery, is not used: the script would have
//! to be run, and a login would have to be kept.

use std::time::Duration;

/// What the computer says: the proxy to use, if any, and the hosts to reach
/// directly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    pub url: Option<String>,
    pub no_proxy: Vec<String>,
}

/// A proxy address from a host and port, or `None` when it is not one this
/// program can use (a login, a bad host).
fn proxy_address(scheme: &str, host: &str, port: &str) -> Option<String> {
    let host = host.trim().trim_matches(['\'', '"']);
    let port = port.trim().trim_matches(['\'', '"']);
    if host.is_empty() || port.parse::<u16>().ok().filter(|p| *p > 0).is_none() {
        return None;
    }
    let address = if host.contains(':') && !host.starts_with('[') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    };
    super::network_proxy::validate(&address)
        .ok()
        .filter(|url| !url.is_empty())
}

/// `NO_PROXY` and `no_proxy`, split into entries.
pub fn environment_no_proxy(get: impl Fn(&str) -> Option<String>) -> Vec<String> {
    ["NO_PROXY", "no_proxy"]
        .into_iter()
        .filter_map(get)
        .flat_map(|value| split_entries(&value))
        .collect()
}

fn split_entries(value: &str) -> Vec<String> {
    value
        .split([',', ';', ' '])
        .map(|entry| entry.trim().trim_matches(['\'', '"']).to_owned())
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// The entries as the list the HTTP client reads. `*` alone means "everything
/// direct" and is left in; `*.example.com` becomes `.example.com`; the
/// Windows `<local>` (names without a dot) cannot be said and is dropped.
pub fn no_proxy_list(entries: &[String]) -> String {
    entries
        .iter()
        .filter_map(|entry| {
            let entry = entry.trim();
            if entry.is_empty() || entry.eq_ignore_ascii_case("<local>") {
                None
            } else if let Some(rest) = entry.strip_prefix("*.") {
                Some(format!(".{rest}"))
            } else {
                Some(entry.to_owned())
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Whether the list says "no proxy for anything".
pub fn no_proxy_means_all(entries: &[String]) -> bool {
    entries.iter().any(|entry| entry.trim() == "*")
}

// ---- macOS: `scutil --proxy` -----------------------------------------------

pub fn parse_scutil(text: &str) -> Found {
    let mut values = std::collections::HashMap::new();
    let mut exceptions = Vec::new();
    let mut in_exceptions = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("ExceptionsList") {
            in_exceptions = true;
            continue;
        }
        if in_exceptions {
            if line.starts_with('}') {
                in_exceptions = false;
            } else if let Some((_, value)) = line.split_once(" : ") {
                exceptions.push(value.trim().to_owned());
            }
            continue;
        }
        if let Some((key, value)) = line.split_once(" : ") {
            values.insert(key.trim().to_owned(), value.trim().to_owned());
        }
    }
    let on = |key: &str| values.get(key).is_some_and(|v| v == "1");
    let get = |key: &str| values.get(key).map(String::as_str).unwrap_or("");
    let url = if on("HTTPSEnable") {
        proxy_address("http", get("HTTPSProxy"), get("HTTPSPort"))
    } else {
        None
    }
    .or_else(|| {
        on("HTTPEnable")
            .then(|| proxy_address("http", get("HTTPProxy"), get("HTTPPort")))
            .flatten()
    })
    .or_else(|| {
        on("SOCKSEnable")
            .then(|| proxy_address("socks5", get("SOCKSProxy"), get("SOCKSPort")))
            .flatten()
    });
    Found {
        url,
        no_proxy: exceptions,
    }
}

// ---- GNOME: `gsettings get ...` ---------------------------------------------

/// `get` answers `gsettings get <schema> <key>` as the command prints it.
pub fn parse_gsettings(get: impl Fn(&str, &str) -> Option<String>) -> Found {
    let mode = get("org.gnome.system.proxy", "mode").unwrap_or_default();
    if mode.trim().trim_matches('\'') != "manual" {
        return Found::default();
    }
    let host_port = |schema: &str, scheme: &str| {
        proxy_address(scheme, &get(schema, "host")?, &get(schema, "port")?)
    };
    let url = host_port("org.gnome.system.proxy.https", "http")
        .or_else(|| host_port("org.gnome.system.proxy.http", "http"))
        .or_else(|| host_port("org.gnome.system.proxy.socks", "socks5"));
    let ignore = get("org.gnome.system.proxy", "ignore-hosts").unwrap_or_default();
    // `['localhost', '127.0.0.0/8']` (or `@as []` for none).
    let no_proxy = ignore
        .trim()
        .trim_start_matches("@as")
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|entry| entry.trim().trim_matches('\'').to_owned())
        .filter(|entry| !entry.is_empty())
        .collect();
    Found { url, no_proxy }
}

// ---- KDE: `kioslaverc` ------------------------------------------------------

/// `environment` is used when KDE says the proxy comes from variables.
pub fn parse_kioslaverc(text: &str, environment: impl Fn() -> Found) -> Found {
    let mut in_section = false;
    let mut values = std::collections::HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line == "[Proxy Settings]";
        } else if in_section && let Some((key, value)) = line.split_once('=') {
            values.insert(key.trim().to_owned(), value.trim().to_owned());
        }
    }
    let no_proxy = values
        .get("NoProxyFor")
        .map(|value| split_entries(value))
        .unwrap_or_default();
    match values.get("ProxyType").map(String::as_str) {
        // Manual.
        Some("1") => {
            let address = |key: &str, scheme: &str| {
                let value = values.get(key)?;
                let value = value.split("://").last()?;
                // KDE writes `host:port` or `host port`.
                let (host, port) = value.rsplit_once([':', ' '])?;
                proxy_address(scheme, host, port)
            };
            Found {
                url: address("httpsProxy", "http")
                    .or_else(|| address("httpProxy", "http"))
                    .or_else(|| address("socksProxy", "socks5")),
                no_proxy,
            }
        }
        // From environment variables.
        Some("4") => environment(),
        _ => Found::default(),
    }
}

// ---- Windows: `reg query` of the Internet Settings key ------------------------

pub fn parse_windows_registry(text: &str) -> Found {
    let mut values = std::collections::HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(name), Some(kind)) = (parts.next(), parts.next())
            && kind.starts_with("REG_")
        {
            let value = line
                .split(kind)
                .nth(1)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            values.insert(name.to_owned(), value);
        }
    }
    let enabled = values
        .get("ProxyEnable")
        .is_some_and(|v| v == "0x1" || v == "1");
    if !enabled {
        return Found::default();
    }
    let server = values.get("ProxyServer").cloned().unwrap_or_default();
    // `host:port`, or `http=host:port;https=host:port;socks=host:port`.
    let pick = |scheme_key: &str, scheme: &str| {
        server
            .split(';')
            .find_map(|part| {
                let (key, value) = part.split_once('=')?;
                (key == scheme_key).then_some(value)
            })
            .and_then(|value| {
                let (host, port) = value.rsplit_once(':')?;
                proxy_address(scheme, host, port)
            })
    };
    let url = if server.contains('=') {
        pick("https", "http")
            .or_else(|| pick("http", "http"))
            .or_else(|| pick("socks", "socks5"))
    } else {
        server
            .rsplit_once(':')
            .and_then(|(host, port)| proxy_address("http", host, port))
    };
    let no_proxy = values
        .get("ProxyOverride")
        .map(|value| split_entries(value))
        .unwrap_or_default();
    Found { url, no_proxy }
}

// ---- reading the system -----------------------------------------------------

/// Run a fixed command and return what it printed, or nothing after `limit`.
fn run(program: &str, args: &[&str], limit: Duration) -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let program = program.to_owned();
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    std::thread::spawn(move || {
        let output = std::process::Command::new(program).args(args).output().ok();
        let _ = tx.send(output);
    });
    let output = rx.recv_timeout(limit).ok().flatten()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The desktop's own proxy setting.
pub fn desktop() -> Found {
    let limit = Duration::from_secs(2);
    #[cfg(target_os = "macos")]
    {
        run("/usr/sbin/scutil", &["--proxy"], limit)
            .map(|text| parse_scutil(&text))
            .unwrap_or_default()
    }
    #[cfg(windows)]
    {
        run(
            "reg",
            &[
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            ],
            limit,
        )
        .map(|text| parse_windows_registry(&text))
        .unwrap_or_default()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let gnome = parse_gsettings(|schema, key| run("gsettings", &["get", schema, key], limit));
        if gnome.url.is_some() {
            return gnome;
        }
        let home = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join(".config")));
        home.map(|dir| dir.join("kioslaverc"))
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| {
                parse_kioslaverc(&text, || from_environment(&|name| std::env::var(name).ok()))
            })
            .unwrap_or_default()
    }
}

/// What the environment names.
pub fn from_environment(get: &dyn Fn(&str) -> Option<String>) -> Found {
    Found {
        url: super::network_proxy::environment_proxy(get),
        no_proxy: environment_no_proxy(get),
    }
}

/// What the computer names: the environment first, then the desktop.
pub fn read(get: &dyn Fn(&str) -> Option<String>, desktop: impl FnOnce() -> Found) -> Found {
    let environment = from_environment(get);
    if environment.url.is_some() {
        return environment;
    }
    let found = desktop();
    // `NO_PROXY` still counts next to the desktop's own list.
    let mut no_proxy = found.no_proxy;
    no_proxy.extend(environment.no_proxy);
    Found {
        url: found.url,
        no_proxy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCUTIL: &str = "<dictionary> {\n  ExceptionsList : <array> {\n    0 : *.local\n    1 : 169.254/16\n  }\n  FTPPassive : 1\n  HTTPEnable : 0\n  HTTPSEnable : 1\n  HTTPSPort : 8080\n  HTTPSProxy : proxy.example\n  SOCKSEnable : 0\n}\n";

    #[test]
    fn macos_settings_are_read_and_a_switched_off_proxy_is_not() {
        let found = parse_scutil(SCUTIL);
        assert_eq!(found.url.as_deref(), Some("http://proxy.example:8080"));
        assert_eq!(found.no_proxy, ["*.local", "169.254/16"]);
        let off = SCUTIL.replace("HTTPSEnable : 1", "HTTPSEnable : 0");
        assert_eq!(parse_scutil(&off).url, None);
        let socks =
            "<dictionary> {\n  SOCKSEnable : 1\n  SOCKSPort : 1080\n  SOCKSProxy : 10.0.0.2\n}\n";
        assert_eq!(
            parse_scutil(socks).url.as_deref(),
            Some("socks5h://10.0.0.2:1080")
        );
        assert_eq!(parse_scutil("").url, None);
    }

    #[test]
    fn gnome_settings_are_read_only_in_manual_mode() {
        let values: std::collections::HashMap<(&str, &str), &str> = [
            (("org.gnome.system.proxy", "mode"), "'manual'"),
            (
                ("org.gnome.system.proxy", "ignore-hosts"),
                "['localhost', '127.0.0.0/8', '::1']",
            ),
            (("org.gnome.system.proxy.https", "host"), "'proxy.example'"),
            (("org.gnome.system.proxy.https", "port"), "3128"),
        ]
        .into_iter()
        .collect();
        let get = |schema: &str, key: &str| values.get(&(schema, key)).map(|v| (*v).to_owned());
        let found = parse_gsettings(get);
        assert_eq!(found.url.as_deref(), Some("http://proxy.example:3128"));
        assert_eq!(found.no_proxy, ["localhost", "127.0.0.0/8", "::1"]);
        // Automatic (PAC) and none are not used.
        for mode in ["'auto'", "'none'"] {
            let get = |schema: &str, key: &str| {
                (schema == "org.gnome.system.proxy" && key == "mode").then(|| mode.to_owned())
            };
            assert_eq!(parse_gsettings(get), Found::default());
        }
    }

    #[test]
    fn kde_settings_are_read_in_manual_mode_and_from_the_environment_when_it_says_so() {
        let manual = "[General]\nx=y\n[Proxy Settings]\nProxyType=1\nhttpsProxy=http://proxy.example:3128\nNoProxyFor=localhost,.corp.example\n";
        let found = parse_kioslaverc(manual, Found::default);
        assert_eq!(found.url.as_deref(), Some("http://proxy.example:3128"));
        assert_eq!(found.no_proxy, ["localhost", ".corp.example"]);
        let from_env = "[Proxy Settings]\nProxyType=4\n";
        let env = || Found {
            url: Some("http://env.example:80".into()),
            no_proxy: vec![],
        };
        assert_eq!(
            parse_kioslaverc(from_env, env).url.as_deref(),
            Some("http://env.example:80")
        );
        // A script (2) or discovery (3) is not run.
        assert_eq!(
            parse_kioslaverc("[Proxy Settings]\nProxyType=2\n", env),
            Found::default()
        );
        assert_eq!(parse_kioslaverc("", env), Found::default());
    }

    #[test]
    fn windows_settings_are_read_when_enabled_in_either_form() {
        let simple = "\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings\n    ProxyEnable    REG_DWORD    0x1\n    ProxyServer    REG_SZ    proxy.example:3128\n    ProxyOverride    REG_SZ    <local>;*.corp.example\n";
        let found = parse_windows_registry(simple);
        assert_eq!(found.url.as_deref(), Some("http://proxy.example:3128"));
        assert_eq!(found.no_proxy, ["<local>", "*.corp.example"]);
        let per_scheme = simple.replace(
            "proxy.example:3128",
            "http=a.example:80;https=b.example:443;socks=c.example:1080",
        );
        assert_eq!(
            parse_windows_registry(&per_scheme).url.as_deref(),
            Some("http://b.example:443")
        );
        let off = simple.replace("0x1", "0x0");
        assert_eq!(parse_windows_registry(&off), Found::default());
    }

    #[test]
    fn no_proxy_entries_become_the_clients_list_and_everything_direct_is_recognized() {
        let entries = split_entries("localhost, *.corp.example;10.0.0.0/8 <local> *");
        assert_eq!(
            no_proxy_list(&entries),
            "localhost,.corp.example,10.0.0.0/8,*"
        );
        assert!(no_proxy_means_all(&entries));
        assert!(!no_proxy_means_all(&split_entries("a.example,b.example")));
        let get = |name: &str| (name == "no_proxy").then(|| "x.example,y.example".to_owned());
        assert_eq!(environment_no_proxy(get), ["x.example", "y.example"]);
    }

    #[test]
    fn the_environment_wins_over_the_desktop_and_the_desktop_is_not_asked_then() {
        let env =
            |name: &str| (name == "HTTPS_PROXY").then(|| "http://env.example:3128".to_owned());
        let found = read(&env, || panic!("the desktop must not be asked"));
        assert_eq!(found.url.as_deref(), Some("http://env.example:3128"));
        let none = |_: &str| None;
        let desktop = || Found {
            url: Some("http://desk.example:80".into()),
            no_proxy: vec!["a".into()],
        };
        assert_eq!(
            read(&none, desktop).url.as_deref(),
            Some("http://desk.example:80")
        );
        // NO_PROXY from the environment joins the desktop's list.
        let only_no = |name: &str| (name == "NO_PROXY").then(|| "b".to_owned());
        assert_eq!(read(&only_no, desktop).no_proxy, ["a", "b"]);
    }

    #[test]
    fn a_proxy_with_a_login_or_a_bad_port_is_not_used() {
        assert_eq!(proxy_address("http", "user:pw@proxy.example", "3128"), None);
        assert_eq!(proxy_address("http", "proxy.example", "0"), None);
        assert_eq!(proxy_address("http", "proxy.example", "x"), None);
        assert_eq!(proxy_address("http", "", "80"), None);
        assert_eq!(
            proxy_address("http", "::1", "3128").as_deref(),
            Some("http://[::1]:3128")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn this_mac_answers_without_trouble() {
        // Whatever the settings are, asking returns and parses.
        let _ = desktop();
    }
}
