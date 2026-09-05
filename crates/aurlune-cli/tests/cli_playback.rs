//! Proof for T028: the compiled `lune` binary driven end to end against a
//! hand-rolled stand-in for `aurluned`'s control socket, covering `play`,
//! `pause`, `toggle`, `stop`, `next`, `prev` and `now`
//! (contracts/cli.md).
//!
//! Same fake-daemon shape as `tests/cli_sync.rs` (a one-shot scripted
//! reply per `cmd`, `id` overwritten to match the request); this file
//! additionally records every decoded request line so a couple of tests
//! can assert on `args` (`play`'s `track_id`), not just on which `cmd`
//! string arrived. `lune` runs as a real child process
//! (`CARGO_BIN_EXE_lune`) with `AURLUNE_DAEMON_BIN` pointed at a path that
//! cannot exist, so a missing socket always falls straight through to
//! `daemon_unavailable` rather than spawning anything real.

use std::path::Path;
use std::process::Output;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};

/// One test's canned daemon behaviour: one-shot replies for `cmd`s, looked
/// up by exact `cmd` string; the reply's `id` is overwritten with the
/// request's own `id`. `requests` collects every decoded request line
/// this script has served, in order, for tests that need to look at
/// `args`.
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
/// `script` until the returned task is dropped/aborted.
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

/// Runs the real `lune` binary with `--socket <socket_path>` plus `args`,
/// and autostart's spawn step pointed at a path that cannot exist.
async fn run_lune(socket_path: &Path, args: &[&str]) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_lune"))
        .arg("--socket")
        .arg(socket_path)
        .args(args)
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

/// A `state`-shaped `data` body with a track playing, reused by every test
/// that needs "something is currently playing".
fn playing_state() -> Value {
    json!({
        "status": "playing",
        "track": {
            "id": 42,
            "album_id": 7,
            "title": "Gruppa Krovi",
            "artists": ["Kino"],
            "album": "Gruppa Krovi",
            "genre": "rock",
            "year": 1988,
            "duration_ms": 200_000,
            "explicit": false,
            "has_lyrics": true,
            "lang": "ru",
            "liked": true,
            "source": "sync",
            "file_present": true,
            "cover_path": null,
        },
        "position_ms": 65_000,
        "duration_ms": 200_000,
        "started_by": "cli",
        "filter_non_russian": false,
        "queue_len": 0,
        "volume": 100,
    })
}

/// A `state`-shaped `data` body with nothing playing.
fn stopped_state() -> Value {
    json!({
        "status": "stopped",
        "track": null,
        "position_ms": 0,
        "duration_ms": 0,
        "started_by": "auto",
        "filter_non_russian": false,
        "queue_len": 0,
        "volume": 100,
    })
}

#[tokio::test]
async fn play_no_id_prints_json_state_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![("play", json!({"ok": true, "data": playing_state()}))]),
    );

    let output = run_lune(&socket_path, &["--json", "play"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("\"status\":\"playing\""), "{out}");
    assert!(out.contains("\"title\":\"Gruppa Krovi\""), "{out}");
}

#[tokio::test]
async fn play_with_id_sends_track_id_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![("play", json!({"ok": true, "data": playing_state()}))]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["play", "42"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("status: playing"), "{out}");
    assert!(
        out.contains("Gruppa Krovi - Kino (Gruppa Krovi) 1:05 / 3:20 [sync]"),
        "{out}"
    );

    let recorded = requests.lock().unwrap_or_else(|p| p.into_inner());
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["cmd"], json!("play"));
    assert_eq!(recorded[0]["args"]["track_id"], json!(42));
}

#[tokio::test]
async fn play_non_numeric_id_is_rejected_by_clap_before_any_connect() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    // Deliberately never bind a socket: a bad-args parse failure must
    // never reach the network at all.
    let socket_path = runtime_dir.path().join("control.sock");

    let output = run_lune(&socket_path, &["play", "not-a-number"]).await;

    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
}

#[tokio::test]
async fn pause_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let mut paused = playing_state();
    paused["status"] = json!("paused");
    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![("pause", json!({"ok": true, "data": paused}))]),
    );

    let output = run_lune(&socket_path, &["pause"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("status: paused"),
        "{}",
        stdout(&output)
    );
}

#[tokio::test]
async fn toggle_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "toggle",
            json!({"ok": true, "data": playing_state()}),
        )]),
    );

    let output = run_lune(&socket_path, &["toggle"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("status: playing"),
        "{}",
        stdout(&output)
    );
}

/// `stop` always exits `0` even though the resulting `status` is
/// `stopped` -- contracts/cli.md gives `stop` a flat `0`; only `now` has
/// the "3 if stopped" rule.
#[tokio::test]
async fn stop_exits_0_even_though_resulting_state_is_stopped() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![("stop", json!({"ok": true, "data": stopped_state()}))]),
    );

    let output = run_lune(&socket_path, &["stop"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("status: stopped"),
        "{}",
        stdout(&output)
    );
}

#[tokio::test]
async fn next_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![("next", json!({"ok": true, "data": playing_state()}))]),
    );

    let output = run_lune(&socket_path, &["next"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
}

#[tokio::test]
async fn prev_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![("prev", json!({"ok": true, "data": playing_state()}))]),
    );

    let output = run_lune(&socket_path, &["prev"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
}

#[tokio::test]
async fn now_playing_prints_track_line_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "state",
            json!({"ok": true, "data": playing_state()}),
        )]),
    );

    let output = run_lune(&socket_path, &["now"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("Gruppa Krovi"), "{out}");
    assert!(out.contains("Kino"), "{out}");
    assert!(out.contains("1:05 / 3:20"), "{out}");
    assert!(out.contains("[sync]"), "{out}");
}

#[tokio::test]
async fn now_stopped_exits_3() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "state",
            json!({"ok": true, "data": stopped_state()}),
        )]),
    );

    let output = run_lune(&socket_path, &["now"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("status: stopped"),
        "{}",
        stdout(&output)
    );
}

#[tokio::test]
async fn now_daemon_unavailable_exits_7() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    // No fake daemon bound at all -- autostart's spawn step is neutered by
    // `AURLUNE_DAEMON_BIN`, so this exhausts the 3 s retry window and
    // reports `daemon_unavailable`.
    let socket_path = runtime_dir.path().join("control.sock");

    let output = run_lune(&socket_path, &["now"]).await;

    assert_eq!(output.status.code(), Some(7), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("not reachable"),
        "{}",
        stderr(&output)
    );
}

#[tokio::test]
async fn play_not_found_error_exits_generic_1() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "play",
            json!({
                "ok": false,
                "error": {"code": "not_found", "message": "play: track 999 not found"},
            }),
        )]),
    );

    let output = run_lune(&socket_path, &["play", "999"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(stderr(&output).contains("not found"), "{}", stderr(&output));
}
