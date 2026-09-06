//! Proof for T046: `lune status --json` prints exactly the `status` shape
//! contracts/control-protocol.md defines --
//! `{daemon, mpv, filter, disk: {used, budget}, last_sync, token_ok}` --
//! and nothing else. contracts/mcp-tools.md's `status` tool
//! (`aurlune-mcp`, `crates/aurlune-mcp/src/tools.rs`) proxies the exact
//! same `Command::Status` control-protocol call with no reshaping, so
//! pinning the CLI's key set here is what keeps the two surfaces from
//! drifting apart.
//!
//! Same fake-daemon harness as `tests/cli_sync.rs`: a one-shot scripted
//! reply for the `status` `cmd`, `id` overwritten to match the request.
//! `lune` runs as a real child process (`CARGO_BIN_EXE_lune`) with `HOME`
//! pointed at a per-test tempdir and `AURLUNE_DAEMON_BIN` pointed at a
//! path that cannot exist, so autostart's "spawn `aurluned`" step always
//! no-ops rather than launching anything real.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Output;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};

/// Binds `socket_path` and replies to every accepted connection's first
/// request line with `reply` (its `id` overwritten to match the request)
/// until the returned task is dropped/aborted.
fn spawn_fake_daemon(socket_path: &Path, reply: Value) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(socket_path).expect("bind fake control socket");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _addr)) = listener.accept().await else {
                return;
            };
            let reply = reply.clone();
            tokio::spawn(async move {
                handle_fake_connection(stream, reply).await;
            });
        }
    })
}

async fn handle_fake_connection(stream: UnixStream, reply: Value) {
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

    let mut reply = reply;
    reply["id"] = json!(id);
    write_line(&mut writer, &reply).await;
}

async fn write_line(writer: &mut OwnedWriteHalf, value: &Value) {
    let mut line = serde_json::to_string(value).expect("serialise fake daemon line");
    line.push('\n');
    let _ = writer.write_all(line.as_bytes()).await;
    let _ = writer.flush().await;
}

/// Writes `~/.config/ym/token` under `home` so the CLI's local token
/// pre-check (unrelated to this test's socket wire format) passes.
fn write_token(home: &Path) {
    let dir = home.join(".config").join("ym");
    std::fs::create_dir_all(&dir).expect("create token dir");
    std::fs::write(dir.join("token"), "y0_faketoken\n").expect("write token file");
}

/// Runs the real `lune` binary with `--socket <socket_path>` plus `args`,
/// `HOME` pinned at `home` and autostart's spawn step pointed at a path
/// that cannot exist.
async fn run_lune(home: &Path, socket_path: &Path, args: &[&str]) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_lune"))
        .arg("--socket")
        .arg(socket_path)
        .args(args)
        .env("HOME", home)
        .env(
            "AURLUNE_DAEMON_BIN",
            "/nonexistent/aurluned-should-not-exist",
        )
        .output()
        .await
        .expect("spawn lune")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The exact top-level key set contracts/control-protocol.md's `status`
/// row names: `{daemon, mpv, filter, disk: {used, budget}, last_sync,
/// token_ok}`. contracts/mcp-tools.md's `status` tool has no schema of
/// its own -- it is the same control-protocol `status` reply verbatim --
/// so this one set covers both surfaces.
fn expected_top_level_keys() -> BTreeSet<&'static str> {
    ["daemon", "mpv", "filter", "disk", "last_sync", "token_ok"]
        .into_iter()
        .collect()
}

fn expected_disk_keys() -> BTreeSet<&'static str> {
    ["used", "budget"].into_iter().collect()
}

fn object_keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .expect("status --json prints a JSON object")
        .keys()
        .map(String::as_str)
        .collect()
}

#[tokio::test]
async fn status_json_keys_match_the_control_protocol_contract() {
    let home = tempfile::tempdir().expect("temp home");
    write_token(home.path());
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        json!({
            "ok": true,
            "data": {
                "daemon": true,
                "mpv": false,
                "filter": true,
                "disk": {"used": 123, "budget": 456},
                "last_sync": null,
                "token_ok": true,
            },
        }),
    );

    let output = run_lune(home.path(), &socket_path, &["status", "--json"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));

    let out = stdout(&output);
    let data: Value = serde_json::from_str(out.trim())
        .unwrap_or_else(|error| panic!("status --json did not print JSON ({error}): {out}"));

    assert_eq!(
        object_keys(&data),
        expected_top_level_keys(),
        "status --json top-level keys drifted from contracts/control-protocol.md \
         (aurlune-mcp's `status` tool proxies the same reply, see \
         crates/aurlune-mcp/src/tools.rs)"
    );

    let disk = data.get("disk").expect("status --json has a disk object");
    assert_eq!(
        object_keys(disk),
        expected_disk_keys(),
        "status --json `disk` keys drifted from contracts/control-protocol.md's \
         `disk: {{used, budget}}`"
    );

    assert!(data["daemon"].is_boolean(), "daemon must be a bool: {data}");
    assert!(data["mpv"].is_boolean(), "mpv must be a bool: {data}");
    assert!(data["filter"].is_boolean(), "filter must be a bool: {data}");
    assert!(
        data["token_ok"].is_boolean(),
        "token_ok must be a bool: {data}"
    );
    assert!(
        disk["used"].is_u64(),
        "disk.used must be a non-negative int: {data}"
    );
    assert!(
        disk["budget"].is_u64(),
        "disk.budget must be a non-negative int: {data}"
    );
}

#[tokio::test]
async fn status_json_last_sync_is_the_raw_sync_runs_row_or_null() {
    let home = tempfile::tempdir().expect("temp home");
    write_token(home.path());
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        json!({
            "ok": true,
            "data": {
                "daemon": true,
                "mpv": false,
                "filter": false,
                "disk": {"used": 0, "budget": 1000},
                "last_sync": {
                    "id": 1,
                    "trigger": "manual",
                    "outcome": "ok",
                    "started_at": "2026-09-05T12:00:00Z",
                    "finished_at": "2026-09-05T12:00:05Z",
                },
                "token_ok": false,
            },
        }),
    );

    let output = run_lune(home.path(), &socket_path, &["status", "--json"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));

    let out = stdout(&output);
    let data: Value = serde_json::from_str(out.trim())
        .unwrap_or_else(|error| panic!("status --json did not print JSON ({error}): {out}"));

    assert_eq!(
        object_keys(&data),
        expected_top_level_keys(),
        "status --json top-level keys drifted from contracts/control-protocol.md"
    );
    assert_eq!(
        data["last_sync"]["outcome"].as_str(),
        Some("ok"),
        "status --json must forward the sync_runs row verbatim: {data}"
    );
    assert_eq!(data["token_ok"], json!(false));
}
