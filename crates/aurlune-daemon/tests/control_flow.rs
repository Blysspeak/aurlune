//! Proof for T020: the daemon skeleton (`aurluned::serve`) driven
//! end-to-end through `aurlune_core::client` -- lock file, `control.sock`
//! bind, newline-delimited dispatch of `ping` / `sync.run` / `sync.status`,
//! and a `subscribe` connection that sees the resulting `sync` events --
//! all in-process on a temp runtime dir. `sync.run` talks to a local
//! `wiremock` server standing in for the Yandex Music API; this test never
//! touches the real network.
//!
//! Proof for T025: the same in-process daemon, now with a real `player`
//! wired in (a live `Player` over `aurluned::mpv::Mpv`, pointed at a fake
//! mpv IPC socket this test binds and drives itself -- the same shape
//! `tests/player_flow.rs` uses for T024, duplicated locally since
//! integration test binaries are separate crates and cannot share another
//! test file's private helpers). Covers every `Response` shape T025 adds
//! (`play`/`pause`/`toggle`/`stop`/`next`/`prev`/`seek`/`volume`/`state`/
//! `queue.list`/`queue.add`/`queue.remove`/`queue.clear`) plus `subscribe`
//! seeing `track`/`state`/`queue` events.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aurlune_core::catalogue::{db, settings};
use aurlune_core::client::{ClientKind, ConnectOptions, connect};
use aurlune_core::protocol::{
    Command, ErrorCode, EventKind, PlayArgs, QueueAddArgs, QueueRemoveArgs, Response, SeekArgs,
    VolumeArgs,
};
use aurlune_core::sync::runner::SyncRunner;
use aurlune_core::yandex::client::YandexClient;
use aurluned::DaemonConfig;
use aurluned::mpv::Mpv;
use aurluned::notify::NoopNotifier;
use aurluned::player::Player;
use futures::StreamExt;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Polls `connect` with autostart disabled (this test starts `aurluned`
/// itself in-process; autostart's "spawn a subprocess" path must never
/// fire here) until the daemon's bind of `control.sock` is visible, or
/// panics past a generous deadline.
async fn wait_for_socket(socket_path: &Path) -> aurlune_core::client::Client {
    let options = ConnectOptions {
        autostart: false,
        ..ConnectOptions::default()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(client) = connect(socket_path, &options).await {
            return client;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "daemon never bound its control socket at {}",
            socket_path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Serialises every test in this file that touches `AURLUNE_MPV_BIN`
/// (`std::env::set_var` affects the whole process, and each test's
/// background mpv supervisor task keeps re-reading it for as long as that
/// test runs, not just at the one `set_var` call) -- mirrors
/// `tests/fake_mpv.rs`/`tests/player_flow.rs`'s own `ENV_LOCK`.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Points `AURLUNE_MPV_BIN` at a binary that exists on every machine this
/// runs on and exits instantly (the process itself is irrelevant -- this
/// test's fake server stands in for mpv on the IPC socket regardless of
/// what that stub does), holding `ENV_LOCK` until dropped.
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

    async fn next_request(&mut self) -> Value {
        let raw = self
            .lines
            .next_line()
            .await
            .expect("read a line from the client")
            .expect("client closed before sending a request");
        serde_json::from_str(&raw).expect("request line must be valid JSON")
    }

    async fn respond_success(&mut self, request_id: i64) {
        self.send_line(&json!({ "request_id": request_id, "error": "success" }))
            .await;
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

/// Everything one test needs alive for the whole run: the guards/tempdirs
/// nothing else holds a reference to, plus the pieces tests actually touch
/// (`socket_path`, `pool`). Dropping this tears the daemon task down along
/// with its runtime dir.
struct TestDaemon {
    _mpv_bin_guard: MpvBinGuard,
    _runtime_dir: tempfile::TempDir,
    _db_dir: tempfile::TempDir,
    _collection_dir: tempfile::TempDir,
    _covers_dir: tempfile::TempDir,
    socket_path: PathBuf,
    pool: SqlitePool,
    daemon: tokio::task::JoinHandle<()>,
}

impl TestDaemon {
    /// Starts `aurluned::serve` in-process with a real `Player` over a fake
    /// mpv IPC socket, and returns once that socket is bound. `sync_runner`
    /// points at a local `wiremock` 404 (this file's tests do not exercise
    /// sync) so `SyncRunner::new` has something to hold, same as T020's
    /// existing test. Returns the accepted [`FakeSession`] too: `Mpv::spawn`
    /// only ever opens one connection for as long as nothing disconnects,
    /// so every test that drives playback reuses this one session across
    /// every command it issues.
    async fn start() -> (Self, FakeSession) {
        let mpv_bin_guard = MpvBinGuard::set();
        let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
        let socket_path = runtime_dir.path().join("control.sock");
        let lock_path = runtime_dir.path().join("daemon.lock");
        let mpv_socket_path = runtime_dir.path().join("mpv.sock");

        let db_dir = tempfile::tempdir().expect("temp db dir");
        let pool = db::open(db_dir.path().join("aurlune.db"))
            .await
            .expect("open temp catalogue db");

        let collection_dir = tempfile::tempdir().expect("temp collection dir");
        settings::set_collection_root(&pool, collection_dir.path())
            .await
            .expect("pin collection_root to the temp dir");
        let covers_dir = tempfile::tempdir().expect("temp covers dir");

        let yandex_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/account/status"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&yandex_server)
            .await;
        let yandex = YandexClient::with_base_url("test-token", yandex_server.uri())
            .expect("build YandexClient against the local mock server");
        let sync_runner = Arc::new(
            SyncRunner::new(
                pool.clone(),
                yandex,
                "test-token".to_string(),
                collection_dir.path().to_path_buf(),
                covers_dir.path().to_path_buf(),
            )
            .expect("build SyncRunner"),
        );

        let mpv_listener = UnixListener::bind(&mpv_socket_path).expect("bind fake mpv socket");
        let mpv = Mpv::spawn(mpv_socket_path);
        let player = Player::start(pool.clone(), mpv, Box::new(NoopNotifier::default()))
            .await
            .expect("start player");
        player.spawn_event_loop();

        let config = DaemonConfig {
            socket_path: socket_path.clone(),
            lock_path,
            pool: pool.clone(),
            sync_runner,
            player,
        };

        let daemon = tokio::spawn(async move {
            let _ = aurluned::serve(config).await;
        });

        let mpv_session = FakeSession::accept(&mpv_listener).await;

        let test_daemon = TestDaemon {
            _mpv_bin_guard: mpv_bin_guard,
            _runtime_dir: runtime_dir,
            _db_dir: db_dir,
            _collection_dir: collection_dir,
            _covers_dir: covers_dir,
            socket_path,
            pool,
            daemon,
        };
        (test_daemon, mpv_session)
    }

    async fn connect(&self) -> aurlune_core::client::Client {
        wait_for_socket(&self.socket_path).await
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.daemon.abort();
    }
}

/// Inserts a minimal, playable (`liked = 1`, `file_path` set) track row --
/// the same shape `tests/player_flow.rs`'s `insert_playable_track` uses.
async fn insert_playable_track(pool: &SqlitePool, id: i64, title: &str, file_path: &str) {
    sqlx::query(
        "INSERT INTO tracks (id, title, artists, lang_class, source, added_at, liked, \
         file_path, duration_ms) \
         VALUES (?, ?, '[]', 'other', 'sync', '2026-01-01T00:00:00Z', 1, ?, 200000)",
    )
    .bind(id)
    .bind(title)
    .bind(file_path)
    .execute(pool)
    .await
    .expect("insert playable track fixture");
}

/// A catalogued track with no `file_path` -- data-model.md's "a track with
/// `file_path` NULL never enters the queue", exercised by `queue.add`'s
/// `no_file` error path.
async fn insert_track_without_file(pool: &SqlitePool, id: i64, title: &str) {
    sqlx::query(
        "INSERT INTO tracks (id, title, artists, lang_class, source, added_at, liked, \
         duration_ms) \
         VALUES (?, ?, '[]', 'other', 'sync', '2026-01-01T00:00:00Z', 1, 200000)",
    )
    .bind(id)
    .bind(title)
    .execute(pool)
    .await
    .expect("insert fileless track fixture");
}

/// Sends `command` on `client` while concurrently answering the one mpv
/// IPC call it is expected to trigger (`loadfile`/`set_property pause`/
/// `seek`/`set_property volume`) with a bare success. `tokio::join!`, not
/// `tokio::spawn`: both futures run on this same task, interleaved by the
/// executor at their own `.await` points, so `client` and `mpv_session`
/// stay simple `&mut` borrows instead of needing to be moved into and back
/// out of a separate task the way `tests/player_flow.rs`'s per-command
/// `tokio::spawn` calls do.
async fn request_with_mpv_call(
    client: &mut aurlune_core::client::Client,
    command: Command,
    kind: ClientKind,
    mpv_session: &mut FakeSession,
) -> Response {
    let request_future = client.request(command, kind);
    let mpv_future = async {
        let request = mpv_session.next_request().await;
        let request_id = request["request_id"]
            .as_i64()
            .expect("mpv request_id must be an integer");
        mpv_session.respond_success(request_id).await;
    };
    let (response, ()) = tokio::join!(request_future, mpv_future);
    response.expect("control request")
}

fn error_code(response: &Response) -> ErrorCode {
    response
        .error
        .as_ref()
        .unwrap_or_else(|| panic!("expected an error response, got {response:?}"))
        .code
}

fn state_data(response: &Response) -> &Value {
    response
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("expected a data payload, got {response:?}"))
}

#[tokio::test]
async fn ping_sync_run_sync_status_and_subscribe_round_trip_in_process() {
    let (daemon, _mpv_session) = TestDaemon::start().await;

    // ping
    let mut client = daemon.connect().await;
    let ping = client
        .request(Command::Ping, ClientKind::Cli)
        .await
        .expect("ping request");
    assert!(ping.ok, "ping response: {ping:?}");
    assert!(
        ping.data
            .as_ref()
            .and_then(|data| data.get("version"))
            .is_some(),
        "ping data must carry a version: {ping:?}"
    );

    // subscribe to `sync` events on its own connection, ahead of sync.run,
    // so the daemon-side broadcast receiver exists before anything can fire.
    let events_client = daemon.connect().await;
    let (ack, mut events) = events_client
        .subscribe(vec![EventKind::Sync], ClientKind::Cli)
        .await
        .expect("subscribe to sync events");
    assert!(ack.ok, "subscribe ack: {ack:?}");

    // sync.run (blocks this connection until the run finishes -- see
    // `sync_run_response`'s doc in control.rs)
    let run_response = client
        .request(Command::SyncRun, ClientKind::Cli)
        .await
        .expect("sync.run request");
    assert!(run_response.ok, "sync.run response: {run_response:?}");
    let run_id = run_response
        .data
        .as_ref()
        .and_then(|data| data.get("run_id"))
        .and_then(|value| value.as_i64())
        .expect("sync.run response must carry a run_id");

    // sync.status must report the same run, failed fast on the mocked 404.
    let status_response = client
        .request(Command::SyncStatus, ClientKind::Cli)
        .await
        .expect("sync.status request");
    assert!(
        status_response.ok,
        "sync.status response: {status_response:?}"
    );
    let data = status_response
        .data
        .expect("sync.status must carry the last run");
    assert_eq!(data["id"].as_i64(), Some(run_id));
    assert_eq!(data["trigger"].as_str(), Some("manual"));
    assert_eq!(data["outcome"].as_str(), Some("failed"));

    // the subscribed connection must have seen the run start and finish.
    let mut saw_started = false;
    let mut saw_finished = false;
    while !saw_finished {
        let event = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("a sync event before the timeout")
            .expect("the event stream must not end before 'finished'")
            .expect("event line must decode");
        assert_eq!(event.event, EventKind::Sync);
        match event.data["phase"].as_str() {
            Some("started") => saw_started = true,
            Some("finished") => {
                assert_eq!(event.data["outcome"].as_str(), Some("failed"));
                saw_finished = true;
            }
            _ => {}
        }
    }
    assert!(saw_started, "subscriber must see the run start");
}

/// T025 proof: `state`, `play`, `pause`, `toggle`, `seek`, `volume`,
/// `next`, `prev`, `stop` and the full `queue.*` family, each asserted
/// against contracts/control-protocol.md's `data` shape for that command.
#[tokio::test]
async fn playback_and_queue_commands_round_trip_in_process() {
    let (daemon, mut mpv_session) = TestDaemon::start().await;
    insert_playable_track(&daemon.pool, 201, "Track A", "track-a.m4a").await;
    insert_playable_track(&daemon.pool, 202, "Track B", "track-b.m4a").await;
    insert_playable_track(&daemon.pool, 203, "Track C", "track-c.m4a").await;
    insert_track_without_file(&daemon.pool, 204, "Track D").await;

    let mut client = daemon.connect().await;

    // `state` with nothing playing yet: the migration's own player_state
    // defaults (data-model.md), nothing to do with mpv.
    let state = client
        .request(Command::State, ClientKind::Cli)
        .await
        .expect("state request");
    assert!(state.ok, "state response: {state:?}");
    let data = state_data(&state);
    assert_eq!(data["status"], json!("stopped"));
    assert_eq!(data["track"], Value::Null);
    assert_eq!(data["queue_len"], json!(0));
    assert_eq!(data["volume"], json!(100));
    assert_eq!(data["filter_non_russian"], json!(false));

    // `queue.add` two tracks: `queue.list`'s shape, dense 0-based positions.
    let queue_add = client
        .request(
            Command::QueueAdd(QueueAddArgs {
                track_ids: vec![202, 203],
            }),
            ClientKind::Cli,
        )
        .await
        .expect("queue.add request");
    assert!(queue_add.ok, "queue.add response: {queue_add:?}");
    let items = state_data(&queue_add)["items"]
        .as_array()
        .expect("queue.add must carry items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["position"], json!(0));
    assert_eq!(items[0]["track"]["id"], json!(202));
    assert_eq!(items[1]["position"], json!(1));
    assert_eq!(items[1]["track"]["id"], json!(203));

    // `queue.add` a track missing its downloaded file: `no_file`, and the
    // queue this test just built stays exactly as it was (all-or-nothing).
    let queue_add_no_file = client
        .request(
            Command::QueueAdd(QueueAddArgs {
                track_ids: vec![204],
            }),
            ClientKind::Cli,
        )
        .await
        .expect("queue.add (no file) request");
    assert!(!queue_add_no_file.ok);
    assert_eq!(error_code(&queue_add_no_file), ErrorCode::NoFile);

    // `queue.add` an id not in the catalogue at all: `not_found`.
    let queue_add_missing = client
        .request(
            Command::QueueAdd(QueueAddArgs {
                track_ids: vec![999],
            }),
            ClientKind::Cli,
        )
        .await
        .expect("queue.add (missing) request");
    assert!(!queue_add_missing.ok);
    assert_eq!(error_code(&queue_add_missing), ErrorCode::NotFound);

    // `queue.list` on its own.
    let queue_list = client
        .request(Command::QueueList, ClientKind::Cli)
        .await
        .expect("queue.list request");
    assert_eq!(
        state_data(&queue_list)["items"]
            .as_array()
            .expect("items array")
            .len(),
        2
    );

    // `play {}`: queue is checked before shuffle (`player.rs`'s
    // `select_next`), so this deterministically starts track 202.
    let play = request_with_mpv_call(
        &mut client,
        Command::Play(PlayArgs { track_id: None }),
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(play.ok, "play response: {play:?}");
    let data = state_data(&play);
    assert_eq!(data["status"], json!("playing"));
    assert_eq!(data["track"]["id"], json!(202));
    assert_eq!(data["started_by"], json!("cli"));
    assert_eq!(
        data["queue_len"],
        json!(1),
        "202 must be popped off the queue"
    );

    // `pause`.
    let pause = request_with_mpv_call(
        &mut client,
        Command::Pause,
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(pause.ok, "pause response: {pause:?}");
    assert_eq!(state_data(&pause)["status"], json!("paused"));

    // `toggle` (paused -> playing).
    let toggle = request_with_mpv_call(
        &mut client,
        Command::Toggle,
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(toggle.ok, "toggle response: {toggle:?}");
    assert_eq!(state_data(&toggle)["status"], json!("playing"));

    // `seek {position_ms}`.
    let seek = request_with_mpv_call(
        &mut client,
        Command::Seek(SeekArgs { position_ms: 5_000 }),
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(seek.ok, "seek response: {seek:?}");
    assert_eq!(state_data(&seek)["position_ms"], json!(5_000));

    // `volume {level}`.
    let volume = request_with_mpv_call(
        &mut client,
        Command::Volume(VolumeArgs { level: 42 }),
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(volume.ok, "volume response: {volume:?}");
    assert_eq!(state_data(&volume)["volume"], json!(42));

    // `next`: pops 203 off the (now single-entry) queue.
    let next = request_with_mpv_call(
        &mut client,
        Command::Next,
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(next.ok, "next response: {next:?}");
    let data = state_data(&next);
    assert_eq!(data["track"]["id"], json!(203));
    assert_eq!(data["queue_len"], json!(0));

    // `prev`: the journal's previous entry other than the current one is
    // 202 (202 was marked skipped when `next` moved to 203).
    let prev = request_with_mpv_call(
        &mut client,
        Command::Prev,
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(prev.ok, "prev response: {prev:?}");
    assert_eq!(state_data(&prev)["track"]["id"], json!(202));

    // `stop`.
    let stop = request_with_mpv_call(
        &mut client,
        Command::Stop,
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(stop.ok, "stop response: {stop:?}");
    let data = state_data(&stop);
    assert_eq!(data["status"], json!("stopped"));
    assert_eq!(data["track"], Value::Null);

    // `queue.remove {position}` on an out-of-range position: `not_found`.
    let queue_remove_missing = client
        .request(
            Command::QueueRemove(QueueRemoveArgs { position: 0 }),
            ClientKind::Cli,
        )
        .await
        .expect("queue.remove (empty queue) request");
    assert!(!queue_remove_missing.ok);
    assert_eq!(error_code(&queue_remove_missing), ErrorCode::NotFound);

    // `queue.add` three, `queue.remove` the middle one, and check the
    // remaining positions closed the gap (data-model.md: "dense, 0-based").
    client
        .request(
            Command::QueueAdd(QueueAddArgs {
                track_ids: vec![201, 202, 203],
            }),
            ClientKind::Cli,
        )
        .await
        .expect("queue.add (for remove) request");
    let queue_remove = client
        .request(
            Command::QueueRemove(QueueRemoveArgs { position: 1 }),
            ClientKind::Cli,
        )
        .await
        .expect("queue.remove request");
    assert!(queue_remove.ok, "queue.remove response: {queue_remove:?}");
    let items = state_data(&queue_remove)["items"]
        .as_array()
        .expect("items array");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["position"], json!(0));
    assert_eq!(items[0]["track"]["id"], json!(201));
    assert_eq!(items[1]["position"], json!(1));
    assert_eq!(
        items[1]["track"]["id"],
        json!(203),
        "203 must close the gap left by 202"
    );

    // `queue.clear`.
    let queue_clear = client
        .request(Command::QueueClear, ClientKind::Cli)
        .await
        .expect("queue.clear request");
    assert!(queue_clear.ok, "queue.clear response: {queue_clear:?}");
    assert_eq!(queue_clear.data, Some(json!({})));
    let queue_list_after_clear = client
        .request(Command::QueueList, ClientKind::Cli)
        .await
        .expect("queue.list (after clear) request");
    assert_eq!(
        state_data(&queue_list_after_clear)["items"]
            .as_array()
            .expect("items array")
            .len(),
        0
    );
}

/// T025 proof: `subscribe`'s `track`/`state`/`queue` events, raised by
/// [`publish_events_for`] alongside the same commands' own responses.
#[tokio::test]
async fn subscribe_sees_track_state_and_queue_events_from_playback_commands() {
    let (daemon, mut mpv_session) = TestDaemon::start().await;
    insert_playable_track(&daemon.pool, 301, "Track E", "track-e.m4a").await;

    let mut client = daemon.connect().await;

    let events_client = daemon.connect().await;
    let (ack, mut events) = events_client
        .subscribe(
            vec![EventKind::Track, EventKind::State, EventKind::Queue],
            ClientKind::Cli,
        )
        .await
        .expect("subscribe to track/state/queue events");
    assert!(ack.ok, "subscribe ack: {ack:?}");

    // `queue.add` alone raises only `queue` (it never touches `player`, so
    // neither `track` nor `state` changed).
    client
        .request(
            Command::QueueAdd(QueueAddArgs {
                track_ids: vec![301],
            }),
            ClientKind::Cli,
        )
        .await
        .expect("queue.add request");

    // `play {}` pops that queued track: raises `queue` (now empty), `state`
    // (now playing) and `track` (now 301).
    request_with_mpv_call(
        &mut client,
        Command::Play(PlayArgs { track_id: None }),
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;

    let mut saw_queue_emptied = false;
    let mut saw_state_playing = false;
    let mut saw_track_301 = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !(saw_queue_emptied && saw_state_playing && saw_track_301) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "did not see all three event kinds before the timeout \
             (queue_emptied={saw_queue_emptied}, state_playing={saw_state_playing}, \
             track_301={saw_track_301})"
        );
        let event = tokio::time::timeout(remaining, events.next())
            .await
            .expect("an event before the timeout")
            .expect("the event stream must not end")
            .expect("event line must decode");
        match event.event {
            EventKind::Queue => {
                let items = event.data["items"].as_array().expect("queue items array");
                if items.is_empty() {
                    saw_queue_emptied = true;
                }
            }
            EventKind::State => {
                if event.data["status"] == json!("playing") {
                    saw_state_playing = true;
                }
            }
            EventKind::Track => {
                if event.data["id"] == json!(301) {
                    saw_track_301 = true;
                }
            }
            EventKind::Sync => panic!("did not subscribe to sync events"),
        }
    }
}
