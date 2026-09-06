//! Proof for T040: `aurlune-mcp`'s tool router lists every tool from
//! contracts/mcp-tools.md, and one of them (`player_state`) round-trips a
//! real control-protocol request through `AurluneServer::call` against a
//! fake control socket.
//!
//! Both sides of the MCP session are in-process: `AurluneServer` (server
//! side) and a bare `()` `ClientHandler` (client side) are paired over one
//! `tokio::io::duplex` pipe, the same shape rmcp's own
//! `tests/test_server_initialization.rs`/`tests/test_client_initialization.rs`
//! use -- no subprocess, no real stdio. `AurluneServer` itself still talks
//! to a *real* Unix control socket underneath (`socket_path`), bound here
//! by a one-shot fake daemon in the same shape as
//! `aurlune-cli/tests/cli_playback.rs`'s own `FakeScript`, duplicated
//! locally since integration test binaries cannot share another test
//! file's private helpers.

use std::path::Path;
use std::sync::{Arc, Mutex};

use aurlune_mcp::tools::AurluneServer;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};

/// One test's canned daemon behaviour: one-shot replies for `cmd`s,
/// looked up by exact `cmd` string; the reply's `id` is overwritten with
/// the request's own `id`. `requests` collects every decoded request line
/// this script has served, in order, so a test can assert on `client`/
/// `args`, not just on which `cmd` string arrived.
struct FakeScript {
    replies: Vec<(&'static str, Value)>,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl FakeScript {
    fn new(replies: Vec<(&'static str, Value)>) -> Self {
        FakeScript {
            replies,
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

/// Binds `socket_path` and serves every accepted connection against
/// `script` (one request per connection, matching `AurluneServer::call`'s
/// own one-connection-per-tool-call shape) until the returned task is
/// dropped/aborted.
fn spawn_fake_daemon(socket_path: &Path, script: FakeScript) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(socket_path).expect("bind fake control socket");
    let script = Arc::new(script);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _addr)) = listener.accept().await else {
                return;
            };
            let script = Arc::clone(&script);
            tokio::spawn(async move {
                handle_fake_connection(stream, &script).await;
            });
        }
    })
}

async fn handle_fake_connection(stream: UnixStream, script: &FakeScript) {
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut writer = write_half;

    let mut raw = String::new();
    if reader.read_line(&mut raw).await.unwrap_or(0) == 0 {
        return;
    }
    let Ok(request) = serde_json::from_str::<Value>(raw.trim_end()) else {
        return;
    };
    let id = request.get("id").and_then(Value::as_u64).unwrap_or(0);
    let cmd = request.get("cmd").and_then(Value::as_str).unwrap_or("");

    script
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(request.clone());

    let mut reply = script
        .replies
        .iter()
        .find(|(name, _)| *name == cmd)
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| json!({"ok": true, "data": {}}));
    reply["id"] = json!(id);
    write_line(&mut writer, &reply).await;
}

async fn write_line(writer: &mut OwnedWriteHalf, value: &Value) {
    let mut line = serde_json::to_string(value).expect("serialise fake daemon line");
    line.push('\n');
    let _ = writer.write_all(line.as_bytes()).await;
    let _ = writer.flush().await;
}

/// Every tool name contracts/mcp-tools.md's table names, in table order.
const EXPECTED_TOOLS: &[&str] = &[
    "player_state",
    "player_play",
    "player_pause",
    "player_toggle",
    "player_stop",
    "player_next",
    "player_prev",
    "queue_list",
    "queue_add",
    "queue_clear",
    "search_local",
    "search_yandex",
    "download",
    "like",
    "facets",
    "taste_profile",
    "history",
    "feedback",
    "filter_set",
    "sync_now",
    "status",
];

const STATE_DATA: fn() -> Value = || {
    json!({
        "status": "stopped",
        "track": null,
        "position_ms": 0,
        "duration_ms": null,
        "started_by": null,
        "filter_non_russian": false,
        "queue_len": 0,
        "volume": 80,
        "can_autostart": true,
    })
};

#[tokio::test]
async fn lists_every_contract_tool_and_calls_player_state() {
    // This file has exactly one test function, so no other thread in this
    // process reads/writes AURLUNE_SESSION concurrently -- unset it so the
    // expected `mcp:<name>-<pid>` client id below does not depend on
    // whatever the ambient shell happened to export.
    unsafe { std::env::remove_var("AURLUNE_SESSION") };

    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "state",
        json!({"id": 0, "ok": true, "data": STATE_DATA()}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon_task = spawn_fake_daemon(&socket_path, script);

    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server = AurluneServer::new(socket_path);
    let server_task = tokio::spawn(async move { server.serve(server_transport).await });

    let client = ()
        .serve(client_transport)
        .await
        .expect("mcp client should initialize against AurluneServer");

    let listed = client
        .list_tools(None)
        .await
        .expect("tools/list should succeed");
    let mut names: Vec<&str> = listed.tools.iter().map(|tool| tool.name.as_ref()).collect();
    names.sort_unstable();
    let mut expected = EXPECTED_TOOLS.to_vec();
    expected.sort_unstable();
    assert_eq!(
        names, expected,
        "tool router must list exactly contracts/mcp-tools.md's tools"
    );

    let result = client
        .call_tool(CallToolRequestParams::new("player_state"))
        .await
        .expect("player_state call should succeed");
    assert_ne!(
        result.is_error,
        Some(true),
        "player_state must not be an error result: {result:?}"
    );
    assert_eq!(
        result.structured_content,
        Some(STATE_DATA()),
        "player_state must hand back the fake daemon's own state payload"
    );

    // Scoped so the `MutexGuard` is dropped well before the `.await` below
    // (clippy::await_holding_lock).
    {
        let seen = requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(
            seen.len(),
            1,
            "exactly one control-socket request: {seen:?}"
        );
        assert_eq!(seen[0]["cmd"], json!("state"));
        let expected_client = format!("mcp:{}-{}", env!("CARGO_PKG_NAME"), std::process::id());
        assert_eq!(
            seen[0]["client"],
            json!(expected_client),
            "client id must be mcp:<name>-<pid> absent AURLUNE_SESSION"
        );
    }

    client.cancel().await.expect("cancel mcp client");
    daemon_task.abort();
    server_task.abort();
}
