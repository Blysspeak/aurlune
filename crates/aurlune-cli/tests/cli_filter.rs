//! Proof for T031: the compiled `lune` binary driven end to end against a
//! hand-rolled stand-in for `aurluned`'s control socket, covering `filter
//! on|off` and `lang set|recompute` (contracts/cli.md), plus a check that
//! `lune status`'s existing `filter` line (wired in T021/T030) still
//! reflects whatever the daemon reports.
//!
//! Same fake-daemon shape as `tests/cli_playback.rs`: a one-shot scripted
//! reply per `cmd`, `id` overwritten to match the request, every decoded
//! request line recorded so tests can assert on `args` (`filter.set`'s
//! `non_russian_only`, `lang.override`'s `track_id`/`lang`), not just on
//! which `cmd` string arrived. `lune` runs as a real child process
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

/// A `state`-shaped `data` body (`filter.set`'s response shape,
/// contracts/control-protocol.md), with the filter already flipped on.
fn filtered_state() -> Value {
    json!({
        "status": "stopped",
        "track": null,
        "position_ms": 0,
        "duration_ms": 0,
        "started_by": "auto",
        "filter_non_russian": true,
        "queue_len": 0,
        "volume": 100,
    })
}

/// The `track` object `lang.override` answers with
/// (contracts/control-protocol.md's `track` shape).
fn sample_track(lang: &str) -> Value {
    json!({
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
        "lang": lang,
        "liked": true,
        "source": "sync",
        "file_present": true,
        "cover_path": null,
    })
}

fn requests_of(script: &Arc<Mutex<Vec<Value>>>) -> Vec<Value> {
    script.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

#[tokio::test]
async fn filter_on_sends_non_russian_only_true_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "filter.set",
        json!({"ok": true, "data": filtered_state()}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["filter", "on"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("filter (non-Russian only): on"),
        "{}",
        stdout(&output)
    );

    let recorded = requests_of(&requests);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["cmd"], json!("filter.set"));
    assert_eq!(recorded[0]["args"]["non_russian_only"], json!(true));
}

#[tokio::test]
async fn filter_off_sends_non_russian_only_false_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let mut unfiltered = filtered_state();
    unfiltered["filter_non_russian"] = json!(false);
    let script = FakeScript::new(vec![(
        "filter.set",
        json!({"ok": true, "data": unfiltered}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["filter", "off"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("filter (non-Russian only): off"),
        "{}",
        stdout(&output)
    );

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["args"]["non_russian_only"], json!(false));
}

#[tokio::test]
async fn filter_json_prints_raw_state() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "filter.set",
            json!({"ok": true, "data": filtered_state()}),
        )]),
    );

    let output = run_lune(&socket_path, &["--json", "filter", "on"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("\"filter_non_russian\":true"),
        "{}",
        stdout(&output)
    );
}

#[tokio::test]
async fn filter_daemon_unavailable_exits_7() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    // No fake daemon bound at all -- autostart's spawn step is neutered by
    // `AURLUNE_DAEMON_BIN`, so this exhausts the retry window and reports
    // `daemon_unavailable`.
    let socket_path = runtime_dir.path().join("control.sock");

    let output = run_lune(&socket_path, &["filter", "on"]).await;

    assert_eq!(output.status.code(), Some(7), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("not reachable"),
        "{}",
        stderr(&output)
    );
}

#[tokio::test]
async fn lang_set_ru_sends_track_id_and_lang_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "lang.override",
        json!({"ok": true, "data": sample_track("ru")}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["lang", "set", "42", "ru"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("Gruppa Krovi: lang ru"),
        "{}",
        stdout(&output)
    );

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["cmd"], json!("lang.override"));
    assert_eq!(recorded[0]["args"]["track_id"], json!(42));
    assert_eq!(recorded[0]["args"]["lang"], json!("ru"));
}

#[tokio::test]
async fn lang_set_auto_sends_null_lang_to_clear_the_override() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let script = FakeScript::new(vec![(
        "lang.override",
        json!({"ok": true, "data": sample_track("other")}),
    )]);
    let requests = Arc::clone(&script.requests);
    let daemon = spawn_fake_daemon(&socket_path, script);

    let output = run_lune(&socket_path, &["lang", "set", "42", "auto"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));

    let recorded = requests_of(&requests);
    assert_eq!(recorded[0]["args"]["track_id"], json!(42));
    assert_eq!(recorded[0]["args"]["lang"], Value::Null);
}

#[tokio::test]
async fn lang_set_rejects_an_unknown_word_before_any_connect() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    // Deliberately never bind a socket: a bad-args parse failure must
    // never reach the network at all.
    let socket_path = runtime_dir.path().join("control.sock");

    let output = run_lune(&socket_path, &["lang", "set", "42", "klingon"]).await;

    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
}

#[tokio::test]
async fn lang_recompute_prints_changed_count_and_exits_0() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "lang.recompute",
            json!({"ok": true, "data": {"changed": 7}}),
        )]),
    );

    let output = run_lune(&socket_path, &["lang", "recompute"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("recomputed: 7 track(s) changed"),
        "{}",
        stdout(&output)
    );
}

#[tokio::test]
async fn lang_override_not_found_error_exits_generic_1() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "lang.override",
            json!({
                "ok": false,
                "error": {"code": "not_found", "message": "lang.override: track 999 not found"},
            }),
        )]),
    );

    let output = run_lune(&socket_path, &["lang", "set", "999", "ru"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(stderr(&output).contains("not found"), "{}", stderr(&output));
}

/// `lune status` was wired in T021/T030, before this task -- this is a
/// regression check that its existing `filter` line still reads back
/// whatever the daemon's `status` response carries, since contracts/cli.md
/// and this task both name "`status` shows filter" as part of this
/// story's independent test.
#[tokio::test]
async fn status_shows_filter_state() {
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("control.sock");

    let daemon = spawn_fake_daemon(
        &socket_path,
        FakeScript::new(vec![(
            "status",
            json!({
                "ok": true,
                "data": {
                    "daemon": true,
                    "mpv": false,
                    "filter": true,
                    "disk": {"used": 0, "budget": 25_000_000_000_u64},
                    "last_sync": null,
                    "token_ok": true,
                },
            }),
        )]),
    );

    let output = run_lune(&socket_path, &["status"]).await;
    daemon.abort();

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("filter (non-Russian only): up"),
        "{}",
        stdout(&output)
    );
}
