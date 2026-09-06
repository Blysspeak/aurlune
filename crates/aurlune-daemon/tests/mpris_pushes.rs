//! Proof for FIX-MPRIS: T024's implementation report flagged that nothing
//! wired MPRIS's `PropertiesChanged` (track/playback-state changes) or
//! `Seeked` (seek completion) pushes -- `player.rs` implemented
//! `PlayerControl` (inbound) and fed `notify.rs` (desktop notifications)
//! but never called into `crate::mpris::Desktop` (outbound MPRIS pushes).
//! This drives a real [`Player`] against a fake mpv IPC server (same shape
//! `tests/player_flow.rs` uses for T024, duplicated locally: integration
//! test binaries are separate crates and cannot share another test file's
//! private helpers, per that file's own doc) with a recording [`Desktop`]
//! double in place of a real `dbus-daemon`, asserting `play`, `next` and
//! `seek` each push exactly the update FIX-MPRIS's wiring promises.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};

use aurlune_core::catalogue::db;
use aurlune_core::catalogue::settings;
use aurluned::mpris::{Desktop, DesktopError};
use aurluned::mpv::Mpv;
use aurluned::notify::NoopNotifier;
use aurluned::player::Player;
use mpris_server::{PlaybackStatus, Property, TrackId};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// Serialises every test in this file that touches `AURLUNE_MPV_BIN` (see
/// `tests/player_flow.rs`'s own `ENV_LOCK` doc -- this file has exactly one
/// test, but the guard is still needed for the same reason: a background
/// mpv supervisor task keeps re-reading the env var for as long as it
/// runs).
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Points `AURLUNE_MPV_BIN` at a binary that exists on every machine this
/// runs on and exits instantly -- the fake IPC server below stands in for
/// mpv regardless of what that stub does.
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
}

/// A freshly migrated temp catalogue DB, with `collection_root` pinned to
/// a tempdir so `loadfile` paths in assertions are predictable.
async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("create temp dir for mpris_pushes tests");
    let db_path = dir.path().join("aurlune.db");
    let pool = db::open(&db_path).await.expect("open catalogue db");
    settings::set_collection_root(&pool, dir.path())
        .await
        .expect("pin collection_root to the temp dir");
    (dir, pool)
}

/// Queues `track_id` at the head of the (initially empty) `queue` table, so
/// the next selection pops it deterministically instead of shuffling (see
/// `tests/player_flow.rs`'s `queue_track` doc for why this matters: FR-012a
/// never excludes the currently playing track from a shuffle repick).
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

/// A [`Desktop`] double recording every `PropertiesChanged`/`Seeked` push
/// `Player` makes -- the headless stand-in for a real
/// `org.mpris.MediaPlayer2.aurlune` session-bus service, same role
/// `notify.rs`'s `NoopNotifier` plays for desktop notifications, one level
/// up (it records instead of merely succeeding, so assertions can inspect
/// exactly what was pushed).
#[derive(Clone, Default)]
struct RecordingDesktop {
    properties: Arc<StdMutex<Vec<Vec<Property>>>>,
    seeks: Arc<StdMutex<Vec<i64>>>,
}

impl RecordingDesktop {
    fn properties_calls(&self) -> Vec<Vec<Property>> {
        self.properties
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn seek_calls(&self) -> Vec<i64> {
        self.seeks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Desktop for RecordingDesktop {
    fn properties_changed(
        &self,
        properties: Vec<Property>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DesktopError>> + Send + '_>> {
        Box::pin(async move {
            self.properties
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(properties);
            Ok(())
        })
    }

    fn seeked(
        &self,
        position_ms: i64,
    ) -> Pin<Box<dyn Future<Output = Result<(), DesktopError>> + Send + '_>> {
        Box::pin(async move {
            self.seeks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(position_ms);
            Ok(())
        })
    }
}

/// Asserts one captured `PropertiesChanged` call carries `PlaybackStatus`
/// equal to `expected`.
fn assert_playback_status(properties: &[Property], expected: PlaybackStatus) {
    let status = properties.iter().find_map(|property| match property {
        Property::PlaybackStatus(status) => Some(*status),
        _ => None,
    });
    assert_eq!(
        status,
        Some(expected),
        "PropertiesChanged must carry PlaybackStatus: {properties:?}"
    );
}

/// Asserts one captured `PropertiesChanged` call carries `Metadata` whose
/// `mpris:trackid` matches `track_id` (research.md R3's
/// `/org/aurlune/track/<id>` convention, same as `tests/mpris_metadata.rs`).
fn assert_track_id(properties: &[Property], track_id: i64) {
    let expected =
        TrackId::try_from(format!("/org/aurlune/track/{track_id}")).expect("valid object path");
    let actual = properties.iter().find_map(|property| match property {
        Property::Metadata(metadata) => metadata.trackid(),
        _ => None,
    });
    assert_eq!(
        actual,
        Some(expected),
        "PropertiesChanged must carry Metadata with the new mpris:trackid: {properties:?}"
    );
}

#[tokio::test]
async fn play_next_and_seek_push_the_expected_mpris_updates() {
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
    let desktop = RecordingDesktop::default();
    player.set_desktop(Box::new(desktop.clone())).await;

    // `play`: only two playable tracks exist and the queue is empty, so
    // this is a shuffle pick of one of the two fixtures -- must push
    // exactly one PropertiesChanged (Metadata for the picked track, plus
    // PlaybackStatus::Playing).
    let play_call = tokio::spawn({
        let player = player.clone();
        async move { player.play(None, "cli").await }
    });
    let request = session.next_request().await;
    let command = request["command"].as_array().expect("command array");
    assert_eq!(command[0], json!("loadfile"));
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

    let calls = desktop.properties_calls();
    assert_eq!(
        calls.len(),
        1,
        "play must push exactly one PropertiesChanged: {calls:?}"
    );
    assert_playback_status(&calls[0], PlaybackStatus::Playing);
    assert_track_id(&calls[0], first_track_id);

    // `seek`: pushes `Seeked` at the new position, no extra
    // PropertiesChanged (MPRIS excludes `Position` from that signal by
    // spec -- see `mpris_server::Property`'s own doc comment).
    let seek_call = tokio::spawn({
        let player = player.clone();
        async move { player.seek_relative(5_000).await }
    });
    let request = session.next_request().await;
    let command = request["command"].as_array().expect("command array");
    assert_eq!(command[0], json!("seek"));
    let request_id = request["request_id"].as_i64().expect("request_id");
    session.respond_success(request_id).await;
    seek_call
        .await
        .expect("seek task must not panic")
        .expect("seek must resolve Ok");

    assert_eq!(
        desktop.seek_calls(),
        vec![5_000],
        "seek_relative must push Seeked at the new position"
    );
    assert_eq!(
        desktop.properties_calls().len(),
        1,
        "seek must not push an extra PropertiesChanged"
    );

    // `next`: force a deterministic advance to the other track (see
    // `queue_track`'s doc), pushing a second PropertiesChanged for the new
    // track.
    queue_track(&pool, other_track_id).await;
    let next_call = tokio::spawn({
        let player = player.clone();
        async move { player.next("cli").await }
    });
    let request = session.next_request().await;
    let command = request["command"].as_array().expect("command array");
    assert_eq!(command[0], json!("loadfile"));
    let request_id = request["request_id"].as_i64().expect("request_id");
    session.respond_success(request_id).await;
    next_call
        .await
        .expect("next task must not panic")
        .expect("next must resolve Ok");

    let calls = desktop.properties_calls();
    assert_eq!(
        calls.len(),
        2,
        "next must push exactly one more PropertiesChanged: {calls:?}"
    );
    assert_playback_status(&calls[1], PlaybackStatus::Playing);
    assert_track_id(&calls[1], other_track_id);
}
