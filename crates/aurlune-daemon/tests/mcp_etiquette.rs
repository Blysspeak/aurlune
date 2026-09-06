//! Proof for T039: shared-daemon etiquette (contracts/mcp-tools.md) and the
//! `download` command's disk-budget refusal.
//!
//! Same in-process daemon shape `tests/control_flow.rs`/`tests/journal_sources.rs`
//! use (a real `Player` over a fake mpv IPC socket, no real desktop
//! session; `sync_runner` points at a local `wiremock` server, mounted
//! with only the routes each test needs), duplicated locally since
//! integration test binaries are separate crates and cannot share another
//! test file's private helpers.
//!
//! Two independent behaviours:
//!
//! - `state` (`state_data` in `control.rs`) now carries `can_autostart`
//!   alongside the already-existing `started_by`: one client (`mcp:A`)
//!   starts playback, a second (`mcp:B`) reads `state` on its own
//!   connection and must see `started_by: "mcp:A"` and
//!   `can_autostart: false` while A is still playing -- exactly
//!   mcp-tools.md's own etiquette rule ("if `status == playing` and
//!   `started_by` is not you, do not start/stop/replace music"). The same
//!   test then drives the other two `can_autostart` branches this task
//!   introduces: `stopped` is always eligible, and `paused` becomes
//!   eligible once `paused_at` is older than `autostart_idle_minutes`
//!   (backdated directly in `player_state` here, since waiting out a real
//!   idle window in a test would be both slow and nondeterministic).
//! - `download {track_id, album_id}` refused by the disk budget answers
//!   `error.code = "over_budget"` with `need`/`free`, via the same
//!   metadata/download-info/XML-ticket/direct-fetch chain
//!   `tests/sync_runner.rs` (aurlune-core) already proves for a whole sync
//!   batch, here driven for one ad-hoc track through the control socket.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use aurlune_core::catalogue::{db, settings};
use aurlune_core::client::{ClientKind, ConnectOptions, connect};
use aurlune_core::protocol::{Command, DownloadArgs, ErrorCode, PlayArgs};
use aurlune_core::sync::runner::SyncRunner;
use aurlune_core::yandex::client::YandexClient;
use aurluned::DaemonConfig;
use aurluned::mpv::Mpv;
use aurluned::notify::NoopNotifier;
use aurluned::player::Player;
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serialises every test in this file that touches `AURLUNE_MPV_BIN` --
/// mirrors `tests/control_flow.rs`/`tests/journal_sources.rs`'s own
/// `ENV_LOCK`.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Points `AURLUNE_MPV_BIN` at a binary that exists on every machine this
/// runs on and exits instantly -- the fake mpv IPC session below stands in
/// for the real process regardless of what that stub does.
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
        let mut line =
            serde_json::to_string(&json!({ "request_id": request_id, "error": "success" }))
                .expect("encode fake mpv line");
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write fake mpv line");
    }

    /// Answers whatever mpv request is next in flight (`loadfile`,
    /// `set_property pause`, ...) with a bare success -- every playback
    /// command this test drives triggers exactly one, and none of them
    /// care about its exact shape (that is `tests/player_flow.rs`'s job).
    async fn ack_next_request(&mut self) {
        let request = self.next_request().await;
        let request_id = request["request_id"]
            .as_i64()
            .expect("mpv request_id must be an integer");
        self.respond_success(request_id).await;
    }
}

/// Polls `connect` with autostart disabled (this test starts `aurluned`
/// itself in-process; autostart's "spawn a subprocess" path must never
/// fire here) until the daemon's bind of `control.sock` is visible, or
/// panics past a generous deadline.
async fn wait_for_socket(socket_path: &Path) -> aurlune_core::client::Client {
    let options = ConnectOptions {
        autostart: false,
        ..ConnectOptions::default()
    };
    let deadline = std::time::Instant::now() + StdDuration::from_secs(5);
    loop {
        if let Ok(client) = connect(socket_path, &options).await {
            return client;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "daemon never bound its control socket at {}",
            socket_path.display()
        );
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
}

/// Everything one test needs alive for the whole run -- the same shape
/// `tests/control_flow.rs`'s own `TestDaemon` uses.
struct TestDaemon {
    _mpv_bin_guard: MpvBinGuard,
    _runtime_dir: tempfile::TempDir,
    _db_dir: tempfile::TempDir,
    _collection_dir: tempfile::TempDir,
    _covers_dir: tempfile::TempDir,
    socket_path: PathBuf,
    pool: SqlitePool,
    yandex_server: MockServer,
    daemon: tokio::task::JoinHandle<()>,
}

impl TestDaemon {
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
            .expect("build SyncRunner")
            .with_download_scheme("http"),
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
/// the same shape `tests/player_flow.rs`/`tests/control_flow.rs`'s own
/// `insert_playable_track` uses.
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

/// Sends `command` as `kind` over the control socket while concurrently
/// acking the one mpv IPC call it must trigger -- the same `tokio::join!`
/// shape `tests/control_flow.rs`'s own `request_with_mpv_call` uses.
async fn send_with_mpv_ack(
    client: &mut aurlune_core::client::Client,
    command: Command,
    kind: ClientKind,
    mpv_session: &mut FakeSession,
) -> aurlune_core::protocol::Response {
    let request_future = client.request(command, kind);
    let mpv_future = mpv_session.ack_next_request();
    let (response, ()) = tokio::join!(request_future, mpv_future);
    response.expect("control request")
}

/// Backdates `player_state.paused_at` directly -- the only way to exercise
/// the "paused longer than `autostart_idle_minutes`" branch of
/// `can_autostart` without a test actually sleeping out a real idle
/// window.
async fn backdate_paused_at(pool: &SqlitePool, minutes_ago: i64) {
    let paused_at = (Utc::now() - Duration::minutes(minutes_ago)).to_rfc3339();
    sqlx::query("UPDATE player_state SET paused_at = ? WHERE id = 1")
        .bind(paused_at)
        .execute(pool)
        .await
        .expect("backdate paused_at fixture");
}

#[tokio::test]
async fn state_reflects_another_sessions_playback_and_autostart_eligibility() {
    let (daemon, mut mpv_session) = TestDaemon::start().await;
    insert_playable_track(&daemon.pool, 301, "Track A", "track-301.m4a").await;

    let mut client_a = daemon.connect().await;
    let mut client_b = daemon.connect().await;

    // mcp:A starts playback.
    let play_response = send_with_mpv_ack(
        &mut client_a,
        Command::Play(PlayArgs {
            track_id: Some(301),
        }),
        ClientKind::Mcp("A".to_string()),
        &mut mpv_session,
    )
    .await;
    assert!(play_response.ok, "play response: {play_response:?}");

    // mcp:B reads `state` on its own connection: must see A's session as
    // `started_by` and refuse to think it may autostart while A plays.
    let state_response = client_b
        .request(Command::State, ClientKind::Mcp("B".to_string()))
        .await
        .expect("state request from mcp:B");
    assert!(state_response.ok, "state response: {state_response:?}");
    let data = state_response.data.expect("state data");
    assert_eq!(data["status"], json!("playing"));
    assert_eq!(data["started_by"], json!("mcp:A"));
    assert_eq!(
        data["can_autostart"],
        json!(false),
        "playing must never be autostart-eligible: {data:?}"
    );

    // A pauses: freshly paused (well inside the default 30-minute idle
    // window) still refuses autostart.
    let pause_response = send_with_mpv_ack(
        &mut client_a,
        Command::Pause,
        ClientKind::Mcp("A".to_string()),
        &mut mpv_session,
    )
    .await;
    assert!(pause_response.ok, "pause response: {pause_response:?}");

    let just_paused_state = client_b
        .request(Command::State, ClientKind::Mcp("B".to_string()))
        .await
        .expect("state request just after pausing");
    let data = just_paused_state.data.expect("state data");
    assert_eq!(data["status"], json!("paused"));
    assert_eq!(
        data["can_autostart"],
        json!(false),
        "freshly paused must not be autostart-eligible yet: {data:?}"
    );

    // Backdate `paused_at` past a tiny `autostart_idle_minutes`: now it
    // must flip to eligible.
    settings::set_autostart_idle_minutes(&daemon.pool, 1)
        .await
        .expect("set a tiny autostart_idle_minutes");
    backdate_paused_at(&daemon.pool, 5).await;

    let long_paused_state = client_b
        .request(Command::State, ClientKind::Mcp("B".to_string()))
        .await
        .expect("state request after backdating paused_at");
    let data = long_paused_state.data.expect("state data");
    assert_eq!(data["status"], json!("paused"));
    assert_eq!(
        data["can_autostart"],
        json!(true),
        "paused past autostart_idle_minutes must be autostart-eligible: {data:?}"
    );

    // Stopped is always autostart-eligible, regardless of idle timing.
    let stop_response = send_with_mpv_ack(
        &mut client_a,
        Command::Stop,
        ClientKind::Mcp("A".to_string()),
        &mut mpv_session,
    )
    .await;
    assert!(stop_response.ok, "stop response: {stop_response:?}");

    let stopped_state = client_b
        .request(Command::State, ClientKind::Mcp("B".to_string()))
        .await
        .expect("state request after stopping");
    let data = stopped_state.data.expect("state data");
    assert_eq!(data["status"], json!("stopped"));
    assert_eq!(
        data["can_autostart"],
        json!(true),
        "stopped must always be autostart-eligible: {data:?}"
    );
}

/// A synthetic raw `/tracks` metadata object, just rich enough for
/// `catalogue::tracks::upsert`'s `YandexTrackJson` to parse and for
/// `extract_track_number`/`paths::layout` to place a file -- deliberately
/// not `tracks_batch.json` (aurlune-core's own fixture): this test needs
/// full control over the id/album pairing without depending on another
/// crate's fixture file staying byte-for-byte the same.
const BUDGET_TRACK_ID: i64 = 999_000_001;
const BUDGET_ALBUM_ID: i64 = 999_000_002;

fn budget_track_metadata() -> Value {
    json!({
        "id": BUDGET_TRACK_ID.to_string(),
        "title": "Budget Test Track",
        "artists": [{ "id": 1, "name": "Test Artist" }],
        "albums": [{
            "id": BUDGET_ALBUM_ID,
            "title": "Budget Test Album",
            "genre": "test",
            "year": 2026,
            "trackPosition": { "volume": 1, "index": 1 },
        }],
        "durationMs": 200_000,
        "lyricsAvailable": false,
    })
}

/// A synthetic `download-info` XML ticket whose `<host>` is `server`'s own
/// address, so `DownloadTicket::direct_url_with_scheme("http")` resolves
/// to a URL this same wiremock server can answer -- the same trick
/// `tests/sync_runner.rs` (aurlune-core) uses.
fn download_info_xml(server: &MockServer) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><download-info><host>{}</host>\
         <path>/audio-blob</path><ts>000</ts><region>-1</region><s>000</s></download-info>",
        server.address()
    )
}

#[tokio::test]
async fn download_over_budget_returns_over_budget() {
    let (daemon, _mpv_session) = TestDaemon::start().await;

    // 0 bytes used so far; a 5-byte budget leaves exactly 5 bytes free,
    // far below the audio body below (matches aurlune-core's
    // tests/downloader.rs `over_budget_plan_refuses_and_writes_nothing`).
    settings::set_budget_bytes(&daemon.pool, 5)
        .await
        .expect("set a tiny budget");

    Mock::given(method("GET"))
        .and(path("/tracks"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "result": [budget_track_metadata()] })),
        )
        .mount(&daemon.yandex_server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(r"^/tracks/\d+:\d+/download-info$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": [{
                "codec": "aac",
                "bitrateInKbps": 192,
                "downloadInfoUrl": format!("{}/download-info.xml", daemon.yandex_server.uri()),
            }]
        })))
        .mount(&daemon.yandex_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/download-info.xml"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(download_info_xml(&daemon.yandex_server)),
        )
        .mount(&daemon.yandex_server)
        .await;

    const AUDIO_BYTES: &[u8] = b"FAKE-AUDIO-BYTES-WELL-OVER-A-FIVE-BYTE-BUDGET";
    Mock::given(method("GET"))
        .and(path_regex(r"^/get-mp3/"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(AUDIO_BYTES))
        .mount(&daemon.yandex_server)
        .await;

    let mut client = daemon.connect().await;
    let response = client
        .request(
            Command::Download(DownloadArgs::ById {
                track_id: BUDGET_TRACK_ID,
                album_id: Some(BUDGET_ALBUM_ID),
            }),
            ClientKind::Cli,
        )
        .await
        .expect("download request");

    assert!(
        !response.ok,
        "an over-budget download must not be reported as ok: {response:?}"
    );
    let error = response.error.expect("download error payload");
    assert_eq!(error.code, ErrorCode::OverBudget);
    assert_eq!(error.free, Some(5));
    assert!(
        error.need.expect("over_budget must carry need") > 5,
        "need must exceed the 5-byte free budget: {error:?}"
    );
}
