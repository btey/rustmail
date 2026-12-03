//! Optional CalDAV task sync through the account's own CalDAV loop, against an
//! in-process CalDAV server on the loopback address: the Core calls the
//! settings use (accounts, lists, turning it on and off), a pull of a server
//! task, and a push of a local one. Nothing leaves the machine.

use rustmail_core::Core;
use rustmail_core::accounts::secrets::{CredentialStoreHandle, DevelopmentFileCredentialStore};
use rustmail_core::config::Paths;
use rustmail_core::models::{
    AddPasswordAccountArgs, ConnectCalendarArgs, LocalFormat, MailConnectionSettings, MailProtocol,
};
use rustmail_core::tasks::{NewTask, TaskFilter, TaskListChoice};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PATH: &str = "/cal/me/tasks/";

#[derive(Default)]
struct Dav {
    /// path -> (etag, body)
    resources: BTreeMap<String, (String, String)>,
    version: u64,
    etags: u64,
    /// "METHOD path" of every request.
    log: Vec<String>,
}

type Shared = Arc<Mutex<Dav>>;

fn xml(body: &str) -> (u16, String, String) {
    (
        207,
        String::new(),
        format!(
            "<d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\" \
             xmlns:cs=\"http://calendarserver.org/ns/\">{body}</d:multistatus>"
        ),
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn handle(
    shared: &Shared,
    method: &str,
    path: &str,
    headers: &BTreeMap<String, String>,
    body: &str,
) -> (u16, String, String) {
    let mut dav = shared.lock().unwrap();
    dav.log.push(format!("{method} {path}"));
    let version = dav.version;
    match method {
        "PROPFIND" => xml(&format!(
            "<d:response><d:href>{PATH}</d:href><d:propstat><d:prop>\
             <d:resourcetype><d:collection/><c:calendar/></d:resourcetype>\
             <d:displayname>Tasks</d:displayname>\
             <c:supported-calendar-component-set><c:comp name=\"VEVENT\"/><c:comp name=\"VTODO\"/>\
             </c:supported-calendar-component-set>\
             <cs:getctag>c{version}</cs:getctag><d:sync-token>tok-{version}</d:sync-token>\
             </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
        )),
        // No sync tokens: every pull lists the collection.
        "REPORT" if body.contains("sync-collection") => (
            409,
            String::new(),
            "<d:error xmlns:d=\"DAV:\"><d:valid-sync-token/></d:error>".into(),
        ),
        "REPORT" if body.contains("calendar-query") => {
            let mut out = String::new();
            if body.contains("name=\"VTODO\"") {
                for (href, (etag, _)) in &dav.resources {
                    out.push_str(&format!(
                        "<d:response><d:href>{href}</d:href><d:propstat><d:prop>\
                         <d:getetag>{etag}</d:getetag></d:prop>\
                         <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
                    ));
                }
            }
            xml(&out)
        }
        "REPORT" if body.contains("calendar-multiget") => {
            let mut out = String::new();
            for href in body.split("<d:href>").skip(1) {
                let href = href.split("</d:href>").next().unwrap_or_default();
                if let Some((etag, data)) = dav.resources.get(href) {
                    out.push_str(&format!(
                        "<d:response><d:href>{href}</d:href><d:propstat><d:prop>\
                         <d:getetag>{etag}</d:getetag><c:calendar-data>{}</c:calendar-data>\
                         </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                        escape(data)
                    ));
                }
            }
            xml(&out)
        }
        "PUT" => {
            let existing = dav.resources.get(path).map(|(etag, _)| etag.clone());
            if let Some(wanted) = headers.get("if-match")
                && existing.as_ref() != Some(wanted)
            {
                return (412, String::new(), String::new());
            }
            if headers.get("if-none-match").map(String::as_str) == Some("*") && existing.is_some() {
                return (412, String::new(), String::new());
            }
            dav.etags += 1;
            dav.version += 1;
            let etag = format!("\"e{}\"", dav.etags);
            dav.resources
                .insert(path.to_owned(), (etag.clone(), body.to_owned()));
            (
                if existing.is_some() { 204 } else { 201 },
                format!("ETag: {etag}\r\n"),
                String::new(),
            )
        }
        "DELETE" => match dav.resources.get(path).map(|(etag, _)| etag.clone()) {
            None => (404, String::new(), String::new()),
            Some(etag)
                if headers
                    .get("if-match")
                    .is_some_and(|wanted| *wanted != etag) =>
            {
                (412, String::new(), String::new())
            }
            Some(_) => {
                dav.resources.remove(path);
                dav.version += 1;
                (204, String::new(), String::new())
            }
        },
        "GET" | "HEAD" => match dav.resources.get(path) {
            Some((etag, data)) => (
                200,
                format!("ETag: {etag}\r\n"),
                if method == "GET" {
                    data.clone()
                } else {
                    String::new()
                },
            ),
            None => (404, String::new(), String::new()),
        },
        _ => (405, String::new(), String::new()),
    }
}

async fn serve(shared: Shared) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let shared = shared.clone();
            tokio::spawn(async move {
                let mut data = Vec::new();
                let mut buf = [0u8; 8192];
                let head_end = loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if let Some(p) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p;
                    }
                };
                let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
                let mut lines = head.split("\r\n");
                let mut first = lines.next().unwrap().split_whitespace();
                let method = first.next().unwrap().to_owned();
                let target = first.next().unwrap().to_owned();
                let headers: BTreeMap<String, String> = lines
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
                    .collect();
                let length = headers
                    .get("content-length")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = data[head_end + 4..].to_vec();
                while body.len() < length {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&buf[..n]);
                }
                let body = String::from_utf8_lossy(&body).into_owned();
                let (status, extra, payload) = handle(&shared, &method, &target, &headers, &body);
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: application/xml\r\n\
                     {extra}Connection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(payload.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    base
}

async fn until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..400 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

fn todo(uid: &str, summary: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:{uid}\r\nSUMMARY:{summary}\r\n\
         STATUS:NEEDS-ACTION\r\nEND:VTODO\r\nEND:VCALENDAR\r\n"
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tasks_of_a_caldav_list_sync_both_ways_through_the_account_loop() {
    let temp = tempfile::tempdir().unwrap();
    let store: CredentialStoreHandle = Arc::new(DevelopmentFileCredentialStore::new(
        temp.path().join("credentials.json"),
    ));
    let core =
        Core::start_mail_ui_with_credentials(Paths::for_tests(&temp.path().join("profile")), store)
            .await
            .unwrap();

    // Any mail account carries the CalDAV connection; a Local one needs no server.
    let maildir = temp.path().join("maildir");
    for sub in ["cur", "new", "tmp"] {
        std::fs::create_dir_all(maildir.join(sub)).unwrap();
    }
    let account = core
        .add_account_password(AddPasswordAccountArgs {
            email: "me@example.org".into(),
            display_name: None,
            username: String::new(),
            password: String::new(),
            mail_protocol: MailProtocol::Local,
            jmap_url: String::new(),
            imap_host: String::new(),
            imap_port: 0,
            smtp_host: String::new(),
            smtp_port: 0,
            connection: MailConnectionSettings {
                local_path: maildir.to_string_lossy().into_owned(),
                local_format: LocalFormat::Maildir,
                ..Default::default()
            },
            smtp_password: None,
            client_key_pem: None,
        })
        .await
        .unwrap()
        .id;

    let dav: Shared = Arc::new(Mutex::new(Dav::default()));
    dav.lock().unwrap().resources.insert(
        format!("{PATH}server-1.ics"),
        ("\"s1\"".into(), todo("server-1", "From the server")),
    );
    let base = serve(dav.clone()).await;
    let url = format!("{base}{PATH}");

    // Before a CalDAV connection there is nothing to choose from.
    assert!(core.task_sync_accounts().await.unwrap().is_empty());
    core.connect_calendar(ConnectCalendarArgs {
        account_id: account,
        kind: "generic".into(),
        url: Some(url.clone()),
        username: Some("me".into()),
        password: Some("secret".into()),
    })
    .await
    .unwrap();

    let accounts = core.task_sync_accounts().await.unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].account_id, account);
    assert!(!accounts[0].enabled);

    let lists = core.task_sync_lists(account).await.unwrap();
    assert_eq!(
        lists,
        [TaskListChoice {
            url: url.clone(),
            name: "Tasks".into()
        }]
    );
    // A list on another host is refused: the credentials belong to this server.
    let elsewhere = core
        .task_sync_set(
            account,
            Some(TaskListChoice {
                url: "http://127.0.0.2:9/other/".into(),
                name: "Other".into(),
            }),
        )
        .await;
    assert!(elsewhere.is_err());

    let info = core
        .task_sync_set(account, Some(lists[0].clone()))
        .await
        .unwrap();
    assert!(info.enabled);
    assert_eq!(info.collection_name, "Tasks");

    // Pull: the server's task arrives in the new project.
    let everything = || TaskFilter {
        include_done: true,
        ..Default::default()
    };
    until("the server task to arrive", || async {
        core.task_list(everything())
            .await
            .unwrap()
            .iter()
            .any(|task| task.title == "From the server")
    })
    .await;
    let project = core
        .task_list(everything())
        .await
        .unwrap()
        .into_iter()
        .find(|task| task.title == "From the server")
        .unwrap()
        .project_id;

    // Push: a task made here goes up without anyone asking for it.
    let made = core
        .task_create(NewTask {
            project_id: project,
            title: "Made here".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    until("the new task to reach the server", || async {
        dav.lock()
            .unwrap()
            .resources
            .values()
            .any(|(_, body)| body.contains("SUMMARY:Made here"))
    })
    .await;
    assert!(
        dav.lock()
            .unwrap()
            .log
            .iter()
            .any(|l| l.starts_with("PUT ")),
        "{:?}",
        dav.lock().unwrap().log
    );

    // Deleting it here deletes it there.
    core.task_delete(made.id).await.unwrap();
    until("the delete to reach the server", || async {
        !dav.lock()
            .unwrap()
            .resources
            .values()
            .any(|(_, body)| body.contains("SUMMARY:Made here"))
    })
    .await;

    // Off: the state is kept, and later changes stay here.
    let off = core.task_sync_set(account, None).await.unwrap();
    assert!(!off.enabled);
    let accounts = core.task_sync_accounts().await.unwrap();
    assert!(!accounts[0].enabled);
    assert!(accounts[0].last_synced_at.is_some());
}
