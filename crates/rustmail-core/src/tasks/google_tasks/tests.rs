use super::*;
use crate::exchange::client::StaticToken;
use crate::exchange::testing::{FakeServer, Reply, Request};
use std::sync::Mutex;

fn client_for(server: &FakeServer) -> GoogleTasks {
    GoogleTasks::new(
        &format!("{}/tasks/v1", server.url()),
        Arc::new(StaticToken("TOKEN")),
    )
    .unwrap()
    .with_retry_cap(Duration::from_millis(5))
}

fn utc(text: &str) -> i64 {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

fn body_of(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or(Value::Null)
}

#[tokio::test]
async fn lists_are_paged_and_tasks_are_read_with_deletions_and_a_next_token() {
    let server = FakeServer::start(|request| {
        let path = request.path.as_str();
        if path == "/tasks/v1/users/@me/lists" {
            return if request.query.contains("pageToken=P2") {
                Reply::json(200, r#"{"items":[{"id":"L2","title":"Work"}]}"#)
            } else {
                Reply::json(
                    200,
                    r#"{"items":[{"id":"L1","title":"My Tasks"}],"nextPageToken":"P2"}"#,
                )
            };
        }
        if path == "/tasks/v1/lists/L1/tasks" {
            return if request.query.contains("pageToken=P2") {
                Reply::json(
                    200,
                    r#"{"items":[{"id":"t2","deleted":true,"updated":"2026-12-03T10:00:00.000Z"}]}"#,
                )
            } else {
                Reply::json(
                    200,
                    r#"{"items":[
                        {"id":"t1","etag":"\"E1\"","title":"Milk","notes":"two litres","status":"needsAction",
                         "due":"2026-12-05T00:00:00.000Z","updated":"2026-12-02T09:00:00.000Z"},
                        {"id":"t3","etag":"\"E3\"","title":"Done","status":"completed",
                         "completed":"2026-12-01T08:00:00.000Z","updated":"2026-12-01T08:00:00.000Z"}],
                       "nextPageToken":"P2"}"#,
                )
            };
        }
        Reply::empty(404)
    })
    .await;
    let client = client_for(&server);

    let lists = client.lists().await.unwrap();
    assert_eq!(
        lists.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(),
        ["My Tasks", "Work"]
    );

    let pulled = client.pull("L1", None).await.unwrap();
    assert!(pulled.full);
    assert_eq!(pulled.tasks.len(), 3);
    let milk = &pulled.tasks[0];
    assert_eq!(milk.etag.as_deref(), Some("\"E1\""));
    assert_eq!(milk.notes, "two litres");
    assert_eq!(milk.due, Some(utc("2026-12-05T00:00:00")));
    assert_eq!(milk.importance, None);
    assert_eq!(pulled.tasks[1].status, RemoteStatus::Completed);
    assert_eq!(
        pulled.tasks[1].completed_at,
        Some(utc("2026-12-01T08:00:00"))
    );
    assert!(pulled.tasks[2].removed);
    // The next pull starts at the newest change seen.
    assert_eq!(pulled.token.as_deref(), Some("2026-12-03T10:00:00.000Z"));

    // A first pull asks for everything but deleted tasks; a later one asks for
    // changes since the token, deleted ones included.
    let first = &server.requests()[2];
    assert!(first.query.contains("showCompleted=true") && first.query.contains("showHidden=true"));
    assert!(!first.query.contains("showDeleted") && !first.query.contains("updatedMin"));
    let next = client.pull("L1", pulled.token.as_deref()).await.unwrap();
    assert!(!next.full);
    let later = server
        .requests()
        .into_iter()
        .rev()
        .find(|r| r.query.contains("updatedMin"))
        .unwrap();
    assert!(later.query.contains("showDeleted=true"));
    assert!(
        later
            .query
            .contains("updatedMin=2026-12-03T10%3A00%3A00.000Z")
    );
    assert!(
        server
            .requests()
            .iter()
            .all(|r| r.header("authorization") == Some("Bearer TOKEN"))
    );
}

#[tokio::test]
async fn an_empty_list_still_gets_a_token_for_the_next_pull() {
    let server = FakeServer::start(|_| Reply::json(200, "{}")).await;
    let pulled = client_for(&server).pull("L1", None).await.unwrap();
    assert!(pulled.tasks.is_empty() && pulled.full);
    assert!(pulled.token.unwrap().ends_with(".000Z"));
}

#[tokio::test]
async fn a_refused_time_starts_over_with_a_full_read() {
    let calls = Arc::new(Mutex::new(0));
    let counter = calls.clone();
    let server = FakeServer::start(move |request| {
        *counter.lock().unwrap() += 1;
        if request.query.contains("updatedMin") {
            Reply::json(400, r#"{"error":{"message":"Invalid updatedMin"}}"#)
        } else {
            Reply::json(
                200,
                r#"{"items":[{"id":"t1","title":"A","updated":"2026-12-02T09:00:00.000Z"}]}"#,
            )
        }
    })
    .await;
    let pulled = client_for(&server)
        .pull("L1", Some("garbage"))
        .await
        .unwrap();
    assert!(pulled.full);
    assert_eq!(pulled.tasks.len(), 1);
    assert_eq!(*calls.lock().unwrap(), 2);
}

#[tokio::test]
async fn a_task_is_made_changed_with_its_etag_and_deleted() {
    let server = FakeServer::start(|request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/tasks/v1/lists/L1/tasks") => Reply::json(
                200,
                r#"{"id":"n1","etag":"\"E1\"","title":"Report","status":"needsAction"}"#,
            ),
            ("PATCH", "/tasks/v1/lists/L1/tasks/n1") => {
                if request.header("if-match") == Some("\"E1\"") {
                    Reply::json(
                        200,
                        r#"{"id":"n1","etag":"\"E2\"","title":"Report v2","status":"completed"}"#,
                    )
                } else {
                    Reply::json(412, r#"{"error":{"message":"Precondition Failed"}}"#)
                }
            }
            ("PATCH", "/tasks/v1/lists/L1/tasks/gone") => Reply::json(404, r#"{"error":{}}"#),
            ("DELETE", "/tasks/v1/lists/L1/tasks/n1") => Reply::empty(204),
            ("DELETE", _) => Reply::json(404, r#"{"error":{}}"#),
            _ => Reply::empty(500),
        }
    })
    .await;
    let client = client_for(&server);
    let task = RemoteTask {
        title: "Report".into(),
        notes: "draft".into(),
        due: Some(utc("2026-12-09T17:30:00")),
        ..RemoteTask::default()
    };
    let made = client.create("L1", &task).await.unwrap();
    assert_eq!(
        (made.id.as_str(), made.etag.as_deref()),
        ("n1", Some("\"E1\""))
    );
    let sent = body_of(&server.requests()[0]);
    assert_eq!(sent["title"], "Report");
    assert_eq!(sent["status"], "needsAction");
    // Only the date goes up, as midnight UTC.
    assert_eq!(sent["due"], "2026-12-09T00:00:00.000Z");
    assert!(sent["completed"].is_null());

    let done = RemoteTask {
        title: "Report v2".into(),
        status: RemoteStatus::Completed,
        completed_at: Some(utc("2026-12-10T09:00:00")),
        ..RemoteTask::default()
    };
    let Update::Done(updated) = client
        .update("L1", "n1", Some("\"E1\""), &done)
        .await
        .unwrap()
    else {
        panic!("expected an update");
    };
    assert_eq!(updated.etag.as_deref(), Some("\"E2\""));
    let patch = &server.requests()[1];
    assert_eq!(patch.header("if-match"), Some("\"E1\""));
    let body = body_of(patch);
    assert_eq!(body["status"], "completed");
    assert_eq!(body["completed"], "2026-12-10T09:00:00.000Z");
    assert!(body["due"].is_null() && body.get("due").is_some());

    // A stale etag is a conflict; a missing task is gone.
    assert_eq!(
        client
            .update("L1", "n1", Some("\"OLD\""), &done)
            .await
            .unwrap(),
        Update::Conflict
    );
    assert_eq!(
        client.update("L1", "gone", None, &done).await.unwrap(),
        Update::Gone
    );
    client.delete("L1", "n1").await.unwrap();
    client.delete("L1", "gone").await.unwrap();
}

#[tokio::test]
async fn a_missing_permission_asks_for_consent_and_an_expired_token_is_refreshed_once() {
    let server = FakeServer::start(|_| {
        Reply::json(
            403,
            r#"{"error":{"code":403,"message":"Request had insufficient authentication scopes.",
                "errors":[{"reason":"insufficientPermissions"}]}}"#,
        )
    })
    .await;
    let error = client_for(&server).lists().await.unwrap_err();
    assert!(matches!(&error, CoreError::Auth(message) if message == CONSENT_NEEDED));

    struct Counting(Mutex<(u32, u32)>);
    #[async_trait]
    impl AccessTokenSource for Counting {
        async fn access_token(&self) -> Result<String> {
            self.0.lock().unwrap().0 += 1;
            Ok("T".into())
        }
        async fn invalidate(&self) {
            self.0.lock().unwrap().1 += 1;
        }
    }
    let rejecting = FakeServer::start(|_| Reply::empty(401)).await;
    let tokens = Arc::new(Counting(Mutex::new((0, 0))));
    let client =
        GoogleTasks::new(&format!("{}/tasks/v1", rejecting.url()), tokens.clone()).unwrap();
    assert!(matches!(client.lists().await, Err(CoreError::NeedsReauth)));
    // One retry with a fresh token, then the sign-in is reported.
    assert_eq!(*tokens.0.lock().unwrap(), (2, 1));
    assert_eq!(rejecting.requests().len(), 2);
}

#[tokio::test]
async fn a_throttled_request_is_tried_again() {
    let calls = Arc::new(Mutex::new(0));
    let counter = calls.clone();
    let server = FakeServer::start(move |_| {
        let mut count = counter.lock().unwrap();
        *count += 1;
        if *count == 1 {
            Reply::empty(429).with_header("Retry-After", "0")
        } else {
            Reply::json(200, r#"{"items":[]}"#)
        }
    })
    .await;
    assert!(client_for(&server).lists().await.unwrap().is_empty());
    assert_eq!(*calls.lock().unwrap(), 2);
}
