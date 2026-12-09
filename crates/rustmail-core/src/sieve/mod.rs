//! Automatic replies for IMAP accounts whose server offers ManageSieve
//! (Dovecot, Cyrus, Stalwart and others), adapted from Flectar Mail. The app
//! keeps one script of its own, named [`script::NAME`], with the reply as data
//! in a comment; any other active script of the user keeps running after it
//! through `include`. A script someone changed by hand is not overwritten.

pub(crate) mod managesieve;
pub(crate) mod rules;
pub(crate) mod script;
#[cfg(test)]
pub(crate) mod test_server;

use crate::error::{CoreError, Result};
use crate::models::{AccountConfig, AutoReply, ConnectionSecurity, FilterRule};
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

/// Saves `reply` as the app's script and makes it the active one. The rules
/// the script already holds stay as they are.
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
    edit(server, user, password, email, Edit::Reply(reply))
        .await
        .map(|(reply, _)| reply)
}

/// Writes the leading rules of `filters` the server can run into the app's
/// script, and says how many went and which rule stopped it. The automatic
/// reply in the script stays as it is.
pub(crate) async fn save_rules(
    config: &AccountConfig,
    password: &str,
    filters: &[FilterRule],
    resolve: rules::Resolve<'_>,
) -> Result<rules::Mirror> {
    edit(
        &server(config),
        &config.username,
        password,
        &config.email,
        Edit::Rules(filters, resolve),
    )
    .await
    .map(|(_, mirror)| mirror.unwrap_or_default())
}

enum Edit<'a> {
    Reply(&'a AutoReply),
    Rules(&'a [FilterRule], rules::Resolve<'a>),
}

async fn edit(
    server: &Server<'_>,
    user: &str,
    password: &str,
    email: &str,
    change: Edit<'_>,
) -> Result<(AutoReply, Option<rules::Mirror>)> {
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
    let capabilities = session.capabilities().clone();
    let (reply, mirror, kept) = match change {
        Edit::Reply(reply) => (reply.clone(), None, found.rules.clone()),
        Edit::Rules(filters, resolve) => {
            let mirror = rules::compile(filters, resolve, &|e| capabilities.has_extension(e));
            let kept = Some(mirror.rules.clone());
            (found.reply.clone(), Some(mirror), kept)
        }
    };
    let no_rules = kept.as_ref().is_none_or(|r| r.text.trim().is_empty());
    if !exists && !reply.enabled && no_rules {
        let _ = session.logout().await;
        return Ok((reply, mirror));
    }
    let beside = other.as_deref().or(found.beside.as_deref());
    let needed = script::needs(&reply, beside, kept.as_ref());
    if let Some(missing) = needed.iter().find(|e| !capabilities.has_extension(e)) {
        return Err(CoreError::Other(format!(
            "The server's Sieve does not offer the \"{missing}\" extension, \
             so Rustmail cannot do this there."
        )));
    }
    let text = script::generate(
        &reply,
        std::slice::from_ref(&email.to_owned()),
        beside,
        kept.as_ref(),
    );
    if let Some(warning) = session
        .put_script(script::NAME, &text)
        .await
        .map_err(failed)?
    {
        tracing::warn!(%warning, "sieve: the server warned about the script");
    }
    session.set_active(script::NAME).await.map_err(failed)?;
    let _ = session.logout().await;
    Ok((script::read(&text).reply, mirror))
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

    fn work_rule() -> FilterRule {
        FilterRule {
            id: "1".into(),
            name: "Work".into(),
            enabled: true,
            match_all: true,
            conditions: vec![crate::models::FilterCondition {
                field: crate::models::FilterField::Subject,
                op: crate::models::FilterOp::Contains,
                value: "invoice".into(),
                name: String::new(),
            }],
            actions: vec![crate::models::FilterAction {
                kind: "move".into(),
                value: "Bills".into(),
            }],
            stop: false,
        }
    }

    fn bills(kind: &str, _: &str) -> Option<String> {
        (kind == "move").then(|| "Bills".to_owned())
    }

    #[tokio::test]
    async fn rules_and_the_reply_share_one_script_and_neither_loses_the_other() {
        let keeper = Keeper::start(EXTENSIONS).await;
        let server = server_at(keeper.port);
        // The reply first, then the rules: the reply stays.
        save_to(&server, "me", "pw", "me@example.test", &away())
            .await
            .unwrap();
        let mirror = edit(
            &server,
            "me",
            "pw",
            "me@example.test",
            Edit::Rules(&[work_rule()], &bills),
        )
        .await
        .unwrap()
        .1
        .unwrap();
        assert_eq!(mirror.sent, 1, "{mirror:?}");
        let text = keeper.script(script::NAME).unwrap();
        assert!(text.contains("fileinto \"Bills\"") && text.contains("vacation :days 4"));
        assert_eq!(load_from(&server, "me", "pw").await.unwrap(), away());
        // Changing the reply keeps the rules.
        let changed = AutoReply {
            text: "Later".into(),
            ..away()
        };
        save_to(&server, "me", "pw", "me@example.test", &changed)
            .await
            .unwrap();
        let text = keeper.script(script::NAME).unwrap();
        assert!(text.contains("fileinto \"Bills\"") && text.contains("Later"));
        // No rules left: the section goes, the reply stays.
        edit(
            &server,
            "me",
            "pw",
            "me@example.test",
            Edit::Rules(&[], &bills),
        )
        .await
        .unwrap();
        let text = keeper.script(script::NAME).unwrap();
        assert!(!text.contains("fileinto") && text.contains("Later"));
    }

    #[tokio::test]
    async fn a_server_without_fileinto_gets_no_rule_and_no_script() {
        let keeper = Keeper::start("vacation").await;
        let mirror = edit(
            &server_at(keeper.port),
            "me",
            "pw",
            "me@example.test",
            Edit::Rules(&[work_rule()], &bills),
        )
        .await
        .unwrap()
        .1
        .unwrap();
        assert_eq!(mirror.sent, 0);
        assert!(mirror.stopped.unwrap().1.contains("fileinto"));
        assert!(keeper.changes().is_empty());
    }
}
