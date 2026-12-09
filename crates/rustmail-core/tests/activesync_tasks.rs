//! Optional task sync of an ActiveSync account against the in-process fake
//! server: the task folders it offers, a pull (title, notes, due date, done
//! state, importance), changes and deletions on the server, a push of tasks
//! made, changed, completed and deleted here, the sync key after a push, a
//! repeating task that keeps its rule, and a refused change. Nothing here
//! contacts a real server.

#[path = "support/eas_server.rs"]
mod eas_server;

use eas_server::eas_server_tasks::{task, with_field, with_notes};
use eas_server::{EasServer, Folder, State};
use rustmail_core::Core;
use rustmail_core::accounts::secrets::DevelopmentFileCredentialStore;
use rustmail_core::activesync::wbxml::Node;
use rustmail_core::activesync::{ActiveSyncSettings, AddActiveSyncAccountArgs};
use rustmail_core::config::Paths;
use rustmail_core::models::SecretString;
use rustmail_core::tasks::{NewTask, Task, TaskFilter, TaskListChoice, TaskPatch};
use std::path::Path;
use std::sync::Arc;

const TASKS: &str = "20";
const ERRANDS: &str = "21";

fn server_state() -> State {
    let mut state = State::new();
    state.folders.push(Folder::new(TASKS, "0", "Tasks", 7));
    state.folders.push(Folder::new(ERRANDS, "0", "Errands", 15));
    state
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

/// A started core with one account, the list "Tasks" turned on and synced.
async fn account_with_list(temp: &Path, server: &EasServer) -> (Core, i64) {
    let core = start(temp).await;
    let account = core.add_activesync_account(args(server)).await.unwrap();
    let list = TaskListChoice {
        url: TASKS.into(),
        name: "Tasks".into(),
    };
    core.task_remote_set(account.id, Some(list), None)
        .await
        .unwrap();
    (core, account.id)
}

async fn all_tasks(core: &Core) -> Vec<Task> {
    core.task_list(TaskFilter {
        include_done: true,
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn by_title(core: &Core, title: &str) -> Option<Task> {
    all_tasks(core)
        .await
        .into_iter()
        .find(|task| task.title == title)
}

async fn last_error(core: &Core) -> Option<String> {
    core.task_remote_accounts().await.unwrap()[0]
        .last_error
        .clone()
}

fn server_subjects(server: &EasServer, folder: &str) -> Vec<String> {
    server
        .state()
        .contacts
        .items(folder)
        .iter()
        .filter_map(|item| item.data.child_text("Tasks", "Subject").map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn the_task_folders_of_the_server_are_offered_and_tasks_sync_both_ways() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start_with(server_state()).await;
    {
        let mut state = server.state();
        let rent = with_notes(
            with_field(
                with_field(task("Pay rent"), "Importance", "2"),
                "UtcDueDate",
                "2026-12-10T00:00:00.000Z",
            ),
            "By bank transfer",
        );
        state.contacts.add(TASKS, "t1", rent);
        state.contacts.add(
            TASKS,
            "t2",
            with_field(
                with_field(task("Old chore"), "Complete", "1"),
                "DateCompleted",
                "2026-12-01T09:00:00.000Z",
            ),
        );
        state.contacts.add(ERRANDS, "e1", task("Buy bread"));
    }
    let core = start(temp.path()).await;
    let account = core.add_activesync_account(args(&server)).await.unwrap().id;

    // The account is offered, nothing is on yet, and both task folders show.
    let accounts = core.task_remote_accounts().await.unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].provider, "activesync");
    assert!(!accounts[0].enabled);
    let mut names: Vec<String> = core
        .task_remote_lists(account)
        .await
        .unwrap()
        .into_iter()
        .map(|list| list.name)
        .collect();
    names.sort();
    assert_eq!(names, ["Errands", "Tasks"]);

    // Turning "Tasks" on makes a project and pulls its tasks.
    core.task_remote_set(
        account,
        Some(TaskListChoice {
            url: TASKS.into(),
            name: "Tasks".into(),
        }),
        None,
    )
    .await
    .unwrap();
    let rent = by_title(&core, "Pay rent").await.expect("pulled");
    assert_eq!(rent.description, "By bank transfer");
    assert_eq!(rent.priority, 3);
    assert!(rent.due_at.is_some() && rent.completed_at.is_none());
    let chore = by_title(&core, "Old chore").await.expect("pulled");
    assert!(chore.completed_at.is_some());
    assert!(by_title(&core, "Buy bread").await.is_none());
    assert_eq!(last_error(&core).await, None);
    assert_eq!(rent.project_id, chore.project_id);

    // The server changes one task and removes another.
    {
        let mut state = server.state();
        state.contacts.change(
            TASKS,
            "t1",
            with_notes(
                with_field(task("Pay the rent"), "Importance", "1"),
                "Done by card",
            ),
        );
        state.contacts.delete(TASKS, "t2");
    }
    core.task_remote_now().await;
    let rent = by_title(&core, "Pay the rent").await.expect("changed");
    assert_eq!(rent.description, "Done by card");
    assert!(by_title(&core, "Old chore").await.is_none());

    // A task made here goes up (new, with a client id), then its change, its
    // completion and its deletion.
    let made = core
        .task_create(NewTask {
            project_id: rent.project_id,
            title: "Made here".into(),
            description: "from Rustmail".into(),
            priority: 3,
            due_at: Some(1_800_000_000_000),
            ..Default::default()
        })
        .await
        .unwrap();
    core.task_remote_now().await;
    assert!(server_subjects(&server, TASKS).contains(&"Made here".to_owned()));
    {
        let state = server.state();
        let received = state.contacts.received(TASKS);
        let add = received.iter().find(|r| r.kind == "Add").unwrap();
        let data = add.data.as_ref().unwrap();
        assert_eq!(data.child_text("Tasks", "Importance"), Some("2"));
        assert_eq!(data.child_text("Tasks", "Complete"), Some("0"));
        assert!(data.child("Tasks", "UtcDueDate").is_some());
        for never in ["ReminderSet", "Categories", "Recurrence"] {
            assert!(data.child("Tasks", never).is_none(), "{never}");
        }
    }
    core.task_update(
        made.id,
        TaskPatch {
            title: Some("Made here, renamed".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    core.task_remote_now().await;
    assert!(server_subjects(&server, TASKS).contains(&"Made here, renamed".to_owned()));
    core.task_complete(made.id).await.unwrap();
    core.task_remote_now().await;
    {
        let state = server.state();
        let item = state
            .contacts
            .items(TASKS)
            .into_iter()
            .find(|item| item.data.child_text("Tasks", "Subject") == Some("Made here, renamed"))
            .unwrap();
        assert_eq!(item.data.child_text("Tasks", "Complete"), Some("1"));
        assert!(item.data.child("Tasks", "DateCompleted").is_some());
    }
    core.task_delete(made.id).await.unwrap();
    core.task_remote_now().await;
    assert!(!server_subjects(&server, TASKS).contains(&"Made here, renamed".to_owned()));

    // The keys: one start from "0" only, and no cycle failed.
    assert_eq!(last_error(&core).await, None);
    let state = server.state();
    let zero_starts = state.contacts.books[TASKS]
        .keys_seen
        .iter()
        .filter(|key| key.as_str() == "0")
        .count();
    assert_eq!(
        zero_starts, 1,
        "{:?}",
        state.contacts.books[TASKS].keys_seen
    );
}

#[tokio::test]
async fn a_repeating_task_keeps_its_rule_when_it_is_edited_here() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start_with(server_state()).await;
    let recurrence = Node::el("Tasks", "Recurrence")
        .with(Node::text("Tasks", "Type", "1"))
        .with(Node::text("Tasks", "Interval", "1"));
    {
        let mut state = server.state();
        let mut weekly = task("Water plants");
        weekly.push(recurrence);
        state.contacts.add(TASKS, "r1", weekly);
    }
    let (core, _) = account_with_list(temp.path(), &server).await;
    let plants = by_title(&core, "Water plants").await.expect("pulled");

    core.task_update(
        plants.id,
        TaskPatch {
            title: Some("Water the plants".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    core.task_remote_now().await;

    let state = server.state();
    let items = state.contacts.items(TASKS);
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].data.child_text("Tasks", "Subject"),
        Some("Water the plants")
    );
    assert!(
        items[0].data.child("Tasks", "Recurrence").is_some(),
        "the server's repeat rule must stay"
    );
    let received = state.contacts.received(TASKS);
    let change = received.iter().find(|r| r.kind == "Change").unwrap();
    assert!(
        change
            .data
            .as_ref()
            .unwrap()
            .child("Tasks", "Recurrence")
            .is_none(),
        "the change never mentions the rule"
    );
}

#[tokio::test]
async fn a_change_the_server_refuses_as_a_conflict_is_kept_and_explained() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start_with(server_state()).await;
    server
        .state()
        .contacts
        .add(TASKS, "t1", task("Shared task"));
    let (core, _) = account_with_list(temp.path(), &server).await;
    let shared = by_title(&core, "Shared task").await.expect("pulled");

    server
        .state()
        .contacts
        .books
        .get_mut(TASKS)
        .unwrap()
        .refuse_change = Some("7".into());
    core.task_update(
        shared.id,
        TaskPatch {
            title: Some("Edited here".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    core.task_remote_now().await;

    // The edit stays here, the error says what happened in words, and the
    // next cycle sends it again.
    assert!(by_title(&core, "Edited here").await.is_some());
    let error = last_error(&core).await.expect("an error is shown");
    assert!(
        error.contains("status 7") && error.contains("server's copy wins"),
        "{error}"
    );
    core.task_remote_now().await;
    assert!(server_subjects(&server, TASKS).contains(&"Edited here".to_owned()));
    assert_eq!(last_error(&core).await, None);
}

#[tokio::test]
async fn a_key_the_server_forgot_starts_the_folder_again_without_duplicates() {
    let temp = tempfile::tempdir().unwrap();
    let server = EasServer::start_with(server_state()).await;
    server.state().contacts.add(TASKS, "t1", task("One"));
    server.state().contacts.add(TASKS, "t2", task("Two"));
    let (core, _) = account_with_list(temp.path(), &server).await;
    assert_eq!(all_tasks(&core).await.len(), 2);

    {
        let mut state = server.state();
        state
            .contacts
            .books
            .get_mut(TASKS)
            .unwrap()
            .invalid_key_once = true;
        state.contacts.delete(TASKS, "t2");
    }
    core.task_remote_now().await;
    let titles: Vec<String> = all_tasks(&core)
        .await
        .into_iter()
        .map(|task| task.title)
        .collect();
    // A full read: "One" stays once, "Two" is gone with the server copy.
    assert_eq!(titles, ["One"]);
    assert_eq!(last_error(&core).await, None);
}
