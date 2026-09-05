//! Proof for T021: the compiled `lune` binary driven end to end against a
//! hand-rolled stand-in for `aurluned`'s control socket (and, for the
//! `daemon_unavailable` cases, deliberately no socket at all), covering
//! every exit code contracts/cli.md names for `sync` (`0`, `5`, `6`, `7`)
//! and `status` (`0`, `7`).
//!
//! The fake daemon speaks exactly the wire shapes
//! contracts/control-protocol.md and `aurlune_core::protocol` define: a
//! `subscribe` request gets `{"ok":true,"data":{}}` followed by the
//! scripted `sync` events, and every other `cmd` gets its scripted
//! one-shot reply. `lune` itself is spawned as a real child process
//! (`CARGO_BIN_EXE_lune`) with `HOME` pointed at a per-test tempdir so its
//! local token check (`~/.config/ym/token`) never touches the real
//! developer machine, and `AURLUNE_DAEMON_BIN` pointed at a path that
//! cannot exist so the autostart contract's "spawn `aurluned`" step is
//! guaranteed to no-op rather than launching anything real.

use std::path::Path;
use std::process::Output;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};

/// One test's canned daemon behaviour: one-shot replies for non-streaming
/// `cmd`s (looked up by exact `cmd` string; the reply's `id` is overwritten
/// with the request's own `id`), plus the `sync` events pushed right after
/// a `subscribe` ack.
struct FakeScript {
    replies: Vec<(&'static str, Value)>,
    sync_events: Vec<Value>,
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

    if cmd == "subscribe" {
        write_line(&mut writer, &json!({"id": id, "ok": true, "data": {}})).await;
        for event in &script.sync_events {
            write_line(&mut writer, event).await;
        }
        return;
    }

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

/// Writes (or, with `content: None`, deliberately omits) `~/.config/ym/token`
/// under `home`.
fn write_token(home: &Path, content: Option<&str>) {
    let dir = home.join(".config").join("ym");
    std::fs::create_dir_all(&dir).expect("create token dir");
    if let Some(content) = content {
        std::fs::write(dir.join("token"), content).expect("write token file");
    }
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

#[tokio::test]
async fn sync_ok_streams_progress_and_exits_0() {
    let home = tempfile::tempdir().expect("temp home");
    write_token(home.path(), Some("y0_faketoken\n"));
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript {
            replies: vec![("sync.run", json!({"ok": true, "data": {"run_id": 1}}))],
            sync_events: vec![
                json!({"event": "sync", "data": {"phase": "started", "trigger": "manual"}}),
                json!({"event": "sync", "data": {"phase": "planned", "to_fetch": 1, "to_mark_unliked": 0}}),
                json!({"event": "sync", "data": {"phase": "track_downloaded", "track_id": 42}}),
                json!({"event": "sync", "data": {"phase": "finished", "outcome": "ok"}}),
            ],
        },
    );

    let output = run_lune(home.path(), &socket_path, &["sync"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("sync: started (trigger=manual)"), "{out}");
    assert!(
        out.contains("sync: planned 1 to fetch, 0 to unlike"),
        "{out}"
    );
    assert!(out.contains("sync: downloaded track 42"), "{out}");
    assert!(out.contains("sync: finished (ok)"), "{out}");
}

#[tokio::test]
async fn sync_over_budget_exits_5() {
    let home = tempfile::tempdir().expect("temp home");
    write_token(home.path(), Some("y0_faketoken\n"));
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript {
            replies: vec![("sync.run", json!({"ok": true, "data": {"run_id": 2}}))],
            sync_events: vec![
                json!({"event": "sync", "data": {"phase": "started", "trigger": "manual"}}),
                json!({"event": "sync", "data": {"phase": "track_over_budget", "track_id": 7}}),
                json!({"event": "sync", "data": {"phase": "finished", "outcome": "over-budget"}}),
            ],
        },
    );

    let output = run_lune(home.path(), &socket_path, &["sync", "--json"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(5), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("\"phase\":\"track_over_budget\""), "{out}");
    assert!(out.contains("\"outcome\":\"over-budget\""), "{out}");
    assert!(stderr(&output).contains("budget"), "{}", stderr(&output));
}

#[tokio::test]
async fn sync_invalid_token_exits_6_without_touching_the_socket() {
    let home = tempfile::tempdir().expect("temp home");
    write_token(home.path(), Some("not-a-yandex-token\n"));
    // Deliberately never bind a socket at this path: an invalid token must
    // be caught before `lune` ever tries to connect.
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let output = run_lune(home.path(), &socket_path, &["sync"]).await;

    assert_eq!(output.status.code(), Some(6), "stderr: {}", stderr(&output));
    assert!(stderr(&output).contains("token"), "{}", stderr(&output));
}

#[tokio::test]
async fn sync_daemon_unavailable_exits_7() {
    let home = tempfile::tempdir().expect("temp home");
    write_token(home.path(), Some("y0_faketoken\n"));
    // No fake daemon bound at all -- autostart's spawn step is neutered by
    // `AURLUNE_DAEMON_BIN` above, so this exhausts the 3 s retry window and
    // reports `daemon_unavailable`.
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let output = run_lune(home.path(), &socket_path, &["sync"]).await;

    assert_eq!(output.status.code(), Some(7), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("not reachable"),
        "{}",
        stderr(&output)
    );
}

#[tokio::test]
async fn status_ok_prints_daemon_state_and_exits_0() {
    let home = tempfile::tempdir().expect("temp home");
    write_token(home.path(), Some("y0_faketoken\n"));
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript {
            replies: vec![(
                "status",
                json!({
                    "ok": true,
                    "data": {
                        "daemon": true,
                        "mpv": false,
                        "filter": false,
                        "disk": {"used": 123, "budget": 456},
                        "last_sync": null,
                        "token_ok": true,
                    },
                }),
            )],
            sync_events: vec![],
        },
    );

    let output = run_lune(home.path(), &socket_path, &["status"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("daemon: up"), "{out}");
    assert!(out.contains("mpv: down"), "{out}");
    assert!(out.contains("disk: 123 / 456 bytes"), "{out}");
    assert!(out.contains("token: ok"), "{out}");
}

#[tokio::test]
async fn status_daemon_unavailable_exits_7() {
    let home = tempfile::tempdir().expect("temp home");
    write_token(home.path(), Some("y0_faketoken\n"));
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let output = run_lune(home.path(), &socket_path, &["status"]).await;

    assert_eq!(output.status.code(), Some(7), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("not reachable"),
        "{}",
        stderr(&output)
    );
}
