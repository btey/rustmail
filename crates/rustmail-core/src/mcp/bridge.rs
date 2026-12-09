//! `rustmail mcp`: the process an agent's app starts when it speaks MCP over
//! stdio (one JSON message per line). It holds no mail and decides nothing: it
//! hands each message to the running app's local server with the access token
//! and prints the answer, so the app's grants, limits and activity log apply
//! exactly as for an agent that connects over HTTP. When the app is closed or
//! agent access is off it still answers `initialize`, `ping` and `tools/list`,
//! and says why in answer to anything that needs mail.

use super::{PORT_FILE, TOKEN_FILE};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

const NOT_REACHABLE: &str = "Rustmail is not running, or agent access is off. Open Rustmail \
and turn on Allow agents to read mail in Settings, then try again.";
/// A line longer than this is not a message this server would accept.
const MOST_LINE: usize = 64 * 1024;

fn failure(id: Value, text: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": text}})
}

/// Reads messages from `input` until it ends and writes the answers to
/// `output`. The result is the exit code.
pub async fn run(
    data_dir: &Path,
    mut input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> i32 {
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            eprintln!("Rustmail's agent connection could not start: {error}");
            return 1;
        }
    };
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line).await {
            Ok(0) | Err(_) => return 0,
            Ok(_) => {}
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let answer = if text.len() > MOST_LINE {
            Some(failure(Value::Null, "That message is too long."))
        } else {
            forward(&client, data_dir, text).await
        };
        if let Some(answer) = answer {
            let mut out = answer.to_string();
            out.push('\n');
            if output.write_all(out.as_bytes()).await.is_err() || output.flush().await.is_err() {
                return 0;
            }
        }
    }
}

/// One message to the app; its answer, or `None` when none is owed.
async fn forward(client: &reqwest::Client, data_dir: &Path, text: &str) -> Option<Value> {
    let Ok(message) = serde_json::from_str::<Value>(text) else {
        return Some(json!({"jsonrpc": "2.0", "id": null,
            "error": {"code": -32700, "message": "not JSON"}}));
    };
    // A notification has no id and gets no answer, even a failed one.
    let id = message.get("id").cloned();
    // Closed or off: the questions that need no mail still get their answers,
    // so an agent can connect and list the tools; reading mail says why not.
    let fail = |what: &str| {
        let id = id.clone()?;
        match message.get("method").and_then(Value::as_str) {
            Some("initialize") => Some(super::result(id, super::initialize_result())),
            Some("ping") => Some(super::result(id, json!({}))),
            Some("tools/list") => Some(super::result(id, json!({"tools": super::tool_list()}))),
            _ => Some(failure(id, what)),
        }
    };
    let read = |name: &str| std::fs::read_to_string(data_dir.join(name)).ok();
    let (Some(port), Some(token)) = (
        read(PORT_FILE).and_then(|p| p.trim().parse::<u16>().ok()),
        read(TOKEN_FILE),
    ) else {
        return fail(NOT_REACHABLE);
    };
    let sent = client
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .bearer_auth(token.trim())
        .header("Content-Type", "application/json")
        .body(text.to_owned())
        .send()
        .await;
    let Ok(response) = sent else {
        return fail(NOT_REACHABLE);
    };
    match response.status().as_u16() {
        202 => None,
        200 => match response.json::<Value>().await {
            Ok(answer) => Some(answer),
            Err(_) => fail("Rustmail gave an answer this connection could not read."),
        },
        401 => fail("The access token no longer fits. Start the agent again."),
        _ => fail("Rustmail refused the request."),
    }
}
