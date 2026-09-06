//! Proof for T037: every `play_events.source` string data-model.md names
//! (`cli` / `media-key` / `mpris` / `mcp:<session>` / `auto`) actually
//! lands in the table, and the new `history` command (`control.rs`) reads
//! them back joined with their track.
//!
//! Same in-process daemon shape `tests/control_flow.rs`/`tests/player_flow.rs`
//! use (a real `Player` over a fake mpv IPC socket, no real desktop
//! session, no network -- `sync_runner` points at a bare local `wiremock`
//! server with nothing mounted, only needed to satisfy `DaemonConfig`),
//! duplicated locally since integration test binaries are separate crates
//! and cannot share another test file's private helpers.
//!
//! `cli` and `mcp:<session>` are driven the way a real client actually
//! produces them: a `play` request over the control socket, whose
//! `client` field `control.rs`'s `dispatch` forwards verbatim
//! (`request.client.to_string()`) into `Player::play`'s `source` --
//! proving the wire-to-journal path, not just the journal itself.
//! `auto` is driven the way it actually happens: an `end-file`/`eof`
//! event pushed on the fake mpv session, reacted to by
//! `Player::spawn_event_loop`'s background task.
//! `mpris` and `media-key` have no client-facing origin at all --
//! `protocol::ClientKind` only ever parses `cli`/`tui`/`mcp:<session>`
//! (see that type's own doc: "only these three ever originate a
//! control-socket request"), and this build's only D-Bus caller
//! (`mpris.rs`) reaches `Player::play`/`toggle`/`next`/`prev` directly
//! with a hardcoded `"mpris"` literal, never through the socket. There is
//! no keyboard/global-shortcut listener implemented anywhere yet either
//! (grep the crate: nothing calls `Player::play` with `"media-key"`).
//! Both are therefore driven the same way `mpris.rs` itself drives
//! `"mpris"` -- calling `Player::play` directly with the literal source
//! string -- which proves exactly what T037 asks for: the journal layer
//! (`journal::start`, called from `Player::start_track`) takes `source`
//! as a plain, unvalidated `&str` and records whatever it is given
//! verbatim, so a future media-key listener needs nothing more than to
//! call the same function.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aurlune_core::catalogue::{db, settings};
use aurlune_core::client::{ClientKind, ConnectOptions, connect};
use aurlune_core::protocol::{Command, HistoryArgs, PlayArgs};
use aurlune_core::sync::runner::SyncRunner;
use aurlune_core::yandex::client::YandexClient;
use aurluned::DaemonConfig;
use aurluned::mpv::Mpv;
use aurluned::notify::NoopNotifier;
use aurluned::player::Player;
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use wiremock::MockServer;

/// Serialises every test in this file that touches `AURLUNE_MPV_BIN` --
/// mirrors `tests/control_flow.rs`/`tests/player_flow.rs`'s own
/// `ENV_LOCK`. This file only has one `#[tokio::test]`, but the guard is
/// kept for the same reason those files keep it: `std::env::set_var`
/// affects the whole process, not just this test.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Points `AURLUNE_MPV_BIN` at a binary that exists on every machine this
/// runs on and exits instantly -- the fake mpv IPC session below stands
/// in for the real process regardless of what that stub does.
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

    /// Answers whatever `loadfile` request is next in flight with a bare
    /// success -- every action this test drives triggers exactly one, and
    /// none of them care about its exact shape (that is
    /// `tests/player_flow.rs`'s job).
    async fn ack_next_loadfile(&mut self) {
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

/// Everything one test needs alive for the whole run -- the same shape
/// `tests/control_flow.rs`'s own `TestDaemon` uses, with one addition:
/// `player` is kept directly (not only inside the moved `DaemonConfig`),
/// so this file can drive `mpris`/`media-key` straight through
/// `Player::play`, bypassing the socket entirely (see the module doc for
/// why that is the right way to drive those two sources).
struct TestDaemon {
    _mpv_bin_guard: MpvBinGuard,
    _runtime_dir: tempfile::TempDir,
    _db_dir: tempfile::TempDir,
    _collection_dir: tempfile::TempDir,
    _covers_dir: tempfile::TempDir,
    _yandex_server: MockServer,
    socket_path: PathBuf,
    pool: SqlitePool,
    player: Arc<Player>,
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
            player: player.clone(),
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
            _yandex_server: yandex_server,
            socket_path,
            pool,
            player,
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

/// Queues `track_id` at the head of the (initially empty) `queue` table --
/// the same trick `tests/player_flow.rs`'s `queue_track` uses to make an
/// auto-advance deterministic instead of a shuffle over every other
/// fixture track.
async fn queue_track(pool: &SqlitePool, track_id: i64) {
    sqlx::query(
        "INSERT INTO queue (position, track_id, added_by, added_at) \
         VALUES (0, ?, 'cli', '2026-01-01T00:00:00Z')",
    )
    .bind(track_id)
    .execute(pool)
    .await
    .expect("queue a track for a deterministic advance");
}

/// One `play_events.source` value for `track_id`'s most recent row.
async fn play_event_source(pool: &SqlitePool, track_id: i64) -> String {
    sqlx::query("SELECT source FROM play_events WHERE track_id = ? ORDER BY id DESC LIMIT 1")
        .bind(track_id)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|error| panic!("fetch play_events row for track {track_id}: {error}"))
        .try_get("source")
        .expect("source column")
}

/// Sends `command` as `kind` over the control socket while concurrently
/// acking the one `loadfile` request it must trigger on the fake mpv
/// session -- the same `tokio::join!` shape `tests/control_flow.rs`'s own
/// `request_with_mpv_call` uses.
async fn play_via_socket(
    client: &mut aurlune_core::client::Client,
    track_id: i64,
    kind: ClientKind,
    mpv_session: &mut FakeSession,
) {
    let request_future = client.request(
        Command::Play(PlayArgs {
            track_id: Some(track_id),
        }),
        kind,
    );
    let mpv_future = mpv_session.ack_next_loadfile();
    let (response, ()) = tokio::join!(request_future, mpv_future);
    let response = response.expect("play request over the control socket");
    assert!(response.ok, "play response: {response:?}");
}

/// Calls `Player::play` directly (bypassing the control socket entirely)
/// while concurrently acking the `loadfile` request it triggers -- how
/// this test drives `mpris`/`media-key` (see the module doc for why
/// neither has a client-facing origin to drive instead).
async fn play_direct(player: &Player, track_id: i64, source: &str, mpv_session: &mut FakeSession) {
    let play_future = player.play(Some(track_id), source);
    let mpv_future = mpv_session.ack_next_loadfile();
    let (result, ()) = tokio::join!(play_future, mpv_future);
    result.expect("direct Player::play must resolve Ok");
}

/// Polls [`Player::snapshot`] until its current track differs from
/// `previous_track_id` or `timeout` elapses -- the eof event loop updates
/// this asynchronously with no other synchronisation point to wait on
/// (mirrors `tests/player_flow.rs`'s own `wait_for_track_change`; must
/// poll by directly `.await`-ing `snapshot()` on this runtime, not a
/// nested foreign executor, or the event loop task never gets polled).
async fn wait_for_track_change(player: &Player, previous_track_id: i64, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if player
            .snapshot()
            .await
            .track
            .is_some_and(|track| track.id != previous_track_id)
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "track did not change before the timeout"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn every_source_string_reaches_play_events_and_history_reads_them_back() {
    let (daemon, mut mpv_session) = TestDaemon::start().await;

    insert_playable_track(&daemon.pool, 201, "Track Cli", "track-201.m4a").await;
    insert_playable_track(&daemon.pool, 202, "Track Mcp", "track-202.m4a").await;
    insert_playable_track(&daemon.pool, 203, "Track Mpris", "track-203.m4a").await;
    insert_playable_track(&daemon.pool, 204, "Track MediaKey", "track-204.m4a").await;
    insert_playable_track(&daemon.pool, 205, "Track Auto", "track-205.m4a").await;
    // `play(Some(id), ..)` never consults the queue (it bypasses shuffle
    // entirely), so queuing 205 up front cannot interfere with the four
    // explicit-id plays below; it only matters once `auto`'s eof-driven
    // advance runs `select_next`.
    queue_track(&daemon.pool, 205).await;

    let mut client = daemon.connect().await;

    // cli: a real `play` request with `client: "cli"`, exactly how `lune
    // play <ID>` talks to the daemon.
    play_via_socket(&mut client, 201, ClientKind::Cli, &mut mpv_session).await;

    // mcp:<session>: same request shape, `client: "mcp:test-session"` --
    // `ClientKind::Mcp`'s `Display` produces that exact string, which
    // `control.rs`'s `dispatch` forwards verbatim into `Player::play`.
    play_via_socket(
        &mut client,
        202,
        ClientKind::Mcp("test-session".to_string()),
        &mut mpv_session,
    )
    .await;

    // mpris: no client-facing origin exists for this (see module doc) --
    // driven the same way `mpris.rs` itself drives it, a direct
    // `Player::play` call with the literal source string.
    play_direct(&daemon.player, 203, "mpris", &mut mpv_session).await;

    // media-key: likewise no listener exists anywhere in this codebase
    // yet; this proves the journal plumbing is source-agnostic and ready
    // for one.
    play_direct(&daemon.player, 204, "media-key", &mut mpv_session).await;

    // auto: the real eof-triggered path -- `Player::spawn_event_loop`'s
    // background task reacts to mpv's `end-file`/`eof` and advances onto
    // whatever `select_next` picks, which is the queued track 205 here.
    mpv_session
        .push_event(json!({ "event": "end-file", "reason": "eof" }))
        .await;
    mpv_session.ack_next_loadfile().await;
    wait_for_track_change(&daemon.player, 204, Duration::from_secs(2)).await;

    // Confirm every row landed with the exact source string it was given,
    // straight against `play_events` -- the ground truth `history` below
    // is only a read view over.
    assert_eq!(play_event_source(&daemon.pool, 201).await, "cli");
    assert_eq!(
        play_event_source(&daemon.pool, 202).await,
        "mcp:test-session"
    );
    assert_eq!(play_event_source(&daemon.pool, 203).await, "mpris");
    assert_eq!(play_event_source(&daemon.pool, 204).await, "media-key");
    assert_eq!(play_event_source(&daemon.pool, 205).await, "auto");

    // `history {limit?}` -> `{items: [play_event_with_track]}`
    // (contracts/control-protocol.md), newest `started_at` first: T037's
    // other half. A generous limit surfaces all five rows this test
    // wrote (each explicit-id play closed the row before it as
    // `skipped`, the still-open `auto` row as `null`).
    let history = client
        .request(
            Command::History(HistoryArgs {
                limit: Some(10),
                since: None,
            }),
            ClientKind::Cli,
        )
        .await
        .expect("history request");
    assert!(history.ok, "history response: {history:?}");
    let items = history.data.expect("history data")["items"]
        .as_array()
        .expect("history items must be an array")
        .clone();
    assert_eq!(items.len(), 5, "all five play_events rows must round-trip");

    let mut by_track_id: std::collections::HashMap<i64, Value> = items
        .into_iter()
        .map(|item| {
            let track_id = item["track_id"].as_i64().expect("track_id must be an int");
            (track_id, item)
        })
        .collect();

    for (track_id, expected_source, expected_title, expected_outcome) in [
        (201, "cli", "Track Cli", json!("skipped")),
        (202, "mcp:test-session", "Track Mcp", json!("skipped")),
        (203, "mpris", "Track Mpris", json!("skipped")),
        // Closed by the eof path (`auto_advance`), not by an explicit
        // `play`/`next` -- eof always marks the track it left behind
        // `completed`, never `skipped` (`player.rs`'s `auto_advance`).
        (204, "media-key", "Track MediaKey", json!("completed")),
        (205, "auto", "Track Auto", Value::Null),
    ] {
        let item = by_track_id
            .remove(&track_id)
            .unwrap_or_else(|| panic!("history must include track {track_id}"));
        assert_eq!(item["source"], json!(expected_source), "track {track_id}");
        assert_eq!(item["outcome"], expected_outcome, "track {track_id}");
        assert_eq!(
            item["track"]["title"],
            json!(expected_title),
            "track {track_id}"
        );
        assert_eq!(item["track"]["id"], json!(track_id));
    }

    // `limit` is respected and ordering is newest-`started_at`-first: the
    // two most recently opened rows are 205 (auto) then 204 (media-key).
    let history_limited = client
        .request(
            Command::History(HistoryArgs {
                limit: Some(2),
                since: None,
            }),
            ClientKind::Cli,
        )
        .await
        .expect("history request (limited)");
    assert!(history_limited.ok, "history response: {history_limited:?}");
    let limited_items = history_limited.data.expect("history data")["items"]
        .as_array()
        .expect("history items must be an array")
        .clone();
    assert_eq!(limited_items.len(), 2, "limit must cap the returned rows");
    assert_eq!(limited_items[0]["track_id"], json!(205));
    assert_eq!(limited_items[1]["track_id"], json!(204));
}
