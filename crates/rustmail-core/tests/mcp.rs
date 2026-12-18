//! The local MCP server for agents: read-only, limited to what the user
//! granted, reachable from this computer only.

use rustmail_core::{
    Core,
    config::Paths,
    models::{AddPasswordAccountArgs, LocalFormat, MailConnectionSettings, MailProtocol, McpGrant},
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn message(subject: &str, id: &str, body: &str) -> String {
    format!(
        "From: Alice <alice@example.org>\r\nTo: me@example.org\r\nSubject: {subject}\r\nMessage-ID: <{id}@example.org>\r\nDate: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\n{body}\r\n"
    )
}

fn make_maildir(dir: &Path) {
    for sub in ["cur", "new", "tmp"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
}

fn args(path: &Path, format: LocalFormat) -> AddPasswordAccountArgs {
    AddPasswordAccountArgs {
        email: "me@example.org".into(),
        display_name: Some("Me".into()),
        username: String::new(),
        password: String::new(),
        mail_protocol: MailProtocol::Local,
        jmap_url: String::new(),
        imap_host: String::new(),
        imap_port: 0,
        smtp_host: String::new(),
        smtp_port: 0,
        connection: MailConnectionSettings {
            local_path: path.to_string_lossy().into_owned(),
            local_format: format,
            ..Default::default()
        },
        smtp_password: None,
        client_key_pem: None,
    }
}

async fn settle(core: &Core, account_id: i64) {
    // The first cycle starts on spawn; a second request waits for it to finish.
    core.sync_now(Some(account_id)).await.unwrap();
    core.sync_now(Some(account_id)).await.unwrap();
}

fn maildir_fixture(temp: &Path) -> PathBuf {
    let root = temp.join("Maildir");
    make_maildir(&root);
    std::fs::write(
        root.join("cur/1700000001.M1P1.host:2,S"),
        message("Read one", "r1", "already read"),
    )
    .unwrap();
    std::fs::write(
        root.join("new/1700000002.M2P1.host"),
        message("Fresh one", "n1", "brand new"),
    )
    .unwrap();
    // Maildir++ sub-folder.
    make_maildir(&root.join(".Projects.Alpha"));
    std::fs::write(
        root.join(".Projects.Alpha/cur/1700000003.M3P1.host:2,FS"),
        message("Alpha plan", "a1", "starred"),
    )
    .unwrap();
    root
}

async fn start(temp: &Path) -> Core {
    Core::start(Paths::for_tests(&temp.join("profile")))
        .await
        .unwrap()
}

/// A core with the fixture's account, and the server on a free port with
/// `grants`.
async fn serving(
    temp: &Path,
    grants: Vec<McpGrant>,
) -> (Core, i64, rustmail_core::mcp::McpHandle, String) {
    let root = maildir_fixture(temp);
    let core = start(temp).await;
    let account = core
        .add_account_password(args(&root, LocalFormat::Maildir))
        .await
        .unwrap();
    settle(&core, account.id).await;
    let mut settings = core.get_settings().await.unwrap();
    assert!(!settings.mcp_enabled, "off unless the user turns it on");
    assert!(core.mcp_start().await.unwrap().is_none());
    settings.mcp_enabled = true;
    settings.mcp_port = 0;
    settings.mcp_grants = grants
        .into_iter()
        .map(|g| McpGrant {
            account_id: if g.account_id == 0 {
                account.id
            } else {
                g.account_id
            },
            ..g
        })
        .collect();
    core.set_settings(settings).await.unwrap();
    let handle = core.mcp_start().await.unwrap().expect("enabled");
    let token = core.mcp_token().unwrap();
    (core, account.id, handle, token)
}

/// One request; the status line and the body.
async fn http(port: u16, method: &str, headers: &[(&str, String)], body: &str) -> (String, String) {
    let mut request = format!(
        "{method} /mcp HTTP/1.1\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    // A refused request may be answered before its body is read, which
    // the server then closes on.
    let _ = stream.write_all(request.as_bytes()).await;
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer).await;
    let answer = String::from_utf8(answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    (head.lines().next().unwrap().to_owned(), body.to_owned())
}

fn headers(port: u16, token: &str) -> Vec<(&'static str, String)> {
    vec![
        ("Host", format!("127.0.0.1:{port}")),
        ("Authorization", format!("Bearer {token}")),
    ]
}

/// A tool call as the agent sends it; the tool's text, and whether it failed.
async fn tool(port: u16, token: &str, name: &str, arguments: Value) -> (String, bool) {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments}});
    let (status, answer) = http(port, "POST", &headers(port, token), &body.to_string()).await;
    assert_eq!(status, "HTTP/1.1 200 OK");
    let answer: Value = serde_json::from_str(&answer).unwrap();
    let result = &answer["result"];
    (
        result["content"][0]["text"].as_str().unwrap().to_owned(),
        result["isError"].as_bool().unwrap(),
    )
}

fn all() -> Vec<McpGrant> {
    vec![McpGrant {
        account_id: 0,
        folders: vec![],
    }]
}

#[tokio::test]
async fn an_agent_with_the_whole_account_reads_folders_messages_and_text() {
    let temp = tempfile::tempdir().unwrap();
    let (_core, account, handle, token) = serving(temp.path(), all()).await;
    let port = handle.port;

    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    let (status, body) = http(port, "POST", &headers(port, &token), &init.to_string()).await;
    assert_eq!(status, "HTTP/1.1 200 OK");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["result"]["serverInfo"]["name"], "rustmail");

    // Every tool says it only reads.
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let (_, body) = http(port, "POST", &headers(port, &token), &list.to_string()).await;
    let body: Value = serde_json::from_str(&body).unwrap();
    let tools = body["result"]["tools"].as_array().unwrap();
    assert!(!tools.is_empty());
    assert!(
        tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true)
    );
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for forbidden in ["send", "delete", "move", "set", "create", "update"] {
        assert!(!names.iter().any(|n| n.contains(forbidden)), "{names:?}");
    }

    let (text, failed) = tool(port, &token, "list_accounts", json!({})).await;
    assert!(!failed && text.contains("me@example.org"), "{text}");
    let (text, _) = tool(port, &token, "list_folders", json!({"account_id": account})).await;
    let folders: Vec<Value> = serde_json::from_str(&text).unwrap();
    let inbox = folders.iter().find(|f| f["role"] == "inbox").unwrap()["folder_id"]
        .as_i64()
        .unwrap();
    let (text, failed) = tool(
        port,
        &token,
        "list_messages",
        json!({"account_id": account, "folder_id": inbox}),
    )
    .await;
    assert!(
        !failed && text.contains("Fresh one") && text.contains("untrusted"),
        "{text}"
    );
    let id = text
        .lines()
        .find_map(|line| serde_json::from_str::<Vec<Value>>(line).ok())
        .unwrap()
        .iter()
        .find(|m| m["subject"] == "Fresh one")
        .unwrap()["message_id"]
        .as_i64()
        .unwrap();
    let (text, failed) = tool(port, &token, "read_message", json!({"message_id": id})).await;
    assert!(
        !failed && text.contains("brand new") && text.contains("alice@example.org"),
        "{text}"
    );
}

#[tokio::test]
async fn a_folder_grant_hides_the_other_folders_and_their_messages() {
    let temp = tempfile::tempdir().unwrap();
    let grants = vec![McpGrant {
        account_id: 0,
        folders: vec!["INBOX".into()],
    }];
    let (core, account, handle, token) = serving(temp.path(), grants).await;
    let port = handle.port;
    let (text, _) = tool(port, &token, "list_folders", json!({"account_id": account})).await;
    assert!(text.contains("INBOX") && !text.contains("Alpha"), "{text}");

    let all_folders = core.list_folders(Some(account)).await.unwrap();
    let alpha = all_folders
        .iter()
        .find(|f| f.display_name.contains("Alpha"))
        .unwrap()
        .id;
    let (text, failed) = tool(
        port,
        &token,
        "list_messages",
        json!({"account_id": account, "folder_id": alpha}),
    )
    .await;
    assert!(failed && text.contains("not shared"), "{text}");
    let hidden: i64 = core
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT id FROM messages WHERE subject = 'Alpha plan'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    let (text, failed) = tool(port, &token, "read_message", json!({"message_id": hidden})).await;
    assert!(failed && !text.contains("starred"), "{text}");
    // Search is not offered over a part of an account.
    let (text, failed) = tool(port, &token, "search_messages", json!({"query": "plan"})).await;
    assert!(!failed && !text.contains("Alpha"), "{text}");
}

#[tokio::test]
async fn without_a_grant_nothing_is_visible() {
    let temp = tempfile::tempdir().unwrap();
    let (core, account, handle, token) = serving(temp.path(), vec![]).await;
    let port = handle.port;
    let (text, _) = tool(port, &token, "list_accounts", json!({})).await;
    assert_eq!(text, "[]");
    let (_, failed) = tool(port, &token, "list_folders", json!({"account_id": account})).await;
    assert!(failed);
    let any: i64 = core
        .db
        .read(|conn| Ok(conn.query_row("SELECT id FROM messages LIMIT 1", [], |r| r.get(0))?))
        .await
        .unwrap();
    let (_, failed) = tool(port, &token, "read_message", json!({"message_id": any})).await;
    assert!(failed);
}

#[tokio::test]
async fn only_this_computer_with_the_token_gets_in() {
    let temp = tempfile::tempdir().unwrap();
    let (core, _, handle, token) = serving(temp.path(), all()).await;
    let port = handle.port;
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string();

    // No token, or a wrong one.
    let (status, _) = http(
        port,
        "POST",
        &[("Host", format!("127.0.0.1:{port}"))],
        &ping,
    )
    .await;
    assert_eq!(status, "HTTP/1.1 401 Unauthorized");
    let (status, _) = http(port, "POST", &headers(port, &"0".repeat(64)), &ping).await;
    assert_eq!(status, "HTTP/1.1 401 Unauthorized");
    // A web page: a foreign Origin, or a name that is not this computer's
    // (DNS rebinding), is refused even with the token.
    let mut web = headers(port, &token);
    web.push(("Origin", "https://evil.example".into()));
    assert_eq!(
        http(port, "POST", &web, &ping).await.0,
        "HTTP/1.1 403 Forbidden"
    );
    let mut rebound = headers(port, &token);
    rebound[0] = ("Host", format!("evil.example:{port}"));
    assert_eq!(
        http(port, "POST", &rebound, &ping).await.0,
        "HTTP/1.1 403 Forbidden"
    );
    // Only POST, and only bounded bodies.
    assert_eq!(
        http(port, "GET", &headers(port, &token), "").await.0,
        "HTTP/1.1 405 Method Not Allowed"
    );
    let big = " ".repeat(70_000);
    assert_eq!(
        http(port, "POST", &headers(port, &token), &big).await.0,
        "HTTP/1.1 413 Content Too Large"
    );
    // Notifications get no answer body.
    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string();
    assert_eq!(
        http(port, "POST", &headers(port, &token), &note).await.0,
        "HTTP/1.1 202 Accepted"
    );
    // A local Origin is fine.
    let mut local = headers(port, &token);
    local.push(("Origin", format!("http://localhost:{port}")));
    assert_eq!(http(port, "POST", &local, &ping).await.0, "HTTP/1.1 200 OK");

    // The token file is private, and a reset locks the old token out.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = temp.path().join("profile");
        let found = walk(&file, "mcp-token").expect("token file");
        assert_eq!(
            std::fs::metadata(found).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let fresh = core.mcp_reset_token().unwrap();
    assert_ne!(fresh, token);
    assert_eq!(
        http(port, "POST", &headers(port, &token), &ping).await.0,
        "HTTP/1.1 401 Unauthorized"
    );
}

#[cfg(unix)]
fn walk(dir: &Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == name) {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = walk(&path, name)
        {
            return Some(found);
        }
    }
    None
}

#[tokio::test]
async fn every_call_is_written_to_the_activity_log_and_the_markers_cannot_be_guessed() {
    let temp = tempfile::tempdir().unwrap();
    let (core, account, handle, token) = serving(temp.path(), all()).await;
    let port = handle.port;
    let dir = core.mcp_data_dir();
    let (first, _) = tool(port, &token, "list_accounts", json!({})).await;
    assert!(first.contains("me@example.org"));
    let (_, failed) = tool(port, &token, "read_message", json!({"message_id": 999_999})).await;
    assert!(failed);
    let lines = rustmail_core::mcp::recent_activity(&dir, 10);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].contains("list_accounts") && lines[0].ends_with(" ok"));
    assert!(lines[1].contains("read_message") && lines[1].contains("999999"));
    assert!(!lines[1].ends_with(" ok"), "a refusal is not logged as ok");

    // Two answers carry different markers, and the text sits between them.
    let args = json!({"account_id": account, "folder_id": folder_of(&core, account).await});
    let (one, _) = tool(port, &token, "list_messages", args.clone()).await;
    let (two, _) = tool(port, &token, "list_messages", args).await;
    let mark = |text: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix("<<untrusted-"))
            .map(str::to_owned)
    };
    assert!(mark(&one).is_some() && mark(&one) != mark(&two), "{one}");
    assert!(one.contains("<<end-untrusted-"));
    // Folders the account syncs are counted (the status line in Settings).
    assert!(core.synced_folder_counts().await.unwrap()[&account] >= 2);
    // Messages the account holds are counted too (and an empty one is absent).
    let stored = core.stored_message_counts().await.unwrap();
    assert!(
        stored.get(&account).copied().unwrap_or(0) >= 1,
        "{stored:?}"
    );
    rustmail_core::mcp::clear_activity(&dir);
    assert!(rustmail_core::mcp::recent_activity(&dir, 10).is_empty());
}

async fn folder_of(core: &Core, account: i64) -> i64 {
    core.list_folders(Some(account))
        .await
        .unwrap()
        .iter()
        .find(|f| f.role.as_deref() == Some("inbox"))
        .unwrap()
        .id
}

#[tokio::test]
async fn the_stdio_bridge_hands_messages_to_the_running_app_and_says_so_when_it_is_closed() {
    let temp = tempfile::tempdir().unwrap();
    let (core, _, handle, _) = serving(temp.path(), all()).await;
    let dir = core.mcp_data_dir();
    let input = format!(
        "{}\n\n{}\n{}\nnot json\n",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
               "params": {"name": "list_accounts", "arguments": {}}}),
    );
    let mut out = Vec::new();
    let code = rustmail_core::mcp::bridge::run(&dir, input.as_bytes(), &mut out).await;
    assert_eq!(code, 0);
    let answers: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // The notification got no answer; the bad line got an error.
    assert_eq!(answers.len(), 3, "{answers:?}");
    assert!(answers[0]["result"]["tools"].as_array().unwrap().len() >= 5);
    assert!(
        answers[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("me@example.org")
    );
    assert_eq!(answers[2]["error"]["code"], -32700);

    // With the server stopped, the tools still list and reading says why not.
    drop(handle);
    assert!(!dir.join(rustmail_core::mcp::PORT_FILE).exists());
    let input = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc": "2.0", "id": 6, "method": "initialize"}),
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call",
               "params": {"name": "list_accounts", "arguments": {}}}),
    );
    let mut out = Vec::new();
    rustmail_core::mcp::bridge::run(&dir, input.as_bytes(), &mut out).await;
    let answers: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(answers.len(), 3, "{answers:?}");
    // An agent can connect and see the tools while Rustmail is closed...
    assert_eq!(answers[0]["result"]["serverInfo"]["name"], "rustmail");
    assert!(answers[1]["result"]["tools"].as_array().unwrap().len() >= 5);
    // ...but reading mail says why it cannot.
    assert_eq!(answers[2]["id"], 8);
    assert!(
        answers[2]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not running")
    );
}
