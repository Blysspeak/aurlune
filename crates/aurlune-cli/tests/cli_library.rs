//! Proof for T035: `lune search`, `lune queue` (list/add/rm/clear plus
//! the top-level `add` alias), `lune like`/`unlike` and `lune history`,
//! driven end to end against a hand-rolled stand-in for `aurluned`'s
//! control socket.
//!
//! Same fake-daemon shape as `tests/cli_filter.rs`/`tests/cli_playback.rs`:
//! a one-shot scripted reply per `cmd`, `id` overwritten to match the
//! request, every decoded request line recorded so tests can assert on
//! `args`, not just on which `cmd` string arrived. `lune` runs as a real
//! child process (`CARGO_BIN_EXE_lune`) with `AURLUNE_DAEMON_BIN` pointed
//! at a path that cannot exist, so a missing socket always falls straight
//! through to `daemon_unavailable` rather than spawning anything real.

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

fn requests_of(script: &Arc<Mutex<Vec<Value>>>) -> Vec<Value> {
    script.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// A `track` object (contracts/control-protocol.md's `track` shape) for
/// use in `items` arrays.
fn sample_track(id: i64, title: &str) -> Value {
    json!({
        "id": id,
        "album_id": 7,
        "title": title,
        "artists": ["Kaleo"],
        "album": "A/B",
        "genre": "rock",
        "year": 2016,
        "duration_ms": 200_000,
        "explicit": false,
        "has_lyrics": true,
        "lang": "other",
        "liked": false,
        "source": "sync",
        "file_present": true,
        "cover_path": null,
    })
}

// ---------------------------------------------------------------------
// search
// ---------------------------------------------------------------------

#[tokio::test]
async fn search_local_prints_numeric_ids_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "search",
        json!({"ok": true, "data": {"items": [sample_track(42, "Way Down We Go")]}}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["search", "kaleo"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("42"), "{text}");
    assert!(text.contains("Way Down We Go"), "{text}");

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("search"));
    assert_eq!(recorded[0]["args"]["text"], json!("kaleo"));
}

#[tokio::test]
async fn search_local_empty_exits_4() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![("search", json!({"ok": true, "data": {"items": []}}))]),
    );

    let output = run_lune(&socket_path, &["search", "nonesuch"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(4), "stderr: {}", stderr(&output));
}

#[tokio::test]
async fn search_yandex_prints_composite_short_id_and_exits_0_even_if_empty() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "search.yandex",
        json!({"ok": true, "data": {"items": [sample_track(99, "Broken Bones")]}}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["search", "--yandex", "kaleo"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("y:99:7"), "{}", stdout(&output));

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("search.yandex"));
    assert_eq!(recorded[0]["args"]["text"], json!("kaleo"));
}

#[tokio::test]
async fn search_yandex_empty_still_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "search.yandex",
            json!({"ok": true, "data": {"items": []}}),
        )]),
    );

    let output = run_lune(&socket_path, &["search", "--yandex", "nonesuch"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
}

#[tokio::test]
async fn search_daemon_unavailable_exits_7() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let output = run_lune(&socket_path, &["search", "kaleo"]).await;

    assert_eq!(output.status.code(), Some(7), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("not reachable"),
        "{}",
        stderr(&output)
    );
}

// ---------------------------------------------------------------------
// queue / add
// ---------------------------------------------------------------------

fn queue_list_data(items: Vec<(i64, i64, &str)>) -> Value {
    json!({
        "items": items
            .into_iter()
            .map(|(position, id, title)| json!({"position": position, "track": sample_track(id, title)}))
            .collect::<Vec<_>>(),
    })
}

#[tokio::test]
async fn queue_bare_lists_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "queue.list",
        json!({"ok": true, "data": queue_list_data(vec![(0, 42, "Way Down We Go")])}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["queue"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains('0'), "{text}");
    assert!(text.contains("42"), "{text}");
    assert!(text.contains("Way Down We Go"), "{text}");

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("queue.list"));
}

#[tokio::test]
async fn queue_add_sends_track_ids_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "queue.add",
        json!({"ok": true, "data": queue_list_data(vec![(0, 1, "One"), (1, 2, "Two")])}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["queue", "add", "1", "2"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("queue.add"));
    assert_eq!(recorded[0]["args"]["track_ids"], json!([1, 2]));
}

#[tokio::test]
async fn top_level_add_alias_sends_the_same_queue_add_request() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "queue.add",
        json!({"ok": true, "data": queue_list_data(vec![(0, 5, "Five")])}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["add", "5"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("queue.add"));
    assert_eq!(recorded[0]["args"]["track_ids"], json!([5]));
}

#[tokio::test]
async fn queue_rm_sends_position_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "queue.remove",
        json!({"ok": true, "data": queue_list_data(vec![])}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["queue", "rm", "0"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("empty"),
        "empty queue after rm: {}",
        stdout(&output)
    );

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("queue.remove"));
    assert_eq!(recorded[0]["args"]["position"], json!(0));
}

#[tokio::test]
async fn queue_rm_not_found_exits_generic_1() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "queue.remove",
            json!({
                "ok": false,
                "error": {"code": "not_found", "message": "queue.remove: no queue entry at position 9"},
            }),
        )]),
    );

    let output = run_lune(&socket_path, &["queue", "rm", "9"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("no queue entry"),
        "{}",
        stderr(&output)
    );
}

#[tokio::test]
async fn queue_clear_sends_queue_clear_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![("queue.clear", json!({"ok": true, "data": {}}))]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["queue", "clear"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("cleared"), "{}", stdout(&output));

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("queue.clear"));
}

// ---------------------------------------------------------------------
// like / unlike
// ---------------------------------------------------------------------

#[tokio::test]
async fn like_no_id_targets_current_track_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "like",
        json!({"ok": true, "data": {"track_id": 42, "liked": true, "remote": "ok"}}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["like"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("42"), "{}", stdout(&output));

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("like"));
    assert_eq!(recorded[0]["args"]["track_id"], Value::Null);
}

#[tokio::test]
async fn like_offline_prints_pending_and_still_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "like",
            json!({"ok": true, "data": {"track_id": 42, "liked": true, "remote": "pending"}}),
        )]),
    );

    let output = run_lune(&socket_path, &["like", "42"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("pending"), "{}", stdout(&output));
}

#[tokio::test]
async fn unlike_sends_given_track_id_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "unlike",
        json!({"ok": true, "data": {"track_id": 99, "liked": false, "remote": "ok"}}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["unlike", "99"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("unlike"));
    assert_eq!(recorded[0]["args"]["track_id"], json!(99));
}

// ---------------------------------------------------------------------
// history
// ---------------------------------------------------------------------

#[tokio::test]
async fn history_sends_limit_and_prints_rows_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "history",
        json!({
            "ok": true,
            "data": {
                "items": [{
                    "id": 1,
                    "track_id": 42,
                    "started_at": "2026-09-01T10:00:00Z",
                    "ended_at": "2026-09-01T10:03:00Z",
                    "outcome": "completed",
                    "elapsed_ms": 180_000,
                    "source": "cli",
                    "track": sample_track(42, "Way Down We Go"),
                }],
            },
        }),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["history", "--limit", "3"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("Way Down We Go"),
        "{}",
        stdout(&output)
    );
    assert!(stdout(&output).contains("completed"), "{}", stdout(&output));

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("history"));
    assert_eq!(recorded[0]["args"]["limit"], json!(3));
}

#[tokio::test]
async fn history_empty_prints_placeholder_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "history",
            json!({"ok": true, "data": {"items": []}}),
        )]),
    );

    let output = run_lune(&socket_path, &["history"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("no history"),
        "{}",
        stdout(&output)
    );
}
