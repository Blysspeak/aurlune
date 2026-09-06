//! Proof for T023: `aurluned::mpv::Mpv` driven against a fake mpv IPC
//! server (a plain `UnixListener` this test binds and drives itself,
//! standing in for the real mpv process) -- asserts the exact wire shape
//! of outgoing commands (`{"command": [...], "request_id": n}`, ids
//! strictly increasing), that responses resolve `loadfile` /
//! `set_property pause` / `seek` / `observe_property` calls correctly
//! (success and mpv-rejected), that unsolicited `property-change` /
//! `end-file` lines turn into [`MpvEvent`]s, and that a dropped session
//! makes `Mpv` respawn and reconnect (`MpvEvent::Reconnected`) rather than
//! dying. `AURLUNE_MPV_BIN` is pointed at `/usr/bin/true` throughout: the
//! process `Mpv::spawn` launches never matters here, only the socket this
//! test's fake server binds in its place.

use std::path::Path;
use std::time::Duration;

use aurluned::mpv::{EndFileReason, LoadMode, Mpv, MpvError, MpvEvent};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// Serialises every test in this file that touches `AURLUNE_MPV_BIN`
/// (`std::env::set_var` affects the whole process, and each test's
/// background supervisor task keeps re-reading it for as long as that
/// test runs, not just at the one `set_var` call) -- mirrors `config.rs`'s
/// `ENV_LOCK` pattern.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Points `AURLUNE_MPV_BIN` at a binary that exists on every machine this
/// runs on and exits instantly, holding `ENV_LOCK` until dropped so no
/// other test's `Mpv` supervisor can observe a different value mid-run,
/// then restores the prior value.
struct MpvBinGuard {
    previous: Option<std::ffi::OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl MpvBinGuard {
    fn set() -> Self {
        let lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("AURLUNE_MPV_BIN");
        // Safety: `_lock` holds `ENV_LOCK` for this whole scope, so no
        // other thread observes a torn write.
        unsafe { std::env::set_var("AURLUNE_MPV_BIN", "/usr/bin/true") };
        MpvBinGuard {
            previous,
            _lock: lock,
        }
    }
}

impl Drop for MpvBinGuard {
    fn drop(&mut self) {
        match &self.previous {
            // Safety: see `set`.
            Some(value) => unsafe { std::env::set_var("AURLUNE_MPV_BIN", value) },
            None => unsafe { std::env::remove_var("AURLUNE_MPV_BIN") },
        }
    }
}

/// One accepted fake-mpv connection, split for concurrent read/write.
struct FakeSession {
    lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

impl FakeSession {
    async fn accept(listener: &UnixListener) -> Self {
        let (stream, _addr) = listener.accept().await.expect("accept a connection");
        let (read_half, writer) = stream.into_split();
        FakeSession {
            lines: BufReader::new(read_half).lines(),
            writer,
        }
    }

    /// Reads the next request line and parses it as JSON, panicking (test
    /// failure) if the peer closed instead of sending one.
    async fn next_request(&mut self) -> Value {
        let raw = self
            .lines
            .next_line()
            .await
            .expect("read a line from the client")
            .expect("client closed before sending a request");
        serde_json::from_str(&raw).expect("request line must be valid JSON")
    }

    async fn respond_success(&mut self, request_id: i64, data: Option<Value>) {
        let mut payload = json!({ "request_id": request_id, "error": "success" });
        if let Some(data) = data {
            payload["data"] = data;
        }
        self.send_line(&payload).await;
    }

    async fn respond_error(&mut self, request_id: i64, error: &str) {
        self.send_line(&json!({ "request_id": request_id, "error": error }))
            .await;
    }

    async fn push_event(&mut self, event: Value) {
        self.send_line(&event).await;
    }

    async fn send_line(&mut self, value: &Value) {
        let mut line = serde_json::to_string(value).expect("encode fake mpv line");
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write fake mpv line");
    }
}

fn bind_fake_server(socket_path: &Path) -> UnixListener {
    UnixListener::bind(socket_path).expect("bind fake mpv socket")
}

#[tokio::test]
async fn loadfile_and_set_pause_carry_correct_command_framing() {
    let _mpv_bin = MpvBinGuard::set();
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("mpv.sock");

    let listener = bind_fake_server(&socket_path);
    let mpv = Mpv::spawn(socket_path.clone());

    let mut session = FakeSession::accept(&listener).await;

    let call = tokio::spawn({
        let mpv = mpv.clone();
        async move {
            mpv.loadfile("/music/Zemfira/01 Skazka.m4a", LoadMode::Replace)
                .await
        }
    });

    let request = session.next_request().await;
    assert_eq!(
        request["command"],
        json!(["loadfile", "/music/Zemfira/01 Skazka.m4a", "replace"])
    );
    let request_id = request["request_id"]
        .as_i64()
        .expect("request_id must be an integer");
    assert_eq!(request_id, 1, "first request on a fresh session is id 1");

    session.respond_success(request_id, None).await;
    let result = call.await.expect("loadfile task must not panic");
    assert_eq!(result.expect("loadfile must resolve Ok"), Value::Null);

    // A second command on the same session must carry a strictly greater
    // request_id -- ids are per-session-monotonic, not per-command-kind.
    let call = tokio::spawn({
        let mpv = mpv.clone();
        async move { mpv.set_pause(true).await }
    });
    let request = session.next_request().await;
    assert_eq!(request["command"], json!(["set_property", "pause", true]));
    let second_id = request["request_id"].as_i64().expect("request_id");
    assert!(
        second_id > request_id,
        "request ids must strictly increase: {request_id} then {second_id}"
    );
    session.respond_success(second_id, None).await;
    call.await
        .expect("set_pause task must not panic")
        .expect("set_pause must resolve Ok");
}

#[tokio::test]
async fn seek_and_observe_property_carry_correct_command_framing() {
    let _mpv_bin = MpvBinGuard::set();
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("mpv.sock");

    let listener = bind_fake_server(&socket_path);
    let mpv = Mpv::spawn(socket_path.clone());
    let mut session = FakeSession::accept(&listener).await;

    let call = tokio::spawn({
        let mpv = mpv.clone();
        async move { mpv.seek(42.5, "absolute").await }
    });
    let request = session.next_request().await;
    assert_eq!(request["command"], json!(["seek", 42.5, "absolute"]));
    let request_id = request["request_id"].as_i64().expect("request_id");
    session.respond_success(request_id, None).await;
    call.await
        .expect("seek task")
        .expect("seek must resolve Ok");

    for (id, name) in [(1i64, "time-pos"), (2, "duration"), (3, "eof-reached")] {
        let call = tokio::spawn({
            let mpv = mpv.clone();
            async move { mpv.observe_property(id, name).await }
        });
        let request = session.next_request().await;
        assert_eq!(request["command"], json!(["observe_property", id, name]));
        let request_id = request["request_id"].as_i64().expect("request_id");
        session.respond_success(request_id, None).await;
        call.await
            .expect("observe_property task")
            .unwrap_or_else(|error| panic!("observe_property({name}) must resolve Ok: {error}"));
    }
}

#[tokio::test]
async fn mpv_rejection_surfaces_as_mpv_error() {
    let _mpv_bin = MpvBinGuard::set();
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("mpv.sock");

    let listener = bind_fake_server(&socket_path);
    let mpv = Mpv::spawn(socket_path.clone());
    let mut session = FakeSession::accept(&listener).await;

    let call = tokio::spawn({
        let mpv = mpv.clone();
        async move { mpv.loadfile("/music/missing.m4a", LoadMode::Replace).await }
    });
    let request = session.next_request().await;
    let request_id = request["request_id"].as_i64().expect("request_id");
    session
        .respond_error(request_id, "property unavailable")
        .await;

    let result = call.await.expect("loadfile task must not panic");
    match result {
        Err(MpvError::Mpv(message)) => assert_eq!(message, "property unavailable"),
        other => panic!("expected MpvError::Mpv, got {other:?}"),
    }
}

#[tokio::test]
async fn property_change_and_end_file_events_parse_correctly() {
    let _mpv_bin = MpvBinGuard::set();
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("mpv.sock");

    let listener = bind_fake_server(&socket_path);
    let mpv = Mpv::spawn(socket_path.clone());
    // Subscribe before the fake server can push anything, per `subscribe`'s
    // own doc: events sent before a receiver exists are lost.
    let mut events = mpv.subscribe();
    let mut session = FakeSession::accept(&listener).await;

    session
        .push_event(json!({
            "event": "property-change",
            "id": 1,
            "name": "time-pos",
            "data": 12.5
        }))
        .await;
    match next_event(&mut events).await {
        MpvEvent::PropertyChange { name, data } => {
            assert_eq!(name, "time-pos");
            assert_eq!(data, json!(12.5));
        }
        other => panic!("expected PropertyChange, got {other:?}"),
    }

    session
        .push_event(json!({ "event": "end-file", "reason": "eof" }))
        .await;
    match next_event(&mut events).await {
        MpvEvent::EndFile { reason } => assert_eq!(reason, EndFileReason::Eof),
        other => panic!("expected EndFile, got {other:?}"),
    }

    session
        .push_event(json!({
            "event": "end-file",
            "reason": "error",
            "file_error": "decoding failed"
        }))
        .await;
    match next_event(&mut events).await {
        MpvEvent::EndFile { reason } => {
            assert_eq!(reason, EndFileReason::Error("decoding failed".to_string()))
        }
        other => panic!("expected EndFile, got {other:?}"),
    }
}

#[tokio::test]
async fn a_dropped_session_makes_mpv_respawn_and_reconnect() {
    let _mpv_bin = MpvBinGuard::set();
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("mpv.sock");

    let listener = bind_fake_server(&socket_path);
    let mpv = Mpv::spawn(socket_path.clone());
    let mut events = mpv.subscribe();

    let first_session = FakeSession::accept(&listener).await;
    // Dropping both halves closes the connection from mpv's side, exactly
    // like the real player exiting.
    drop(first_session);

    // A fresh mpv generation must reconnect to the same socket path (the
    // fake server's listener is still bound and accepts again) and this
    // module must report it.
    let mut second_session = FakeSession::accept(&listener).await;
    assert!(
        matches!(next_event(&mut events).await, MpvEvent::Reconnected),
        "a respawn after disconnect must emit MpvEvent::Reconnected"
    );

    // The reconnected session must still serve requests normally.
    let call = tokio::spawn({
        let mpv = mpv.clone();
        async move { mpv.loadfile("/music/resume.m4a", LoadMode::Replace).await }
    });
    let request = second_session.next_request().await;
    assert_eq!(
        request["command"],
        json!(["loadfile", "/music/resume.m4a", "replace"])
    );
    let request_id = request["request_id"].as_i64().expect("request_id");
    second_session.respond_success(request_id, None).await;
    call.await
        .expect("loadfile task")
        .expect("loadfile after reconnect must resolve Ok");
}

async fn next_event(events: &mut tokio::sync::broadcast::Receiver<MpvEvent>) -> MpvEvent {
    tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("an event before the timeout")
        .expect("event channel must not lag or close")
}

/// Polls [`Mpv::is_connected`] every 20ms until it equals `expected` or 2s
/// elapse, panicking (test failure) on timeout -- there is no other
/// synchronisation point for a background supervisor flipping an atomic.
async fn wait_for_connected(mpv: &Mpv, expected: bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if mpv.is_connected() == expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "is_connected() did not become {expected} before the timeout"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn is_connected_tracks_the_live_session() {
    let _mpv_bin = MpvBinGuard::set();
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let socket_path = runtime_dir.path().join("mpv.sock");

    let listener = bind_fake_server(&socket_path);
    let mpv = Mpv::spawn(socket_path.clone());

    let first_session = FakeSession::accept(&listener).await;
    wait_for_connected(&mpv, true).await;

    // Dropping the session from mpv's side must flip the flag back to
    // false, not just leave it stuck at whatever the last session set.
    drop(first_session);
    wait_for_connected(&mpv, false).await;

    let _second_session = FakeSession::accept(&listener).await;
    wait_for_connected(&mpv, true).await;
}

#[tokio::test]
async fn spawn_creates_the_socket_parent_dir() {
    let _mpv_bin = MpvBinGuard::set();
    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let nested_dir = runtime_dir.path().join("nested");
    let socket_path = nested_dir.join("mpv.sock");
    assert!(!nested_dir.exists(), "the nested dir must not pre-exist");

    // No listener bound here on purpose: the stub binary
    // (`AURLUNE_MPV_BIN`, `/usr/bin/true`) never binds `socket_path`
    // itself, so this only proves `spawn_and_connect` creates the parent
    // directory before that (failed) connect attempt, not a full session.
    let _mpv = Mpv::spawn(socket_path);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if nested_dir.is_dir() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the socket's parent directory was never created"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
