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
    Command, ErrorCode, EventKind, LikeArgs, LikesPlayArgs, PlayArgs, QueueAddArgs,
    QueueRemoveArgs, Response, SearchArgs, SeekArgs, VolumeArgs,
};
use aurlune_core::sync::runner::SyncRunner;
use aurlune_core::yandex::client::YandexClient;
use aurluned::DaemonConfig;
use aurluned::mpv::Mpv;
use aurluned::notify::NoopNotifier;
use aurluned::player::Player;
use futures::StreamExt;
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use wiremock::matchers::{method, path, query_param};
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
/// (`socket_path`, `pool`, `yandex_server`). Dropping this tears the daemon
/// task down along with its runtime dir.
struct TestDaemon {
    _mpv_bin_guard: MpvBinGuard,
    _runtime_dir: tempfile::TempDir,
    _db_dir: tempfile::TempDir,
    _collection_dir: tempfile::TempDir,
    _covers_dir: tempfile::TempDir,
    socket_path: PathBuf,
    pool: SqlitePool,
    /// The local server standing in for the real Yandex Music API --
    /// `sync_runner` and the daemon's own `search.yandex`/`like`/`unlike`
    /// handling (T034) are both built against its URI. Kept alive here
    /// (a bare `MockServer::start().await` with nothing mounted yet) so
    /// tests that need Yandex behaviour can `Mock::given(...).mount(&daemon.yandex_server)`
    /// after `start()` returns, each test choosing exactly the endpoints
    /// it needs -- T020's original sync test mounted a blanket
    /// `/account/status` 404 unconditionally here, which left no way for
    /// a later test to mount a *successful* `/account/status` without a
    /// second, permanently-losing mock (wiremock's own tie-break keeps
    /// whichever equal-priority mock was mounted first when several
    /// match the same request).
    yandex_server: MockServer,
    daemon: tokio::task::JoinHandle<()>,
}

impl TestDaemon {
    /// Starts `aurluned::serve` in-process with a real `Player` over a fake
    /// mpv IPC socket, and returns once that socket is bound. `sync_runner`
    /// points at `yandex_server`, a bare local `wiremock` server with
    /// nothing mounted (an unmatched request 404s by wiremock's own
    /// default, which is all T020's original sync test needed -- see
    /// `yandex_server`'s own doc for why nothing is pre-mounted here
    /// anymore). Returns the accepted [`FakeSession`] too: `Mpv::spawn`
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
            yandex_server,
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

/// A catalogued track with an explicit `album_id`/`liked`/`source` --
/// `like`/`unlike`'s tests (T034) need to control all three: the album
/// pairing is what goes out over the wire to Yandex (`track-ids=id:album`),
/// `liked` is the local flag under test, and `source` proves the
/// `claude`-protected `unlike` refusal (data-model.md invariant), none of
/// which `insert_playable_track`'s fixed shape lets a caller pick.
async fn insert_track_with_album(
    pool: &SqlitePool,
    id: i64,
    album_id: i64,
    title: &str,
    liked: bool,
    source: &str,
) {
    sqlx::query(
        "INSERT INTO tracks (id, album_id, title, artists, lang_class, source, added_at, \
         liked, duration_ms) \
         VALUES (?, ?, ?, '[]', 'other', ?, '2026-01-01T00:00:00Z', ?, 200000)",
    )
    .bind(id)
    .bind(album_id)
    .bind(title)
    .bind(source)
    .bind(liked)
    .execute(pool)
    .await
    .expect("insert track-with-album fixture");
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
    // This test does not exercise a successful sync -- `sync.run` below is
    // expected to fail on this mocked 404, same as when `start()` mounted
    // this same response unconditionally (see `yandex_server`'s doc for
    // why that moved here).
    Mock::given(method("GET"))
        .and(path("/account/status"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&daemon.yandex_server)
        .await;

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
    assert_eq!(data["filter_non_russian"], json!(true));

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

/// T034 proof: `search` (local catalogue, via `catalogue::tracks::search_local`)
/// and `search.yandex` (remote, via the new `SyncRunner::search` ->
/// `yandex::search::search_tracks`), each asserted against
/// contracts/control-protocol.md's `{items: [...]}` shape.
#[tokio::test]
async fn search_local_and_search_yandex_round_trip_in_process() {
    let (daemon, _mpv_session) = TestDaemon::start().await;
    insert_playable_track(&daemon.pool, 401, "Gruppa Krovi", "kino.m4a").await;
    insert_playable_track(&daemon.pool, 402, "Some Other Song", "other.m4a").await;

    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("text", "kaleo"))
        .and(query_param("type", "track"))
        .and(query_param("page", "0"))
        .and(query_param("page-size", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": {
                "type": "track",
                "text": "kaleo",
                "tracks": {
                    "total": 1,
                    "perPage": 20,
                    "results": [{
                        "id": 999888,
                        "title": "Way Down We Go",
                        "artists": [{"id": 1, "name": "KALEO"}],
                        "albums": [{
                            "id": 555111,
                            "title": "A/B",
                            "genre": "indie",
                            "year": 2016,
                        }],
                        "durationMs": 254000,
                        "lyricsAvailable": true,
                    }],
                },
            },
        })))
        .expect(1)
        .mount(&daemon.yandex_server)
        .await;

    let mut client = daemon.connect().await;

    // `search`: only the matching local track comes back.
    let local_hit = client
        .request(
            Command::Search(SearchArgs {
                text: "Krovi".to_string(),
                limit: None,
            }),
            ClientKind::Cli,
        )
        .await
        .expect("search request");
    assert!(local_hit.ok, "search response: {local_hit:?}");
    let items = state_data(&local_hit)["items"]
        .as_array()
        .expect("search items array")
        .clone();
    assert_eq!(
        items.len(),
        1,
        "expected exactly one local match: {items:?}"
    );
    assert_eq!(items[0]["id"], json!(401));
    assert_eq!(items[0]["title"], json!("Gruppa Krovi"));

    // `search` with no match: still `ok`, an empty `items` (contract's
    // exit-4-on-empty behaviour is the CLI's job, not the daemon's).
    let local_miss = client
        .request(
            Command::Search(SearchArgs {
                text: "zzz-nothing-matches-zzz".to_string(),
                limit: None,
            }),
            ClientKind::Cli,
        )
        .await
        .expect("search request");
    assert!(local_miss.ok, "search response: {local_miss:?}");
    assert!(
        state_data(&local_miss)["items"]
            .as_array()
            .expect("search items array")
            .is_empty()
    );

    // `search.yandex`: the remote `track_remote` shape (`album_id` present,
    // no `lang`/`liked`/`source`/`file_present`).
    let remote_hit = client
        .request(
            Command::SearchYandex(SearchArgs {
                text: "kaleo".to_string(),
                limit: Some(5),
            }),
            ClientKind::Cli,
        )
        .await
        .expect("search.yandex request");
    assert!(remote_hit.ok, "search.yandex response: {remote_hit:?}");
    let remote_items = state_data(&remote_hit)["items"]
        .as_array()
        .expect("search.yandex items array")
        .clone();
    assert_eq!(
        remote_items.len(),
        1,
        "expected one remote hit: {remote_items:?}"
    );
    assert_eq!(remote_items[0]["id"], json!(999888));
    assert_eq!(remote_items[0]["album_id"], json!(555111));
    assert_eq!(remote_items[0]["title"], json!("Way Down We Go"));
    assert_eq!(remote_items[0]["artists"], json!(["KALEO"]));
    assert_eq!(remote_items[0]["album"], json!("A/B"));
}

/// T034 proof: `like`/`unlike`, both the local write and the live Yandex
/// call, plus FR-017's pending-queue fallback when the live call fails,
/// and the `not_found`/`bad_args`/`no current track` error paths.
#[tokio::test]
async fn like_and_unlike_round_trip_in_process() {
    let (daemon, _mpv_session) = TestDaemon::start().await;
    insert_track_with_album(&daemon.pool, 501, 777, "Track To Like", false, "sync").await;
    insert_track_with_album(&daemon.pool, 502, 888, "Claude Pick", true, "claude").await;

    Mock::given(method("GET"))
        .and(path("/account/status"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": { "account": { "uid": 555 } },
        })))
        .mount(&daemon.yandex_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/users/555/likes/tracks/add-multiple"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&daemon.yandex_server)
        .await;
    // The `unlike` endpoint is left unmocked on purpose: an unmatched
    // wiremock request 404s by default, which is exactly the "Yandex
    // rejected the call" half of FR-017's pending-queue fallback this
    // test wants to exercise for `unlike`, without a second, redundant
    // explicit-500 mock.

    let mut client = daemon.connect().await;

    // `like` by explicit track_id: local flag flips, remote succeeds.
    let like_response = client
        .request(
            Command::Like(LikeArgs {
                track_id: Some(501),
            }),
            ClientKind::Cli,
        )
        .await
        .expect("like request");
    assert!(like_response.ok, "like response: {like_response:?}");
    let like_data = state_data(&like_response);
    assert_eq!(like_data["track_id"], json!(501));
    assert_eq!(like_data["liked"], json!(true));
    assert_eq!(like_data["remote"], json!("ok"));

    let liked_row = sqlx::query("SELECT liked, liked_at FROM tracks WHERE id = 501")
        .fetch_one(&daemon.pool)
        .await
        .expect("read back track 501");
    let liked: i64 = liked_row.try_get("liked").expect("liked column");
    let liked_at: Option<String> = liked_row.try_get("liked_at").expect("liked_at column");
    assert_eq!(liked, 1, "track 501 must be liked locally");
    assert!(liked_at.is_some(), "liked_at must be set on first like");

    // `unlike` by explicit track_id: local flag flips back, remote call
    // fails (unmocked -> 404) so the outcome is `pending` and a
    // `pending_likes` row is queued for the next sync (FR-017).
    let unlike_response = client
        .request(
            Command::Unlike(LikeArgs {
                track_id: Some(501),
            }),
            ClientKind::Cli,
        )
        .await
        .expect("unlike request");
    assert!(unlike_response.ok, "unlike response: {unlike_response:?}");
    let unlike_data = state_data(&unlike_response);
    assert_eq!(unlike_data["track_id"], json!(501));
    assert_eq!(unlike_data["liked"], json!(false));
    assert_eq!(unlike_data["remote"], json!("pending"));

    let unliked_row = sqlx::query("SELECT liked, unliked_at FROM tracks WHERE id = 501")
        .fetch_one(&daemon.pool)
        .await
        .expect("read back track 501 after unlike");
    let liked_after: i64 = unliked_row.try_get("liked").expect("liked column");
    let unliked_at: Option<String> = unliked_row
        .try_get("unliked_at")
        .expect("unliked_at column");
    assert_eq!(liked_after, 0, "track 501 must be unliked locally");
    assert!(unliked_at.is_some(), "unliked_at must be set after unlike");

    let pending_row =
        sqlx::query("SELECT track_id, album_id, action FROM pending_likes WHERE track_id = 501")
            .fetch_one(&daemon.pool)
            .await
            .expect("pending_likes must have queued the failed unlike");
    let pending_track_id: i64 = pending_row.try_get("track_id").expect("track_id column");
    let pending_album_id: i64 = pending_row.try_get("album_id").expect("album_id column");
    let pending_action: String = pending_row.try_get("action").expect("action column");
    assert_eq!(pending_track_id, 501);
    assert_eq!(pending_album_id, 777);
    assert_eq!(pending_action, "unlike");

    // `unlike` on a `source='claude'` track is refused (data-model.md
    // invariant), not silently marked unliked.
    let claude_response = client
        .request(
            Command::Unlike(LikeArgs {
                track_id: Some(502),
            }),
            ClientKind::Cli,
        )
        .await
        .expect("unlike request against a claude-sourced track");
    assert!(
        !claude_response.ok,
        "unlike must refuse a claude-sourced track: {claude_response:?}"
    );
    assert_eq!(error_code(&claude_response), ErrorCode::BadArgs);

    // `like`/`unlike` against an unknown id.
    let missing_response = client
        .request(
            Command::Like(LikeArgs {
                track_id: Some(999_999),
            }),
            ClientKind::Cli,
        )
        .await
        .expect("like request against an unknown track");
    assert!(
        !missing_response.ok,
        "expected an error: {missing_response:?}"
    );
    assert_eq!(error_code(&missing_response), ErrorCode::NotFound);

    // `like` with no `track_id` and nothing playing: no current track to
    // target.
    let no_current_response = client
        .request(Command::Like(LikeArgs { track_id: None }), ClientKind::Cli)
        .await
        .expect("like request with no track_id and nothing playing");
    assert!(
        !no_current_response.ok,
        "expected an error: {no_current_response:?}"
    );
    assert_eq!(error_code(&no_current_response), ErrorCode::NotFound);
}

/// The shell menu's commands: `likes.list` falls back to the catalogue
/// when Yandex is down, `likes.play` plays the pick and queues the likes
/// after it that can play from disk, and `volume` hands mpv the loudness
/// curve while `state` keeps reporting the level asked for.
#[tokio::test]
async fn likes_list_likes_play_and_volume_round_trip_in_process() {
    let (daemon, mut mpv_session) = TestDaemon::start().await;
    insert_playable_track(&daemon.pool, 301, "One", "one.m4a").await;
    insert_playable_track(&daemon.pool, 302, "Two", "two.m4a").await;
    insert_track_without_file(&daemon.pool, 303, "Three").await;
    insert_playable_track(&daemon.pool, 304, "Four", "four.m4a").await;
    let mut client = daemon.connect().await;

    // No Yandex mocks mounted: every request 404s, so the list is the
    // catalogue's own, same liked_at everywhere, then id descending.
    let list = client
        .request(Command::LikesList, ClientKind::Cli)
        .await
        .expect("likes.list request");
    assert!(list.ok, "likes.list response: {list:?}");
    assert_eq!(state_data(&list)["live"], json!(false));
    let ids: Vec<i64> = state_data(&list)["tracks"]
        .as_array()
        .expect("likes.list carries tracks")
        .iter()
        .filter_map(|track| track["id"].as_i64())
        .collect();
    assert_eq!(ids, vec![304, 303, 302, 301]);

    let play_request = client.request(
        Command::LikesPlay(LikesPlayArgs { track_id: 304 }),
        ClientKind::Cli,
    );
    let mpv_side = async {
        let request = mpv_session.next_request().await;
        let request_id = request["request_id"].as_i64().expect("request id");
        mpv_session.respond_success(request_id).await;
        request
    };
    let (play, loadfile) = tokio::join!(play_request, mpv_side);
    let play = play.expect("likes.play request");
    assert!(play.ok, "likes.play response: {play:?}");
    assert_eq!(loadfile["command"][0], json!("loadfile"));
    assert!(
        loadfile["command"][1]
            .as_str()
            .is_some_and(|path| path.ends_with("four.m4a")),
        "likes.play loads the pick: {loadfile}"
    );
    assert_eq!(state_data(&play)["track"]["id"], json!(304));
    // 303 has no file: data-model.md keeps it out of the queue.
    let queued: Vec<i64> = sqlx::query_scalar("SELECT track_id FROM queue ORDER BY position")
        .fetch_all(&daemon.pool)
        .await
        .expect("read the queue");
    assert_eq!(queued, vec![302, 301]);

    let volume_request = client.request(Command::Volume(VolumeArgs { level: 50 }), ClientKind::Cli);
    let mpv_side = async {
        let request = mpv_session.next_request().await;
        let request_id = request["request_id"].as_i64().expect("request id");
        mpv_session.respond_success(request_id).await;
        request
    };
    let (volume, set_volume) = tokio::join!(volume_request, mpv_side);
    let volume = volume.expect("volume request");
    assert!(volume.ok, "volume response: {volume:?}");
    assert_eq!(state_data(&volume)["volume"], json!(50));
    assert_eq!(set_volume["command"][1], json!("volume"));
    let mpv_level = set_volume["command"][2]
        .as_f64()
        .expect("mpv volume is a number");
    assert!(
        (mpv_level - 68.04).abs() < 0.01,
        "50 of loudness is mpv volume 68, got {mpv_level}"
    );

    // Picking a like while paused: mpv keeps `pause` across `loadfile`, so
    // the new track must be unpaused or it loads and stays silent.
    let pause = request_with_mpv_call(
        &mut client,
        Command::Pause,
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(pause.ok, "pause response: {pause:?}");
    let play_request = client.request(
        Command::LikesPlay(LikesPlayArgs { track_id: 302 }),
        ClientKind::Cli,
    );
    let mpv_side = async {
        let mut seen = Vec::new();
        for _ in 0..2 {
            let request = tokio::time::timeout(Duration::from_secs(5), mpv_session.next_request())
                .await
                .expect("mpv got no unpause after loading the pick");
            let request_id = request["request_id"].as_i64().expect("request id");
            mpv_session.respond_success(request_id).await;
            seen.push(request["command"].clone());
        }
        seen
    };
    let (play, seen) = tokio::join!(play_request, mpv_side);
    let play = play.expect("likes.play request");
    assert!(play.ok, "likes.play after pause: {play:?}");
    assert_eq!(state_data(&play)["status"], json!("playing"));
    assert_eq!(seen[0][0], json!("loadfile"));
    assert_eq!(seen[1], json!(["set_property", "pause", false]));
}
