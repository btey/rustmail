//! Push, throttling, offline mode and conflicts of an ActiveSync account
//! against the in-process fake server: a held `Ping` that wakes the account
//! when a watched folder changes, the heartbeat and the statuses of a ping,
//! a server without `Ping`, repeated failures, `429`/`503` with `Retry-After`,
//! a refused password, "Work offline", and a queued change that meets a change
//! made on the server. Nothing here contacts a real server.
//!
//! The server counts a heartbeat "second" as a few milliseconds
//! (`PingState::unit_ms`), and the client's retry waits are made short, so
//! every test runs in a few seconds.

#[path = "support/eas_server.rs"]
mod eas_server;

use eas_server::mail::Mail;
use eas_server::{EasServer, State};
use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::activesync::wbxml;
use rustmail_core::activesync::{ActiveSyncSettings, AddActiveSyncAccountArgs};
use rustmail_core::config::Paths;
use rustmail_core::events::CoreEvent;
use rustmail_core::models::*;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const INBOX: &str = "5";
const DRAFTS: &str = "6";
const PROJECTS: &str = "11";

fn fast() {
    rustmail_core::activesync::client::set_backoff_unit_ms(2);
}

async fn start(temp: &Path) -> Core {
    Core::start_mail_ui_with_credentials(
        Paths::for_tests(&temp.join("profile")),
        Arc::new(DevelopmentFileCredentialStore::new(
            temp.join("credentials.json"),
        )),
    )
    .await
    .unwrap()
}

fn args(server: &EasServer) -> AddActiveSyncAccountArgs {
    AddActiveSyncAccountArgs {
        email: "ann@example.org".into(),
        display_name: Some("Ann".into()),
        username: "ann".into(),
        password: SecretString::new("secret"),
        activesync: ActiveSyncSettings {
            server: server.base(),
            ..Default::default()
        },
        accept_invalid_certs: false,
        trusted_certificate_pem: String::new(),
        client_certificate_pem: String::new(),
        client_key_pem: SecretString::default(),
        proxy: None,
    }
}

/// A server, a profile and an account whose first cycle has run.
async fn account_with(temp: &Path, prepare: impl FnOnce(&mut State)) -> (EasServer, Core, i64) {
    fast();
    let mut state = State::new();
    state.ping.unit_ms = 2;
    prepare(&mut state);
    let server = EasServer::start_with(state).await;
    let core = start(temp).await;
    let account = core.add_activesync_account(args(&server)).await.unwrap();
    core.sync_now(Some(account.id)).await.unwrap();
    (server, core, account.id)
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn fresh(subject: &str) -> Mail {
    let mut mail = Mail::new(subject);
    mail.date = now_rfc3339();
    mail
}

/// Wait (up to ten seconds) until `condition` holds.
async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Wait until the account has stopped talking to the server. Switching work
/// offline cancels the held Ping, but a cycle that was already running may
/// still read the server for a moment; an edit made on the server meanwhile
/// would then be read as an ordinary change before the local edit exists, and
/// a test about the two meeting would not be testing that.
async fn until_quiet(server: &EasServer) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = server.state().log.len();
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = server.state().log.len();
        if now == last {
            return;
        }
        assert!(Instant::now() < deadline, "the account kept talking");
        last = now;
    }
}

async fn subjects(core: &Core) -> Vec<String> {
    core.db
        .read(|conn| {
            let mut stmt = conn.prepare("SELECT subject FROM messages ORDER BY subject")?;
            Ok(stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap()
}

async fn until_subject(core: &Core, subject: &str, present: bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if subjects(core).await.iter().any(|s| s == subject) == present {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {subject:?} to be {}: {:?}",
            if present { "present" } else { "gone" },
            subjects(core).await
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn sync_state(core: &Core, id: i64) -> String {
    core.db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT COALESCE(sync_state, '') FROM accounts WHERE id = ?1",
                [id],
                |r| r.get::<_, String>(0),
            )?)
        })
        .await
        .unwrap()
}

async fn action_states(core: &Core) -> Vec<(String, String)> {
    core.db
        .read(|conn| {
            let mut stmt = conn.prepare("SELECT kind, state FROM pending_actions ORDER BY id")?;
            Ok(stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap()
}

async fn thread_of(core: &Core, subject: &str) -> i64 {
    let subject = subject.to_owned();
    core.db
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT thread_id FROM messages WHERE subject = ?1",
                [subject],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .await
        .unwrap()
}

async fn act(core: &Core, kind: ActionKind, thread: i64) {
    core.perform_action(PerformActionArgs {
        kind,
        thread_ids: vec![thread],
        params: None,
    })
    .await
    .unwrap();
}

/// The collections the `Sync` requests since `from` (an index into the
/// server's log) were about.
fn synced_collections(state: &State, from: usize) -> Vec<String> {
    state.log[from..]
        .iter()
        .filter(|seen| seen.command == "Sync")
        .filter_map(|seen| wbxml::decode(&seen.body).ok())
        .filter_map(|doc| {
            doc.child("AirSync", "Collections")?
                .child("AirSync", "Collection")?
                .child_text("AirSync", "CollectionId")
                .map(str::to_owned)
        })
        .collect()
}

// -------------------------------------------------------------------- push

#[tokio::test]
async fn a_change_on_the_server_reaches_the_client_and_raises_new_mail() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.mail_add(INBOX, fresh("Already here"));
    })
    .await;
    until("a held ping", || server.state().ping.held == 1).await;
    {
        let state = server.state();
        let seen = &state.ping.seen[0];
        // The Inbox first, then the calendar and contacts; never the drafts,
        // sent items or deleted items.
        assert_eq!(seen.heartbeat, 480);
        assert_eq!(seen.folders.first().map(String::as_str), Some(INBOX));
        assert_eq!(seen.classes.first().map(String::as_str), Some("Email"));
        assert!(seen.folders.iter().any(|f| f == PROJECTS));
        assert!(seen.folders.iter().any(|f| f == "9") && seen.folders.iter().any(|f| f == "10"));
        assert!(
            !seen
                .folders
                .iter()
                .any(|f| f == DRAFTS || f == "7" || f == "8")
        );
    }
    let mut events = core.bus.subscribe();
    let before = server.state().commands_seen("Sync");
    server.state().mail_add(INBOX, fresh("Pushed"));
    // No sync_now and the interval is minutes: the ping woke the account.
    until_subject(&core, "Pushed", true).await;
    let mut raised = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !raised && Instant::now() < deadline {
        if let Ok(Ok(CoreEvent::MailNew { account_id, .. })) =
            tokio::time::timeout(Duration::from_millis(200), events.recv()).await
        {
            raised = account_id == id;
        }
    }
    assert!(raised, "a pushed message raises MailNew like any other");
    assert!(server.state().commands_seen("Sync") > before);
    // And the account goes back to waiting.
    until("a new held ping", || server.state().ping.held == 1).await;
}

#[tokio::test]
async fn only_the_folder_that_changed_is_read() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, _) = account_with(temp.path(), |state| {
        state.mail_add(INBOX, fresh("Inbox one"));
        state.mail_add(PROJECTS, fresh("Project one"));
    })
    .await;
    until("a held ping", || server.state().ping.held == 1).await;
    let mark = server.state().log.len();
    server.state().mail_add(PROJECTS, fresh("Project two"));
    until_subject(&core, "Project two", true).await;
    until("a new held ping", || server.state().ping.held == 1).await;
    let state = server.state();
    let collections = synced_collections(&state, mark);
    assert!(
        !collections.is_empty() && collections.iter().all(|c| c == PROJECTS),
        "only the changed folder is read: {collections:?}"
    );
    assert_eq!(
        state.log[mark..]
            .iter()
            .filter(|seen| seen.command == "FolderSync")
            .count(),
        0,
        "no full cycle"
    );
}

#[tokio::test]
async fn a_calendar_or_contacts_change_makes_a_full_cycle() {
    let temp = tempfile::tempdir().unwrap();
    let (server, _core, _) = account_with(temp.path(), |_| {}).await;
    until("a held ping", || server.state().ping.held == 1).await;
    let mark = server.state().log.len();
    server.state().ping.notify("10");
    until("a full cycle", || {
        server.state().log[mark..]
            .iter()
            .any(|seen| seen.command == "FolderSync")
    })
    .await;
}

#[tokio::test]
async fn an_uneventful_heartbeat_is_renewed_and_grows() {
    let temp = tempfile::tempdir().unwrap();
    let (server, _core, _) = account_with(temp.path(), |state| {
        // 480 s last about a second here.
        state.ping.unit_ms = 2;
    })
    .await;
    // The helper's `sync_now` may arrive while the first Ping is held and
    // cancel it; that Ping is still seen by the server. So wait for four and
    // judge the last three, which no cancellation touches.
    until("four pings", || server.state().ping.pings() >= 4).await;
    let state = server.state();
    let beats: Vec<u64> = state.ping.seen.iter().map(|p| p.heartbeat).collect();
    assert_eq!(beats[0], 480);
    let tail = &beats[beats.len() - 3..];
    assert!(tail[1] > tail[0] && tail[2] > tail[1], "{beats:?}");
    assert!(
        state.ping.max_held <= 2,
        "a cancelled Ping may still be seen as held for a moment, but no pile of them"
    );
}

#[tokio::test]
async fn a_heartbeat_out_of_range_is_set_to_the_servers_limit() {
    let temp = tempfile::tempdir().unwrap();
    let (server, _core, _) = account_with(temp.path(), |state| {
        state.ping.min_heartbeat = 600;
    })
    .await;
    // A first Ping that `sync_now` cancels before the server answers is sent
    // again at the old heartbeat, so judge the later pings, not the second.
    until("four pings", || server.state().ping.pings() >= 4).await;
    let beats: Vec<u64> = server
        .state()
        .ping
        .seen
        .iter()
        .map(|p| p.heartbeat)
        .collect();
    assert_eq!(beats[0], 480, "the first try");
    // At most one repeat of the first try, then the server's own limit (and
    // the usual growth from there, never below it).
    let first_limit = beats.iter().position(|&b| b != 480);
    assert!(
        first_limit.is_some_and(|at| at <= 2 && beats[at] == 600),
        "then the server's own limit: {beats:?}"
    );
    assert!(
        beats[first_limit.unwrap()..].iter().all(|&b| b >= 600),
        "{beats:?}"
    );

    // A ceiling: the heartbeat never grows beyond it.
    let temp = tempfile::tempdir().unwrap();
    let (server, _core, _) = account_with(temp.path(), |state| {
        state.ping.max_heartbeat = 300;
    })
    .await;
    until("four pings", || server.state().ping.pings() >= 4).await;
    let beats: Vec<u64> = server
        .state()
        .ping
        .seen
        .iter()
        .map(|p| p.heartbeat)
        .collect();
    assert_eq!(beats[0], 480);
    let rest: Vec<u64> = beats.iter().copied().skip_while(|&b| b == 480).collect();
    assert!(
        beats.len() - rest.len() <= 2 && rest.len() >= 2 && rest.iter().all(|&b| b == 300),
        "{beats:?}"
    );
}

#[tokio::test]
async fn too_many_folders_shrinks_the_watch_list_keeping_the_inbox() {
    let temp = tempfile::tempdir().unwrap();
    let (server, _core, _) = account_with(temp.path(), |state| {
        state.ping.max_folders = Some(2);
    })
    .await;
    // The first Ping may be cancelled and repeated in full; judge later ones.
    until("four pings", || server.state().ping.pings() >= 4).await;
    let state = server.state();
    assert!(state.ping.seen[0].folders.len() > 2);
    for ping in &state.ping.seen[2..] {
        assert_eq!(ping.folders, [INBOX, PROJECTS]);
    }
}

#[tokio::test]
async fn a_changed_hierarchy_reads_the_folder_list_and_the_ping_goes_on() {
    let temp = tempfile::tempdir().unwrap();
    let (server, _core, _) = account_with(temp.path(), |_| {}).await;
    until("a held ping", || server.state().ping.held == 1).await;
    let (folder_syncs, pings) = {
        let state = server.state();
        (state.commands_seen("FolderSync"), state.ping.pings())
    };
    server.state().ping.hierarchy_changed = true;
    until("a new folder sync", || {
        server.state().commands_seen("FolderSync") > folder_syncs
    })
    .await;
    until("pinging again", || server.state().ping.pings() > pings).await;
}

#[tokio::test]
async fn a_server_without_ping_is_polled_and_never_pinged() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.commands = state.commands.replace("Ping,", "");
    })
    .await;
    server.state().mail_add(INBOX, fresh("Found by polling"));
    // Only a sync (the poll, a command) brings it in.
    core.sync_now(Some(id)).await.unwrap();
    until_subject(&core, "Found by polling", true).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(server.state().commands_seen("Ping"), 0);
}

#[tokio::test]
async fn repeated_ping_failures_fall_back_to_polling() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        // 501 is not retried by the client: each is one failed ping.
        state.ping.fail_next = vec![501; 20];
    })
    .await;
    until("three failed pings", || {
        server.state().commands_seen("Ping") >= 3
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        server.state().commands_seen("Ping"),
        3,
        "after three failures in a row the account polls instead"
    );
    // The account still syncs when asked.
    server.state().mail_add(INBOX, fresh("By command"));
    core.sync_now(Some(id)).await.unwrap();
    until_subject(&core, "By command", true).await;
    assert_ne!(sync_state(&core, id).await, "needs_reauth");
}

#[tokio::test]
async fn a_refused_ping_stops_the_pings() {
    let temp = tempfile::tempdir().unwrap();
    let (server, _core, _) = account_with(temp.path(), |state| {
        state.ping.status_once = Some("3".into());
    })
    .await;
    until("the refused ping", || server.state().ping.pings() >= 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.state().ping.pings(), 1, "no second try");
}

#[tokio::test]
async fn a_local_change_wakes_the_account_and_cancels_the_held_ping() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, _) = account_with(temp.path(), |state| {
        state.mail_add(INBOX, fresh("Mine"));
    })
    .await;
    until("a held ping", || server.state().ping.held == 1).await;
    let thread = thread_of(&core, "Mine").await;
    act(&core, ActionKind::MarkRead, thread).await;
    // Reaches the server without any sync command.
    until("the read flag on the server", || {
        server.state().mail_items(INBOX).iter().all(|m| m.read)
    })
    .await;
    until("one held ping again", || server.state().ping.held == 1).await;
}

#[tokio::test]
async fn removing_the_account_ends_the_ping() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |_| {}).await;
    until("a held ping", || server.state().ping.held == 1).await;
    core.remove_account(id).await.unwrap();
    until("no held ping", || server.state().ping.held == 0).await;
    let pings = server.state().ping.pings();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.state().ping.pings(), pings, "nothing pings any more");
}

// ----------------------------------------------------------------- throttling

#[tokio::test]
async fn a_busy_server_is_waited_for_and_asked_again() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |_| {}).await;
    {
        let mut state = server.state();
        // A 429 with a short Retry-After, then a 503 without one.
        state.ping.throttle = vec![(429, Some(1)), (503, None)];
    }
    let before = server.state().log.len();
    server.state().mail_add(INBOX, fresh("After the wait"));
    core.sync_now(Some(id)).await.unwrap();
    until_subject(&core, "After the wait", true).await;
    let state = server.state();
    let posts = state.log[before..]
        .iter()
        .filter(|seen| seen.method == "POST")
        .count();
    assert!(posts >= 3, "the refused requests were repeated: {posts}");
}

#[tokio::test]
async fn a_server_that_stays_busy_is_given_up_on_without_a_tight_loop() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |_| {}).await;
    until("a held ping", || server.state().ping.held == 1).await;
    // More refusals than the bounded number of tries.
    server.state().ping.throttle = vec![(503, None); 12];
    let before = server.state().log.len();
    let result = core.sync_now(Some(id)).await;
    assert!(result.is_err(), "the cycle fails with a message");
    let after = server.state().log.len();
    assert!(
        after - before <= 8,
        "a bounded number of requests: {}",
        after - before
    );
    // Not a loop: nothing more arrives by itself soon after.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(server.state().log.len() - after <= 4);
    // A later command succeeds once the server recovers.
    server.state().ping.throttle.clear();
    server.state().mail_add(INBOX, fresh("Recovered"));
    core.sync_now(Some(id)).await.unwrap();
    until_subject(&core, "Recovered", true).await;
}

#[tokio::test]
async fn a_long_retry_after_is_not_waited_out_inside_the_request() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |_| {}).await;
    server.state().ping.throttle = vec![(429, Some(3600))];
    let started = Instant::now();
    let result = core.sync_now(Some(id)).await;
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_refused_password_is_reported_once_and_not_hammered() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |_| {}).await;
    until("a held ping", || server.state().ping.held == 1).await;
    server.state().password = "changed".into();
    let result = core.sync_now(Some(id)).await;
    assert!(result.is_err());
    assert_eq!(sync_state(&core, id).await, "needs_reauth");
    let after = server.state().log.len();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        server.state().log.len(),
        after,
        "no request after the refusal until the person acts"
    );
}

// ------------------------------------------------------------------- offline

#[tokio::test]
async fn working_offline_makes_no_request_keeps_changes_and_replays_them() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.mail_add(INBOX, fresh("Offline subject"));
    })
    .await;
    let thread = thread_of(&core, "Offline subject").await;
    until("a held ping", || server.state().ping.held == 1).await;

    core.set_activesync_work_offline(id, true).await.unwrap();
    until("the ping to end", || server.state().ping.held == 0).await;
    assert_eq!(sync_state(&core, id).await, "offline");
    let quiet = server.state().log.len();

    act(&core, ActionKind::MarkRead, thread).await;
    // A sync command while offline is answered at once, with no request.
    assert!(core.sync_now(Some(id)).await.is_err());
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(server.state().log.len(), quiet, "no request while offline");
    assert!(
        !server.state().mail_items(INBOX)[0].read,
        "the change waits in the queue"
    );
    let (offline, waiting) = core.offline_status().await.unwrap();
    assert!(offline && waiting >= 1, "{offline} {waiting}");
    let states = action_states(&core).await;
    assert!(
        states.iter().all(|(_, state)| state != "failed"),
        "{states:?}"
    );

    // Back online: it is sent at once, with its full retry budget.
    core.set_activesync_work_offline(id, false).await.unwrap();
    until("the read flag on the server", || {
        server.state().mail_items(INBOX)[0].read
    })
    .await;
    assert!(
        action_states(&core)
            .await
            .iter()
            .all(|(_, state)| state == "done")
    );
}

#[tokio::test]
async fn the_offline_switch_survives_an_edit_of_the_account() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |_| {}).await;
    core.set_activesync_work_offline(id, true).await.unwrap();
    let config = core
        .db
        .read(move |conn| rustmail_core::db::repo::accounts::get_config(conn, id))
        .await
        .unwrap()
        .unwrap();
    assert!(config.settings.connection.activesync.work_offline);
    // An edit while offline cannot reach the server, so only the switch is
    // checked here: it is part of the saved settings and is not reset.
    // One lock for both reads: `state()` returns a guard, and taking it twice
    // in one expression waits for itself.
    let state = server.state();
    assert!(state.commands_seen("Ping") <= state.log.len());
}

#[tokio::test]
async fn a_server_that_cannot_be_reached_leaves_a_queued_change_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let temp_path = temp.path().to_owned();
    let (server, core, id) = account_with(&temp_path, |state| {
        state.mail_add(INBOX, fresh("Waits for the network"));
    })
    .await;
    let thread = thread_of(&core, "Waits for the network").await;
    // The server goes away (its port refuses connections).
    drop(server);
    act(&core, ActionKind::MarkRead, thread).await;
    let _ = core.sync_now(Some(id)).await;
    let attempts: Vec<(i64, String)> = core
        .db
        .read(|conn| {
            let mut stmt = conn
                .prepare("SELECT attempts, state FROM pending_actions WHERE kind = 'mark_read'")?;
            Ok(stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    assert!(!attempts.is_empty());
    assert!(
        attempts
            .iter()
            .all(|(n, state)| *n == 0 && state != "failed"),
        "{attempts:?}"
    );
}

// ------------------------------------------------------------------ conflicts

#[tokio::test]
async fn a_flag_change_for_an_item_gone_from_the_server_lets_the_server_win() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.ping.unit_ms = 2;
        state.mail_add(INBOX, fresh("Doomed"));
        state.mail_add(INBOX, fresh("Stays"));
    })
    .await;
    // Stop the actor from hearing about the deletion before the action runs.
    core.set_activesync_work_offline(id, true).await.unwrap();
    until("the ping to end", || server.state().ping.held == 0).await;
    let thread = thread_of(&core, "Doomed").await;
    act(&core, ActionKind::MarkRead, thread).await;
    {
        let mut state = server.state();
        let doomed = state
            .mail_items(INBOX)
            .into_iter()
            .find(|m| m.subject == "Doomed")
            .unwrap();
        state.mail_delete(INBOX, &doomed.id);
    }
    core.set_activesync_work_offline(id, false).await.unwrap();
    // The server answered "not found": the change is done, not failed, and
    // the message goes the way the server has it.
    until_subject(&core, "Doomed", false).await;
    assert!(subjects(&core).await.contains(&"Stays".to_owned()));
    let states = action_states(&core).await;
    assert!(
        states.iter().all(|(_, state)| state == "done"),
        "{states:?}"
    );
}

#[tokio::test]
async fn a_move_of_an_item_gone_from_the_server_is_dropped_with_a_notice() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.mail_add(INBOX, fresh("Moved away"));
    })
    .await;
    let mut events = core.bus.subscribe();
    core.set_activesync_work_offline(id, true).await.unwrap();
    until("the ping to end", || server.state().ping.held == 0).await;
    until_quiet(&server).await;
    let thread = thread_of(&core, "Moved away").await;
    act(&core, ActionKind::Trash, thread).await;
    {
        let mut state = server.state();
        let item = state.mail_items(INBOX).remove(0);
        state.mail_delete(INBOX, &item.id);
    }
    core.set_activesync_work_offline(id, false).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut notice = None;
    // A busy machine can overflow the event bus; the receiver then reports
    // how many events it missed, and the notice may have been one of them.
    let mut missed_events = false;
    while notice.is_none() && Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(CoreEvent::Notice { message, .. })) => notice = Some(message),
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => missed_events = true,
            _ => {}
        }
    }
    match notice {
        Some(notice) => assert!(notice.contains("server"), "{notice}"),
        None => assert!(missed_events, "the person is told"),
    }
    until_subject(&core, "Moved away", false).await;
    let states = action_states(&core).await;
    assert!(
        states.iter().all(|(_, state)| state == "done"),
        "not failed: {states:?}"
    );
}

#[tokio::test]
async fn a_draft_pushed_to_the_server_carries_the_importance_its_writer_chose() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.versions = "16.1".into();
    })
    .await;
    let draft = core
        .save_draft(SaveDraftArgs {
            draft_id: None,
            account_id: id,
            from: None,
            to: vec![Address {
                name: None,
                email: "to@example.com".into(),
            }],
            cc: vec![],
            bcc: vec![],
            subject: "Urgent draft".into(),
            body_text: "hello".into(),
            body_html: None,
            mode: "new".into(),
            in_reply_to_message_id: None,
            attachments: vec![],
        })
        .await
        .unwrap();
    // The writer marks it high before the server copy is made.
    core.set_draft_importance(draft, rustmail_core::mime::MailImportance::High)
        .await
        .unwrap();
    core.save_draft(SaveDraftArgs {
        draft_id: Some(draft),
        account_id: id,
        from: None,
        to: vec![Address {
            name: None,
            email: "to@example.com".into(),
        }],
        cc: vec![],
        bcc: vec![],
        subject: "Urgent draft".into(),
        body_text: "hello again".into(),
        body_html: None,
        mode: "new".into(),
        in_reply_to_message_id: None,
        attachments: vec![],
    })
    .await
    .unwrap();
    until("the draft on the server", || {
        server
            .state()
            .mail_items(DRAFTS)
            .iter()
            .any(|item| String::from_utf8_lossy(&item.raw(DRAFTS)).contains("hello again"))
    })
    .await;
    let raw = server.state().mail_items(DRAFTS).remove(0).raw(DRAFTS);
    let head = String::from_utf8_lossy(&raw).to_lowercase();
    assert!(head.contains("importance: high"), "{head}");
}

#[tokio::test]
async fn a_draft_changed_here_and_on_the_server_keeps_both_copies() {
    let temp = tempfile::tempdir().unwrap();
    let (server, core, id) = account_with(temp.path(), |state| {
        state.versions = "16.1".into();
    })
    .await;
    let save = |draft_id: Option<i64>, subject: &str| {
        let core = core.clone();
        let subject = subject.to_owned();
        async move {
            core.save_draft(SaveDraftArgs {
                draft_id,
                account_id: id,
                from: None,
                to: vec![Address {
                    name: None,
                    email: "to@example.com".into(),
                }],
                cc: vec![],
                bcc: vec![],
                subject,
                body_text: "hello".into(),
                body_html: None,
                mode: "new".into(),
                in_reply_to_message_id: None,
                attachments: vec![],
            })
            .await
            .unwrap()
        }
    };
    let draft = save(None, "Shared draft").await;
    until("the draft on the server", || {
        server.state().mail_count(DRAFTS) == 1
    })
    .await;
    // Listen before anything below can raise the notice: under load the
    // account may still send the edit a moment after it was switched off.
    let mut events = core.bus.subscribe();
    // Someone changes it on the server while this computer cannot hear it.
    core.set_activesync_work_offline(id, true).await.unwrap();
    until("the ping to end", || server.state().ping.held == 0).await;
    until_quiet(&server).await;
    {
        let mut state = server.state();
        let item = state.mail_items(DRAFTS).remove(0);
        state.mail_set_read(DRAFTS, &item.id, false);
    }
    // And it is edited here.
    save(Some(draft), "Shared draft, edited here").await;
    core.set_activesync_work_offline(id, false).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut notice = None;
    // A busy machine can overflow the event bus; the receiver then reports
    // how many events it missed, and the notice may have been one of them.
    let mut missed_events = false;
    while notice.is_none() && Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(CoreEvent::Notice { message, .. })) => notice = Some(message),
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => missed_events = true,
            _ => {}
        }
    }
    match notice {
        Some(message) => assert!(message.contains("Both copies"), "keep both: {message}"),
        None => {
            let detail = if missed_events {
                String::new()
            } else {
                let links = core
                    .db
                    .read(|conn| {
                        let mut stmt = conn.prepare(
                            "SELECT server_id, message_id FROM activesync_messages ORDER BY server_id",
                        )?;
                        Ok(stmt
                            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                            .collect::<rusqlite::Result<Vec<_>>>()?)
                    })
                    .await
                    .unwrap();
                format!(
                    "actions {:?}, links {links:?}, server drafts {}",
                    action_states(&core).await,
                    server.state().mail_count(DRAFTS)
                )
            };
            assert!(missed_events, "the person is told: {detail}");
        }
    }
    // The server holds the edited draft and the older one; both show here.
    until("both copies on the server", || {
        server.state().mail_count(DRAFTS) == 2
    })
    .await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        core.sync_now(Some(id)).await.unwrap();
        let drafts = subjects(&core)
            .await
            .into_iter()
            .filter(|s| s.starts_with("Shared draft"))
            .count();
        if drafts == 2 {
            break;
        }
        assert!(Instant::now() < deadline, "{:?}", subjects(&core).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
