use super::*;
use crate::exchange::client::StaticToken;
use crate::exchange::settings::{ExchangeCloud, ExchangeSettings};
use crate::exchange::testing::{FakeServer, Reply, Request};
use std::sync::{Arc, Mutex};

fn client_for(server: &FakeServer) -> GraphMail {
    let settings = ExchangeSettings {
        enabled: true,
        client_id: "facd6cff-a294-4415-b59f-c5b01937d7bd".into(),
        cloud: ExchangeCloud::Custom,
        custom_login_url: server.url(),
        custom_graph_url: format!("{}/graph", server.url()),
        ..ExchangeSettings::default()
    };
    GraphMail::new(&settings, Arc::new(StaticToken("TOKEN")))
        .unwrap()
        .with_retry_cap(std::time::Duration::from_millis(5))
}

const BASE: &str = "/graph/v1.0/me/todo/lists";

fn utc(text: &str) -> i64 {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

fn body_of(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or(Value::Null)
}

#[test]
fn a_task_is_read_with_its_zones_html_body_and_importance() {
    let task = parse_task(&json!({
        "id": "t1",
        "@odata.etag": "W/\"abc\"",
        "title": "Plan",
        "status": "inProgress",
        "importance": "high",
        "body": {"content": "<div>one<br>two &amp; three</div>", "contentType": "html"},
        "dueDateTime": {"dateTime": "2026-12-05T00:00:00.0000000", "timeZone": "UTC"},
        "completedDateTime": {"dateTime": "2026-12-01T08:30:00.0000000", "timeZone": "UTC"},
        "lastModifiedDateTime": "2026-12-02T10:11:12.1234567Z",
    }))
    .unwrap();
    assert_eq!(task.etag.as_deref(), Some("W/\"abc\""));
    assert_eq!(task.status, RemoteStatus::InProgress);
    assert_eq!(task.importance, Some(Importance::High));
    assert_eq!(task.notes, "one\ntwo & three");
    assert_eq!(task.due, Some(utc("2026-12-05T00:00:00")));
    assert_eq!(task.completed_at, Some(utc("2026-12-01T08:30:00")));
    assert_eq!(task.updated_at, Some(utc("2026-12-02T10:11:12") + 123));
    assert!(task.checklist.is_none());
    // A due date in a named zone is converted with the zone table.
    let madrid = parse_zoned(
        &json!({"dateTime": "2026-07-01T00:00:00.0000000", "timeZone": "Europe/Madrid"}),
    );
    assert_eq!(madrid, Some(utc("2026-06-30T22:00:00")));
    // An unknown zone is read as UTC.
    let unknown =
        parse_zoned(&json!({"dateTime": "2026-07-01T00:00:00.0000000", "timeZone": "Mars/Base"}));
    assert_eq!(unknown, Some(utc("2026-07-01T00:00:00")));
}

#[tokio::test]
async fn lists_and_a_delta_pull_read_tasks_pages_removals_and_checklists() {
    let seen_base = Arc::new(Mutex::new(String::new()));
    let base = seen_base.clone();
    let server = FakeServer::start(move |request| {
        let host = base.lock().unwrap().clone();
        let path = request.path.as_str();
        if path == BASE {
            return Reply::json(
                200,
                r#"{"value":[{"id":"L1","displayName":"Tasks"},{"id":"L2","displayName":"Work"}]}"#,
            );
        }
        if path == format!("{BASE}/L1/tasks/delta") {
            if request.query.contains("page=2") {
                return Reply::json(
                    200,
                    &format!(
                        r#"{{"value":[{{"id":"t2","@removed":{{"reason":"deleted"}}}}],
                            "@odata.deltaLink":"{host}{BASE}/L1/tasks/delta?$deltatoken=D1"}}"#
                    ),
                );
            }
            if request.query.contains("deltatoken=OLD") {
                return Reply::empty(410);
            }
            if request.query.contains("deltatoken=D1") {
                return Reply::json(
                    200,
                    &format!(
                        r#"{{"value":[],"@odata.deltaLink":"{host}{BASE}/L1/tasks/delta?$deltatoken=D2"}}"#
                    ),
                );
            }
            return Reply::json(
                200,
                &format!(
                    r#"{{"value":[{{"id":"t1","title":"Milk","status":"notStarted","importance":"normal"}}],
                        "@odata.nextLink":"{host}{BASE}/L1/tasks/delta?page=2"}}"#
                ),
            );
        }
        if path == format!("{BASE}/L1/tasks/t1/checklistItems") {
            return Reply::json(
                200,
                r#"{"value":[{"id":"c1","displayName":"oat","isChecked":true},{"id":"c2","displayName":"soy","isChecked":false}]}"#,
            );
        }
        Reply::empty(404)
    })
    .await;
    *seen_base.lock().unwrap() = server.url();
    let client = client_for(&server);

    let lists = client.lists().await.unwrap();
    assert_eq!(
        lists,
        vec![
            RemoteList {
                id: "L1".into(),
                name: "Tasks".into()
            },
            RemoteList {
                id: "L2".into(),
                name: "Work".into()
            },
        ]
    );

    let pulled = client.pull("L1", None).await.unwrap();
    assert!(pulled.full);
    assert_eq!(pulled.tasks.len(), 2);
    assert_eq!(pulled.tasks[0].title, "Milk");
    assert_eq!(
        pulled.tasks[0].checklist,
        Some(vec![(true, "oat".into()), (false, "soy".into())])
    );
    assert!(pulled.tasks[1].removed && pulled.tasks[1].checklist.is_none());
    let token = pulled.token.unwrap();
    assert!(token.contains("deltatoken=D1"));

    // The saved link is used as it is, and the answer is not a full list.
    let next = client.pull("L1", Some(&token)).await.unwrap();
    assert!(!next.full && next.tasks.is_empty());
    assert!(next.token.unwrap().contains("D2"));

    // An expired link starts over and says so.
    let expired = format!("{}{BASE}/L1/tasks/delta?$deltatoken=OLD", server.url());
    let restarted = client.pull("L1", Some(&expired)).await.unwrap();
    assert!(restarted.full);
    assert_eq!(restarted.tasks.len(), 2);

    // Every request was authorized and went to the configured host.
    assert!(
        server
            .requests()
            .iter()
            .all(|r| r.header("authorization") == Some("Bearer TOKEN"))
    );
}

#[tokio::test]
async fn a_link_that_leaves_the_graph_host_is_refused() {
    let server = FakeServer::start(|_| {
        Reply::json(
            200,
            r#"{"value":[],"@odata.nextLink":"https://evil.example/graph/v1.0/next"}"#,
        )
    })
    .await;
    let error = client_for(&server).pull("L1", None).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("leaves the Microsoft Graph host")
    );
}

#[tokio::test]
async fn a_new_task_an_edit_a_cleared_date_and_a_delete_are_sent_as_graph_expects() {
    let server = FakeServer::start(|request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", p) if p == format!("{BASE}/L1/tasks") => Reply::json(
                201,
                r#"{"id":"n1","@odata.etag":"W/\"1\"","title":"Report","status":"notStarted"}"#,
            ),
            ("PATCH", p) if p == format!("{BASE}/L1/tasks/n1") => Reply::json(
                200,
                r#"{"id":"n1","@odata.etag":"W/\"2\"","title":"Report v2","status":"completed"}"#,
            ),
            ("PATCH", p) if p == format!("{BASE}/L1/tasks/gone") => Reply::json(
                404,
                r#"{"error":{"code":"ErrorItemNotFound","message":"nope"}}"#,
            ),
            ("DELETE", p) if p == format!("{BASE}/L1/tasks/n1") => Reply::empty(204),
            ("DELETE", p) if p == format!("{BASE}/L1/tasks/gone") => Reply::json(
                404,
                r#"{"error":{"code":"ErrorItemNotFound","message":"nope"}}"#,
            ),
            _ => Reply::empty(500),
        }
    })
    .await;
    let client = client_for(&server);

    let task = RemoteTask {
        title: "Report".into(),
        notes: "draft".into(),
        importance: Some(Importance::High),
        due: Some(utc("2026-12-09T00:00:00")),
        ..RemoteTask::default()
    };
    let made = client.create("L1", &task).await.unwrap();
    assert_eq!(
        (made.id.as_str(), made.etag.as_deref()),
        ("n1", Some("W/\"1\""))
    );
    let sent = body_of(&server.requests()[0]);
    assert_eq!(sent["title"], "Report");
    assert_eq!(sent["importance"], "high");
    assert_eq!(sent["status"], "notStarted");
    assert_eq!(sent["body"]["content"], "draft");
    assert_eq!(
        sent["dueDateTime"]["dateTime"],
        "2026-12-09T00:00:00.0000000"
    );
    assert_eq!(sent["dueDateTime"]["timeZone"], "UTC");
    // A new task with no date does not mention it.
    assert!(
        body_of(&server.requests()[0])
            .get("completedDateTime")
            .is_none()
    );

    // An edit that completes the task and clears the due date.
    let edited = RemoteTask {
        title: "Report v2".into(),
        status: RemoteStatus::Completed,
        completed_at: Some(utc("2026-12-02T09:00:00")),
        importance: Some(Importance::Normal),
        ..RemoteTask::default()
    };
    let Update::Done(done) = client.update("L1", "n1", None, &edited).await.unwrap() else {
        panic!("expected an update");
    };
    assert_eq!(done.etag.as_deref(), Some("W/\"2\""));
    let patch = body_of(&server.requests()[1]);
    assert_eq!(server.requests()[1].method, "PATCH");
    assert!(patch["dueDateTime"].is_null() && patch.get("dueDateTime").is_some());
    assert_eq!(patch["status"], "completed");
    assert_eq!(
        patch["completedDateTime"]["dateTime"],
        "2026-12-02T09:00:00.0000000"
    );

    // A task that no longer exists.
    assert_eq!(
        client.update("L1", "gone", None, &edited).await.unwrap(),
        Update::Gone
    );
    // Deleting one that is already gone is fine.
    client.delete("L1", "n1").await.unwrap();
    client.delete("L1", "gone").await.unwrap();
}

#[tokio::test]
async fn a_checklist_is_changed_in_place_extended_and_trimmed() {
    let items = Arc::new(Mutex::new(vec![
        ("c1".to_owned(), "oat".to_owned(), false),
        ("c2".to_owned(), "soy".to_owned(), false),
        ("c3".to_owned(), "extra".to_owned(), false),
    ]));
    let state = items.clone();
    let server = FakeServer::start(move |request| {
        let root = format!("{BASE}/L1/tasks/t1/checklistItems");
        let mut items = state.lock().unwrap();
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", p) if p == root => {
                let list: Vec<Value> = items
                    .iter()
                    .map(|(id, text, checked)| json!({"id": id, "displayName": text, "isChecked": checked}))
                    .collect();
                Reply::json(200, &json!({ "value": list }).to_string())
            }
            ("PATCH", p) if p.starts_with(&format!("{root}/")) => {
                let id = p.rsplit('/').next().unwrap();
                let body = body_of(request);
                if let Some(item) = items.iter_mut().find(|i| i.0 == id) {
                    item.1 = body["displayName"].as_str().unwrap().to_owned();
                    item.2 = body["isChecked"].as_bool().unwrap();
                }
                Reply::json(200, "{}")
            }
            ("POST", p) if p == root => {
                let body = body_of(request);
                let id = format!("c{}", items.len() + 10);
                items.push((
                    id,
                    body["displayName"].as_str().unwrap().to_owned(),
                    body["isChecked"].as_bool().unwrap(),
                ));
                Reply::json(201, "{}")
            }
            ("DELETE", p) if p.starts_with(&format!("{root}/")) => {
                let id = p.rsplit('/').next().unwrap().to_owned();
                items.retain(|i| i.0 != id);
                Reply::empty(204)
            }
            ("PATCH", p) if p == format!("{BASE}/L1/tasks/t1") => {
                Reply::json(200, r#"{"id":"t1","title":"T"}"#)
            }
            _ => Reply::empty(500),
        }
    })
    .await;
    let client = client_for(&server);
    let task = |items: Vec<(bool, &str)>| RemoteTask {
        title: "T".into(),
        checklist: Some(items.into_iter().map(|(d, t)| (d, t.to_owned())).collect()),
        ..RemoteTask::default()
    };

    // oat is ticked, soy stays, a third and fourth item replace "extra".
    client
        .update(
            "L1",
            "t1",
            None,
            &task(vec![
                (true, "oat"),
                (false, "soy"),
                (false, "rice"),
                (true, "tea"),
            ]),
        )
        .await
        .unwrap();
    let now: Vec<(String, bool)> = items
        .lock()
        .unwrap()
        .iter()
        .map(|i| (i.1.clone(), i.2))
        .collect();
    assert_eq!(
        now,
        vec![
            ("oat".into(), true),
            ("soy".into(), false),
            ("rice".into(), false),
            ("tea".into(), true)
        ]
    );
    // Shorter again: the extra items are deleted.
    client
        .update("L1", "t1", None, &task(vec![(true, "oat")]))
        .await
        .unwrap();
    assert_eq!(items.lock().unwrap().len(), 1);
    // Equal items cause no change requests at all.
    let before = server.requests().len();
    client
        .update("L1", "t1", None, &task(vec![(true, "oat")]))
        .await
        .unwrap();
    let methods: Vec<String> = server.requests()[before..]
        .iter()
        .map(|r| r.method.clone())
        .collect();
    assert_eq!(methods, vec!["PATCH", "GET"]);
}

#[tokio::test]
async fn a_refused_permission_says_what_to_add() {
    let server = FakeServer::start(|_| {
        Reply::json(
            403,
            r#"{"error":{"code":"ErrorAccessDenied","message":"Access is denied."}}"#,
        )
    })
    .await;
    let error = client_for(&server).lists().await.unwrap_err();
    assert!(error.to_string().contains("Tasks.ReadWrite"), "{error}");
}
