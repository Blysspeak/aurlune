//! Proof for T024: `aurluned::player::Player` driven against a fake mpv IPC
//! server (the same shape `tests/fake_mpv.rs` uses for T023, duplicated
//! locally since integration test binaries are separate crates and cannot
//! share another test file's private helpers) and a real, migrated,
//! temp-dir catalogue database (no network, no real desktop session --
//! `NoopNotifier` stands in for `notify.rs`'s D-Bus sender).
//!
//! Covers exactly tasks.md's three proof scenarios: `play` then `next`
//! marks the first track `skipped`; an mpv `eof` event marks the current
//! track `completed` and starts another (the one-ahead `append-play`
//! path); and restarting a `Player` against a catalogue with a persisted
//! `player_state` row restores the current track (FR-012).

use std::path::Path;
use std::time::Duration;

use aurlune_core::catalogue::db;
use aurlune_core::catalogue::settings;
use aurluned::mpv::Mpv;
use aurluned::notify::NoopNotifier;
use aurluned::player::Player;
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// Serialises every test in this file that touches `AURLUNE_MPV_BIN`
/// (`std::env::set_var` affects the whole process, and each test's
/// background mpv supervisor task keeps re-reading it for as long as that
/// test runs) -- mirrors `tests/fake_mpv.rs`'s own `ENV_LOCK`.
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

/// A freshly migrated temp catalogue DB, with `collection_root` pinned to
/// a tempdir so `loadfile` paths in assertions are predictable.
async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("create temp dir for player_flow tests");
    let db_path = dir.path().join("aurlune.db");
    let pool = db::open(&db_path).await.expect("open catalogue db");
    settings::set_collection_root(&pool, dir.path())
        .await
        .expect("pin collection_root to the temp dir");
    (dir, pool)
}

/// Queues `track_id` at the head of the (initially empty) `queue` table,
/// so the next [`Player::select_next`] call pops it deterministically
/// instead of shuffling -- `pool(filter)` never excludes the currently
/// playing track (FR-012a explicitly rules out recent-repeat avoidance),
/// so a bare two-track shuffle can legitimately repick the same track and
/// must not be relied on on its own to prove "advanced to another track".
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

/// Inserts a minimal, playable (`liked = 1`, `file_path` set) track row.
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

/// Binds a fake mpv IPC socket at `runtime_dir/mpv.sock` and spawns
/// `aurluned::mpv::Mpv` pointed at it (via `AURLUNE_MPV_BIN`, held by the
/// caller's [`MpvBinGuard`]).
fn spawn_fake_mpv(runtime_dir: &Path) -> (UnixListener, Mpv) {
    let socket_path = runtime_dir.join("mpv.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind fake mpv socket");
    let mpv = Mpv::spawn(socket_path);
    (listener, mpv)
}

/// One `play_events` row's `outcome` column, or `None` if unset.
async fn play_event_outcome(pool: &SqlitePool, track_id: i64) -> Option<String> {
    sqlx::query("SELECT outcome FROM play_events WHERE track_id = ? ORDER BY id DESC LIMIT 1")
        .bind(track_id)
        .fetch_one(pool)
        .await
        .expect("fetch play_events row")
        .try_get("outcome")
        .expect("outcome column")
}

/// Polls [`Player::snapshot`] until its current track differs from
/// `previous_track_id` or `timeout` elapses, for asserting on state a
/// background task (the eof event loop) updates asynchronously with no
/// other synchronisation point to wait on. Must poll by directly
/// `.await`-ing `snapshot()` on this same runtime, not through a nested
/// foreign executor (e.g. `futures::executor::block_on`): the eof event
/// loop task also needs this single-threaded `#[tokio::test]` runtime to
/// be polled to make progress, and a nested `block_on` would starve it.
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
async fn play_then_next_marks_the_first_track_skipped() {
    let _mpv_bin = MpvBinGuard::set();
    let (_db_dir, pool) = fresh_pool().await;
    insert_playable_track(&pool, 1, "Track One", "track-one.m4a").await;
    insert_playable_track(&pool, 2, "Track Two", "track-two.m4a").await;

    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let (listener, mpv) = spawn_fake_mpv(runtime_dir.path());
    let mut session = FakeSession::accept(&listener).await;

    let player = Player::start(pool.clone(), mpv, Box::new(NoopNotifier::default()))
        .await
        .expect("start player");

    let play_call = tokio::spawn({
        let player = player.clone();
        async move { player.play(None, "cli").await }
    });
    let request = session.next_request().await;
    // Only two playable tracks exist and the pool is empty of a queue, so
    // this must be a shuffle pick of one of the two fixtures.
    let command = request["command"].as_array().expect("command array");
    assert_eq!(command[0], json!("loadfile"));
    assert_eq!(command[2], json!("replace"));
    let first_path = command[1].as_str().expect("loadfile path").to_string();
    let request_id = request["request_id"].as_i64().expect("request_id");
    session.respond_success(request_id).await;
    play_call
        .await
        .expect("play task must not panic")
        .expect("play must resolve Ok");

    let first_track_id = if first_path.ends_with("track-one.m4a") {
        1
    } else {
        2
    };
    let other_track_id = if first_track_id == 1 { 2 } else { 1 };
    let snapshot = player.snapshot().await;
    assert_eq!(
        snapshot.track.expect("a track must be current").id,
        first_track_id
    );

    // Force a deterministic advance (see `queue_track`'s doc): otherwise
    // `next`'s shuffle fallback could legitimately repick `first_track_id`
    // out of only two candidates.
    queue_track(&pool, other_track_id).await;

    let next_call = tokio::spawn({
        let player = player.clone();
        async move { player.next("cli").await }
    });
    let request = session.next_request().await;
    let command = request["command"].as_array().expect("command array");
    assert_eq!(command[0], json!("loadfile"));
    assert_eq!(command[2], json!("replace"));
    let request_id = request["request_id"].as_i64().expect("request_id");
    session.respond_success(request_id).await;
    next_call
        .await
        .expect("next task must not panic")
        .expect("next must resolve Ok");

    assert_eq!(
        play_event_outcome(&pool, first_track_id).await.as_deref(),
        Some("skipped"),
        "next must mark the track it left behind as skipped"
    );
    let snapshot = player.snapshot().await;
    assert_eq!(
        snapshot.track.expect("a track must be current").id,
        other_track_id,
        "next must have switched to the queued track"
    );
}

/// Proof for the wall-clock anchor design (see `player.rs`'s module doc):
/// `position_ms` grows while `Playing` with no IPC request behind it (the
/// harness only ever answers `loadfile` and `set_property pause` here, no
/// `observe_property`), then freezes once `pause` folds it back into
/// `inner.position_ms` and drops the anchor.
#[tokio::test]
async fn position_advances_while_playing_and_freezes_on_pause() {
    let _mpv_bin = MpvBinGuard::set();
    let (_db_dir, pool) = fresh_pool().await;
    insert_playable_track(&pool, 40, "Track Forty", "track-forty.m4a").await;

    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let (listener, mpv) = spawn_fake_mpv(runtime_dir.path());
    let mut session = FakeSession::accept(&listener).await;

    let player = Player::start(pool.clone(), mpv, Box::new(NoopNotifier::default()))
        .await
        .expect("start player");

    let play_call = tokio::spawn({
        let player = player.clone();
        async move { player.play(None, "cli").await }
    });
    let request = session.next_request().await;
    let request_id = request["request_id"].as_i64().expect("request_id");
    session.respond_success(request_id).await;
    play_call
        .await
        .expect("play task must not panic")
        .expect("play must resolve Ok");

    let first_read = player.snapshot().await.position_ms;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let second_read = player.snapshot().await.position_ms;
    assert!(
        second_read > first_read,
        "position must grow while playing: {first_read} then {second_read}"
    );
    assert!(
        second_read >= 250,
        "position must reflect roughly the elapsed sleep, got {second_read}"
    );

    let pause_call = tokio::spawn({
        let player = player.clone();
        async move { player.pause().await }
    });
    let request = session.next_request().await;
    assert_eq!(request["command"], json!(["set_property", "pause", true]));
    let request_id = request["request_id"].as_i64().expect("request_id");
    session.respond_success(request_id).await;
    pause_call
        .await
        .expect("pause task must not panic")
        .expect("pause must resolve Ok");

    let paused_first = player.snapshot().await.position_ms;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let paused_second = player.snapshot().await.position_ms;
    assert_eq!(
        paused_first, paused_second,
        "position must freeze once paused (no live anchor left to accrue against)"
    );

    let persisted: i64 =
        sqlx::query_scalar("SELECT current_position_ms FROM player_state WHERE id = 1")
            .fetch_one(&pool)
            .await
            .expect("read persisted position");
    assert!(
        persisted > 0,
        "player_state.current_position_ms must be honest after pause, got {persisted}"
    );
}

#[tokio::test]
async fn eof_marks_the_current_track_completed_and_starts_another() {
    let _mpv_bin = MpvBinGuard::set();
    let (_db_dir, pool) = fresh_pool().await;
    insert_playable_track(&pool, 10, "Track Ten", "track-ten.m4a").await;
    insert_playable_track(&pool, 11, "Track Eleven", "track-eleven.m4a").await;

    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let (listener, mpv) = spawn_fake_mpv(runtime_dir.path());
    let mut session = FakeSession::accept(&listener).await;

    let player = Player::start(pool.clone(), mpv, Box::new(NoopNotifier::default()))
        .await
        .expect("start player");
    player.spawn_event_loop();

    let play_call = tokio::spawn({
        let player = player.clone();
        async move { player.play(None, "cli").await }
    });
    let request = session.next_request().await;
    let request_id = request["request_id"].as_i64().expect("request_id");
    session.respond_success(request_id).await;
    play_call
        .await
        .expect("play task must not panic")
        .expect("play must resolve Ok");

    let first_track_id = player
        .snapshot()
        .await
        .track
        .expect("a track must be current")
        .id;
    let other_track_id = if first_track_id == 10 { 11 } else { 10 };
    // Force a deterministic advance (see `queue_track`'s doc): otherwise
    // the shuffle fallback could legitimately repick `first_track_id` out
    // of only two candidates, which would make "started another [track]"
    // unobservable from this test.
    queue_track(&pool, other_track_id).await;

    // Simulate mpv reaching end-of-file on the current track: the event
    // loop must react by closing the journal row `completed` and loading
    // a fresh `append-play` -- the one-ahead gapless scheme (research.md
    // R2), used only for this eof-triggered path.
    session
        .push_event(json!({ "event": "end-file", "reason": "eof" }))
        .await;

    let request = session.next_request().await;
    let command = request["command"].as_array().expect("command array");
    assert_eq!(command[0], json!("loadfile"));
    assert_eq!(
        command[2],
        json!("append-play"),
        "auto-advance on eof must use append-play, not replace"
    );
    let request_id = request["request_id"].as_i64().expect("request_id");
    session.respond_success(request_id).await;

    wait_for_track_change(&player, first_track_id, Duration::from_secs(2)).await;

    assert_eq!(
        play_event_outcome(&pool, first_track_id).await.as_deref(),
        Some("completed"),
        "eof must mark the track it left behind as completed"
    );
    let snapshot = player.snapshot().await;
    let second_track_id = snapshot
        .track
        .expect("a new track must be current after eof")
        .id;
    assert_eq!(
        second_track_id, other_track_id,
        "eof must have advanced to the queued track"
    );
    assert_eq!(
        play_event_outcome(&pool, second_track_id).await,
        None,
        "the freshly auto-advanced track must have no outcome yet"
    );
}

#[tokio::test]
async fn restart_restores_the_current_track() {
    let _mpv_bin = MpvBinGuard::set();
    let (_db_dir, pool) = fresh_pool().await;
    insert_playable_track(&pool, 20, "Restored Track", "restored.m4a").await;

    // Simulate a prior daemon instance having settled on track 20, paused,
    // before this process (re)starts -- FR-012's "restore ... the
    // interrupted track" scenario, with nothing else driving `Player` yet.
    sqlx::query(
        "UPDATE player_state SET current_track_id = ?, status = 'paused', \
         current_position_ms = 42000, volume = 55, filter_non_russian = 0 WHERE id = 1",
    )
    .bind(20)
    .execute(&pool)
    .await
    .expect("seed a restored player_state row");

    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let (_listener, mpv) = spawn_fake_mpv(runtime_dir.path());

    let player = Player::start(pool.clone(), mpv, Box::new(NoopNotifier::default()))
        .await
        .expect("start player");

    let snapshot = player.snapshot().await;
    let track = snapshot.track.expect("the restored track must be current");
    assert_eq!(track.id, 20);
    assert_eq!(snapshot.position_ms, 42_000);
    assert_eq!(snapshot.volume, 55);
}

#[tokio::test]
async fn restart_restores_the_queue_and_next_pops_it_before_shuffling() {
    let _mpv_bin = MpvBinGuard::set();
    let (_db_dir, pool) = fresh_pool().await;
    insert_playable_track(&pool, 30, "Queued Track", "queued.m4a").await;
    insert_playable_track(&pool, 31, "Shuffle Candidate", "shuffle.m4a").await;

    sqlx::query("INSERT INTO queue (position, track_id, added_by, added_at) VALUES (0, ?, 'cli', '2026-01-01T00:00:00Z')")
        .bind(30)
        .execute(&pool)
        .await
        .expect("seed a persisted queue row");

    let runtime_dir = tempfile::tempdir().expect("temp runtime dir");
    let (listener, mpv) = spawn_fake_mpv(runtime_dir.path());
    let mut session = FakeSession::accept(&listener).await;

    let player = Player::start(pool.clone(), mpv, Box::new(NoopNotifier::default()))
        .await
        .expect("start player");

    let next_call = tokio::spawn({
        let player = player.clone();
        async move { player.next("cli").await }
    });
    let request = session.next_request().await;
    let command = request["command"].as_array().expect("command array");
    assert!(
        command[1]
            .as_str()
            .expect("loadfile path")
            .ends_with("queued.m4a"),
        "a restored queue row must be popped before falling back to shuffle: {command:?}"
    );
    let request_id = request["request_id"].as_i64().expect("request_id");
    session.respond_success(request_id).await;
    next_call
        .await
        .expect("next task must not panic")
        .expect("next must resolve Ok");

    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM queue")
        .fetch_one(&pool)
        .await
        .expect("count remaining queue rows");
    assert_eq!(remaining, 0, "the popped row must be removed from `queue`");
}
