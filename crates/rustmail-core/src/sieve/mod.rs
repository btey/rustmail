//! Automatic replies for IMAP accounts whose server offers ManageSieve
//! (Dovecot, Cyrus, Stalwart and others), adapted from Flectar Mail. The app
//! keeps one script of its own, named [`script::NAME`], with the reply as data
//! in a comment; any other active script of the user keeps running after it
//! through `include`. A script someone changed by hand is not overwritten.

pub(crate) mod managesieve;
pub(crate) mod script;
#[cfg(test)]
pub(crate) mod test_server;

use crate::error::{CoreError, Result};
use crate::models::{AccountConfig, AutoReply, ConnectionSecurity};
use managesieve::{Error, Server, Session};
use std::time::Duration;

/// The account's ManageSieve server: its IMAP host on the ManageSieve port.
/// The password goes over STARTTLS, unless the account's mail travels
/// unencrypted as well.
pub(crate) fn server(config: &AccountConfig) -> Server<'_> {
    let connection = &config.settings.connection;
    Server {
        host: &config.imap_host,
        port: managesieve::PORT,
        security: match connection.imap_security {
            ConnectionSecurity::None => ConnectionSecurity::None,
            _ => ConnectionSecurity::Starttls,
        },
        connection,
        timeout: Duration::from_secs(u64::from(connection.timeout_secs.max(30))),
    }
}

fn failed(error: Error) -> CoreError {
    CoreError::Network(format!("Sieve: {error}"))
}

/// A signed-in session on `server`.
pub(crate) async fn open(server: &Server<'_>, user: &str, password: &str) -> Result<Session> {
    let mut session = Session::open(server).await.map_err(failed)?;
    session.sign_in(user, password).await.map_err(failed)?;
    Ok(session)
}

/// Whether the server at `server` takes automatic replies, and what it holds.
pub(crate) async fn read(
    session: &mut Session,
) -> Result<(AutoReply, script::Found, Option<String>)> {
    let scripts = session.list_scripts().await.map_err(failed)?;
    let ours = scripts.iter().find(|s| s.name == script::NAME);
    let other = scripts
        .iter()
        .find(|s| s.active && s.name != script::NAME)
        .map(|s| s.name.clone());
    let Some(ours) = ours else {
        return Ok((AutoReply::default(), script::Found::default(), other));
    };
    let _ = ours;
    let text = session.get_script(script::NAME).await.map_err(failed)?;
    let found = script::read(&text);
    Ok((found.reply.clone(), found, other))
}

/// The automatic replies the server keeps now.
pub(crate) async fn load(config: &AccountConfig, password: &str) -> Result<AutoReply> {
    load_from(&server(config), &config.username, password).await
}

async fn load_from(server: &Server<'_>, user: &str, password: &str) -> Result<AutoReply> {
    let mut session = open(server, user, password).await?;
    let (reply, _, _) = read(&mut session).await?;
    let _ = session.logout().await;
    Ok(reply)
}

/// Saves `reply` as the app's script and makes it the active one.
pub(crate) async fn save(
    config: &AccountConfig,
    password: &str,
    reply: &AutoReply,
) -> Result<AutoReply> {
    save_to(
        &server(config),
        &config.username,
        password,
        &config.email,
        reply,
    )
    .await
}

async fn save_to(
    server: &Server<'_>,
    user: &str,
    password: &str,
    email: &str,
    reply: &AutoReply,
) -> Result<AutoReply> {
    let mut session = open(server, user, password).await?;
    let (_, found, other) = read(&mut session).await?;
    let exists = session
        .list_scripts()
        .await
        .map_err(failed)?
        .iter()
        .any(|s| s.name == script::NAME);
    if exists && found.edited {
        return Err(CoreError::Other(format!(
            "The Sieve script \"{}\" on the server was changed outside Rustmail. \
             Remove it there first, so a script written by hand is not lost.",
            script::NAME
        )));
    }
    if !exists && !reply.enabled {
        let _ = session.logout().await;
        return Ok(reply.clone());
    }
    let beside = other.as_deref().or(found.beside.as_deref());
    let needed = script::needs(reply, beside);
    let capabilities = session.capabilities().clone();
    if let Some(missing) = needed.iter().find(|e| !capabilities.has_extension(e)) {
        return Err(CoreError::Other(format!(
            "The server's Sieve does not offer the \"{missing}\" extension, \
             so it cannot send automatic replies this way."
        )));
    }
    let text = script::generate(reply, std::slice::from_ref(&email.to_owned()), beside);
    if let Some(warning) = session
        .put_script(script::NAME, &text)
        .await
        .map_err(failed)?
    {
        tracing::warn!(%warning, "sieve: the server warned about the reply script");
    }
    session.set_active(script::NAME).await.map_err(failed)?;
    let _ = session.logout().await;
    Ok(script::read(&text).reply)
}

/// Whether a ManageSieve server answers on the account's host with the
/// `vacation` extension.
pub(crate) async fn offered(config: &AccountConfig, password: &str) -> bool {
    match open(&server(config), &config.username, password).await {
        Ok(session) => session.capabilities().has_extension("vacation"),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::test_server::{Keeper, server_at};
    use super::*;

    fn away() -> AutoReply {
        AutoReply {
            enabled: true,
            subject: "Away".into(),
            text: "Back on Monday".into(),
            starts_at: Some(1_794_787_200_000),
            ends_at: Some(1_795_219_199_999),
            ..AutoReply::default()
        }
    }

    const EXTENSIONS: &str = "fileinto vacation date relational include";

    #[tokio::test]
    async fn replies_are_kept_as_the_apps_script_and_read_back() {
        let keeper = Keeper::start(EXTENSIONS).await;
        let server = server_at(keeper.port);
        assert_eq!(
            load_from(&server, "me", "pw").await.unwrap(),
            AutoReply::default()
        );
        let saved = save_to(&server, "me", "pw", "me@example.test", &away())
            .await
            .unwrap();
        assert_eq!(saved, away());
        assert_eq!(keeper.active().as_deref(), Some(script::NAME));
        let script = keeper.script(script::NAME).unwrap();
        assert!(script.contains("vacation :days 4 :addresses [\"me@example.test\"]"));
        assert_eq!(load_from(&server, "me", "pw").await.unwrap(), away());
    }

    #[tokio::test]
    async fn the_users_own_active_script_keeps_running_after_the_reply() {
        let keeper = Keeper::start(EXTENSIONS).await;
        keeper.put("filters", "keep;\r\n", true);
        save_to(
            &server_at(keeper.port),
            "me",
            "pw",
            "me@example.test",
            &away(),
        )
        .await
        .unwrap();
        assert_eq!(keeper.active().as_deref(), Some(script::NAME));
        assert!(
            keeper
                .script(script::NAME)
                .unwrap()
                .contains("include :personal :optional \"filters\";")
        );
        // Their script is left as it was.
        assert_eq!(keeper.script("filters").unwrap(), "keep;\r\n");
    }

    #[tokio::test]
    async fn a_script_changed_by_hand_is_not_overwritten() {
        let keeper = Keeper::start(EXTENSIONS).await;
        keeper.put(script::NAME, "keep;\r\n", true);
        let error = save_to(
            &server_at(keeper.port),
            "me",
            "pw",
            "me@example.test",
            &away(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("changed outside"), "{error}");
        assert_eq!(keeper.script(script::NAME).unwrap(), "keep;\r\n");
    }

    #[tokio::test]
    async fn a_server_without_vacation_is_not_given_a_script() {
        let keeper = Keeper::start("fileinto").await;
        let error = save_to(
            &server_at(keeper.port),
            "me",
            "pw",
            "me@example.test",
            &away(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("vacation"), "{error}");
        assert!(keeper.changes().is_empty());
    }

    #[tokio::test]
    async fn turning_off_replies_that_were_never_set_writes_nothing() {
        let keeper = Keeper::start(EXTENSIONS).await;
        let off = AutoReply::default();
        save_to(&server_at(keeper.port), "me", "pw", "me@example.test", &off)
            .await
            .unwrap();
        assert!(keeper.changes().is_empty());
    }

    #[tokio::test]
    async fn only_my_domain_adds_a_domain_test() {
        let keeper = Keeper::start(EXTENSIONS).await;
        let reply = AutoReply {
            domain_only: true,
            ..away()
        };
        let saved = save_to(
            &server_at(keeper.port),
            "me",
            "pw",
            "me@example.test",
            &reply,
        )
        .await
        .unwrap();
        assert!(saved.domain_only);
        assert!(
            keeper
                .script(script::NAME)
                .unwrap()
                .contains("address :domain :is \"From\" \"example.test\"")
        );
    }
}
