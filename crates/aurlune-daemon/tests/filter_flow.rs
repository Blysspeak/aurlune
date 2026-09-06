//! Proof for T030: `filter.set`, `lang.override` and `lang.recompute`
//! dispatched through `control.rs`, driven end-to-end over the control
//! socket against an in-process daemon (same harness shape as
//! `tests/control_flow.rs`, duplicated locally since integration test
//! binaries are separate crates and cannot share another test file's
//! private helpers -- see that file's own doc for why).
//!
//! Covers exactly tasks.md T030's proof scenarios:
//! - with the filter on, 50 `next` calls (auto-advance's own selection
//!   path, `player.rs`'s `select_next`) over a mixed ru/other catalogue
//!   never land on a `ru` track;
//! - an explicit `play {track_id}` and an explicit `queue.add` (then
//!   `next`, which pops the queue head before ever consulting the filter)
//!   both bypass the filter and play a `ru` track anyway.
//!
//! Also covers `lang.override` (set and clear) and `lang.recompute`
//! (corrects a stale `lang_class`), the other two commands this task adds.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aurlune_core::catalogue::tracks;
use aurlune_core::catalogue::{db, settings};
use aurlune_core::client::{ClientKind, ConnectOptions, connect};
use aurlune_core::protocol::{
    Command, ErrorCode, FilterSetArgs, LangClass, LangOverrideArgs, PlayArgs, QueueAddArgs,
    Response,
};
use aurlune_core::sync::runner::SyncRunner;
use aurlune_core::yandex::client::YandexClient;
use aurluned::DaemonConfig;
use aurluned::mpv::Mpv;
use aurluned::notify::NoopNotifier;
use aurluned::player::Player;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serialises every test in this file that touches `AURLUNE_MPV_BIN`
/// (`std::env::set_var` affects the whole process) -- mirrors
/// `tests/control_flow.rs`/`tests/player_flow.rs`'s own `ENV_LOCK`.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Points `AURLUNE_MPV_BIN` at a binary that exists on every machine this
/// runs on and exits instantly -- this test's fake server stands in for
/// mpv on the IPC socket regardless of what that stub does.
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

/// Everything one test needs alive for the whole run; dropping it tears
/// the daemon task down along with its runtime dir. Same shape as
/// `tests/control_flow.rs`'s own `TestDaemon`.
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
    /// mpv IPC socket, and returns once that socket is bound plus the
    /// accepted fake-mpv session (`Mpv::spawn` only ever opens one
    /// connection, reused across every command a test issues).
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

        // Never actually driven in this file (no test calls `sync.run`),
        // but `DaemonConfig` still needs one to construct -- same 404 stub
        // `tests/control_flow.rs` uses for the same reason.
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

/// Inserts a minimal, playable (`liked = 1`, `file_path` set) track row
/// with an explicit `lang_class` -- the mixed-catalogue fixture this file's
/// tests need, unlike `tests/control_flow.rs`'s own `insert_playable_track`
/// which always hard-codes `'other'`.
async fn insert_playable_track(
    pool: &SqlitePool,
    id: i64,
    title: &str,
    file_path: &str,
    lang_class: LangClass,
) {
    let lang = match lang_class {
        LangClass::Ru => "ru",
        LangClass::Other => "other",
    };
    sqlx::query(
        "INSERT INTO tracks (id, title, artists, lang_class, source, added_at, liked, \
         file_path, duration_ms) \
         VALUES (?, ?, '[]', ?, 'sync', '2026-01-01T00:00:00Z', 1, ?, 200000)",
    )
    .bind(id)
    .bind(title)
    .bind(lang)
    .bind(file_path)
    .execute(pool)
    .await
    .expect("insert playable track fixture");
}

/// Sends `command` on `client` while concurrently answering the one mpv
/// IPC call it is expected to trigger (`loadfile`) with a bare success --
/// same helper as `tests/control_flow.rs`'s `request_with_mpv_call`.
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

fn state_data(response: &Response) -> &Value {
    response
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("expected a data payload, got {response:?}"))
}

fn error_code(response: &Response) -> ErrorCode {
    response
        .error
        .as_ref()
        .unwrap_or_else(|| panic!("expected an error response, got {response:?}"))
        .code
}

#[tokio::test]
async fn filter_on_fifty_next_calls_never_land_on_a_ru_track() {
    let (daemon, mut mpv_session) = TestDaemon::start().await;

    for id in 1..=4 {
        insert_playable_track(
            &daemon.pool,
            id,
            &format!("Other Track {id}"),
            &format!("other-{id}.m4a"),
            LangClass::Other,
        )
        .await;
    }
    for id in 101..=104 {
        insert_playable_track(
            &daemon.pool,
            id,
            &format!("Ru Track {id}"),
            &format!("ru-{id}.m4a"),
            LangClass::Ru,
        )
        .await;
    }

    let mut client = daemon.connect().await;

    let filter_set = client
        .request(
            Command::FilterSet(FilterSetArgs {
                non_russian_only: true,
            }),
            ClientKind::Cli,
        )
        .await
        .expect("filter.set request");
    assert!(filter_set.ok, "filter.set response: {filter_set:?}");
    assert_eq!(
        state_data(&filter_set)["filter_non_russian"],
        json!(true),
        "filter.set must persist into the state it returns"
    );

    for i in 0..50 {
        let next = request_with_mpv_call(
            &mut client,
            Command::Next,
            ClientKind::Cli,
            &mut mpv_session,
        )
        .await;
        assert!(next.ok, "next call {i} response: {next:?}");
        let track = &state_data(&next)["track"];
        assert_ne!(
            track["lang"],
            json!("ru"),
            "next call {i} landed on a ru track with the filter on: {track:?}"
        );
        assert_eq!(track["lang"], json!("other"));
    }
}

#[tokio::test]
async fn explicit_play_by_track_id_bypasses_the_filter() {
    let (daemon, mut mpv_session) = TestDaemon::start().await;
    insert_playable_track(
        &daemon.pool,
        900,
        "Ru Direct",
        "ru-direct.m4a",
        LangClass::Ru,
    )
    .await;

    let mut client = daemon.connect().await;
    client
        .request(
            Command::FilterSet(FilterSetArgs {
                non_russian_only: true,
            }),
            ClientKind::Cli,
        )
        .await
        .expect("filter.set request")
        .ok
        .then_some(())
        .expect("filter.set must succeed");

    let play = request_with_mpv_call(
        &mut client,
        Command::Play(PlayArgs {
            track_id: Some(900),
        }),
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(play.ok, "play response: {play:?}");
    let track = &state_data(&play)["track"];
    assert_eq!(track["id"], json!(900));
    assert_eq!(
        track["lang"],
        json!("ru"),
        "an explicit play by track_id must bypass the filter and play the ru track"
    );
}

#[tokio::test]
async fn queue_add_bypasses_the_filter_and_the_queued_track_plays() {
    let (daemon, mut mpv_session) = TestDaemon::start().await;
    insert_playable_track(
        &daemon.pool,
        901,
        "Ru Queued",
        "ru-queued.m4a",
        LangClass::Ru,
    )
    .await;

    let mut client = daemon.connect().await;
    client
        .request(
            Command::FilterSet(FilterSetArgs {
                non_russian_only: true,
            }),
            ClientKind::Cli,
        )
        .await
        .expect("filter.set request")
        .ok
        .then_some(())
        .expect("filter.set must succeed");

    let queue_add = client
        .request(
            Command::QueueAdd(QueueAddArgs {
                track_ids: vec![901],
            }),
            ClientKind::Cli,
        )
        .await
        .expect("queue.add request");
    assert!(
        queue_add.ok,
        "queue.add must accept a ru track with the filter on: {queue_add:?}"
    );

    // `next` pops the queue head before it ever consults the filter
    // (`player.rs`'s `select_next`), so the queued ru track must play.
    let next = request_with_mpv_call(
        &mut client,
        Command::Next,
        ClientKind::Cli,
        &mut mpv_session,
    )
    .await;
    assert!(next.ok, "next response: {next:?}");
    let track = &state_data(&next)["track"];
    assert_eq!(track["id"], json!(901));
    assert_eq!(
        track["lang"],
        json!("ru"),
        "a queue.add'ed ru track must play despite the filter being on"
    );
}

#[tokio::test]
async fn lang_override_sets_and_then_clears() {
    let (daemon, _mpv_session) = TestDaemon::start().await;
    insert_playable_track(
        &daemon.pool,
        500,
        "Latin Title",
        "latin.m4a",
        LangClass::Other,
    )
    .await;

    let mut client = daemon.connect().await;

    let set_override = client
        .request(
            Command::LangOverride(LangOverrideArgs {
                track_id: 500,
                lang: Some(LangClass::Ru),
            }),
            ClientKind::Cli,
        )
        .await
        .expect("lang.override (set) request");
    assert!(
        set_override.ok,
        "lang.override (set) response: {set_override:?}"
    );
    assert_eq!(state_data(&set_override)["lang"], json!("ru"));

    let clear_override = client
        .request(
            Command::LangOverride(LangOverrideArgs {
                track_id: 500,
                lang: None,
            }),
            ClientKind::Cli,
        )
        .await
        .expect("lang.override (clear) request");
    assert!(
        clear_override.ok,
        "lang.override (clear) response: {clear_override:?}"
    );
    assert_eq!(
        state_data(&clear_override)["lang"],
        json!("other"),
        "clearing the override must fall back to lang_class"
    );

    let missing = client
        .request(
            Command::LangOverride(LangOverrideArgs {
                track_id: 999_999,
                lang: Some(LangClass::Ru),
            }),
            ClientKind::Cli,
        )
        .await
        .expect("lang.override (missing track) request");
    assert!(!missing.ok);
    assert_eq!(error_code(&missing), ErrorCode::NotFound);
}

#[tokio::test]
async fn lang_recompute_corrects_a_stale_lang_class() {
    let (daemon, _mpv_session) = TestDaemon::start().await;
    // Inserted directly with a wrong `lang_class` (raw SQL bypasses
    // `lang::classify`, unlike `tracks::upsert`) so `lang.recompute` has
    // something to fix: a Cyrillic title miscatalogued as `'other'`.
    insert_playable_track(
        &daemon.pool,
        600,
        "\u{0434}\u{0440}\u{0430}\u{043c}\u{0430}",
        "drama.m4a",
        LangClass::Other,
    )
    .await;

    let mut client = daemon.connect().await;
    let recompute = client
        .request(Command::LangRecompute, ClientKind::Cli)
        .await
        .expect("lang.recompute request");
    assert!(recompute.ok, "lang.recompute response: {recompute:?}");
    assert_eq!(state_data(&recompute)["changed"], json!(1));

    let track = tracks::by_id(&daemon.pool, 600)
        .await
        .expect("read back track 600")
        .expect("track 600 must still exist");
    assert_eq!(
        track.effective_lang(),
        LangClass::Ru,
        "recompute must have corrected the stale lang_class"
    );
}
