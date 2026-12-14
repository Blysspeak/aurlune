//! Control socket: single-instance lock, `control.sock` bind, the
//! newline-delimited JSON request loop and dispatch to `aurlune-core`
//! (contracts/control-protocol.md).
//!
//! T020 wired `ping`, `status`, `sync.run`, `sync.status` and `subscribe`
//! (events limited to `sync`, the only progress source that existed before
//! mpv/player landed). T025 adds `play`/`pause`/`toggle`/`stop`/`next`/
//! `prev`/`seek`/`volume`/`state` (all dispatched onto `player::Player`,
//! wired in from `main.rs` through [`DaemonConfig::player`]) and the
//! `queue.*` family (plain SQL against the `queue` table -- there is no
//! `aurlune-core` queue module to call into yet, see [`queue_items`]'s
//! doc), plus `track`/`state`/`queue` on `subscribe` (see
//! [`publish_events_for`]'s doc for exactly which commands raise which
//! event, and its one known gap). T030 adds `filter.set` (dispatched onto
//! the new [`Player::set_filter_non_russian`], so a toggle actually reaches
//! the in-memory value `select_next` reads, not just `player_state`'s
//! column), `lang.override` and `lang.recompute` (both plain calls into
//! `aurlune-core`'s `catalogue::tracks`/`lang` modules, same shape as the
//! `queue.*` family's direct-SQL approach). T034 adds `search` (onto
//! `catalogue::tracks::search_local`), `search.yandex` (onto the new
//! `SyncRunner::search`, itself a thin forward to `yandex::search`) and
//! `like`/`unlike` (local write direct-SQL against `tracks.liked` /
//! `catalogue::tracks::mark_unliked`, plus a live `yandex::likes::like`/
//! `unlike` call built from the new `SyncRunner::account_uid`/
//! `yandex_client` -- both fall back to a queued `pending_likes` row, never a
//! failed response, per FR-017; see [`like_response`]'s doc). T037 adds
//! `history` (a `play_events` join against `tracks`, same one-row-at-a-
//! time join `queue_items` already uses, newest-first; see
//! [`history_items`]'s doc) -- `tests/journal_sources.rs` is the
//! companion proof that every `play_events.source` string this build can
//! produce (`cli`/`media-key`/`mpris`/`mcp:<session>`/`auto`) actually
//! lands in the table `history` reads from. T039 adds `facets`/`profile`
//! (thin forwards onto `aurlune-core`'s new `select::facets`/`select::profile`),
//! `feedback.add` (onto `catalogue::feedback::add`) and `download` (by id or
//! a free-text Yandex query, via the new `SyncRunner::download_track`; see
//! [`download_response`]'s doc for the `source='claude'`/never-liked rule
//! and the `over_budget` mapping), plus `can_autostart` on `state`'s own
//! response body (see [`can_autostart`]'s doc) -- `tests/mcp_etiquette.rs`
//! is the shared-daemon proof that a second MCP session's `state` read
//! sees `can_autostart false` while another session is playing. Every
//! other `Command` variant is wire-valid (protocol.rs already parses it)
//! but this build cannot service it yet, so dispatch answers those with a
//! single, honest placeholder error rather than refusing to compile or
//! panicking on an unmatched arm -- see [`dispatch`]'s doc.
//!
//! One daemon per user (research.md R6): [`serve`] takes an exclusive,
//! non-blocking `flock` on `daemon.lock` before it ever touches the
//! socket, and holds the lock file open for as long as it runs -- the
//! kernel releases the lock the moment that file descriptor closes, so a
//! crashed daemon never needs an explicit unlock or a stale-lock cleanup
//! step. That same guarantee is what makes it safe to unlink a stale
//! `control.sock` left by an unclean shutdown before re-binding: nothing
//! else can hold the lock and also be bound there.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use mpris_server::PlaybackStatus;
use rustix::fs::FlockOperation;
use rustix::io::Errno;
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, broadcast};

use aurlune_core::catalogue::feedback::{self, FeedbackRow};
use aurlune_core::catalogue::tracks::{self, TrackRow, TracksError};
use aurlune_core::lang;
use aurlune_core::protocol::{
    ClientKind, Command, DownloadArgs, ErrorCode, ErrorPayload, Event, EventKind, FacetsArgs,
    FeedbackAddArgs, HistoryArgs, LangOverrideArgs, LikeArgs, ProfileArgs, Request, Response,
    SearchArgs, Track, TrackSource,
};
use aurlune_core::select::{self, SelectError};
use aurlune_core::sync::runner::{
    DownloadTrackError, DownloadTrackOutcome, SyncOutcome, SyncProgress, SyncRunner, Trigger,
};
use aurlune_core::yandex::client::ClientError;
use aurlune_core::yandex::likes::{self, RemoteOutcome};
use aurlune_core::yandex::models::FullTrack;

use crate::player::{Player, PlayerError};

mod liked;

use liked::{likes_list_response, likes_play_response};

/// Everything [`serve`] needs to start the daemon: the two runtime paths
/// it owns exclusively, an already-open catalogue pool, an already-built
/// [`SyncRunner`] (production wires the real Yandex API; tests point it at
/// a local `wiremock` server -- see `tests/control_flow.rs`) and an
/// already-started [`Player`] (production wires a real `mpv` session;
/// tests point its `Mpv` handle at a fake IPC socket -- see
/// `tests/control_flow.rs`'s own fake-mpv helper, the same shape
/// `tests/player_flow.rs` uses).
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub lock_path: PathBuf,
    pub pool: SqlitePool,
    pub sync_runner: Arc<SyncRunner>,
    pub player: Arc<Player>,
}

/// Failure starting the daemon. `serve` returns one of these instead of
/// panicking on a startup problem it cannot recover from (a stuck lock, a
/// socket path that will not bind); anything past startup is handled
/// per-connection and never propagates here.
#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("failed to create runtime directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to open daemon lock file {path}: {source}")]
    OpenLock {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("another aurluned is already running (lock held at {path})")]
    AlreadyRunning { path: PathBuf },
    #[error("failed to acquire the daemon lock at {path}: {source}")]
    Lock {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to remove stale control socket {path}: {source}")]
    RemoveStaleSocket {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to bind control socket {path}: {source}")]
    Bind {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to accept a control-socket connection: {0}")]
    Accept(#[source] std::io::Error),
}

/// Shared, read-only-after-construction state handed to every connection
/// task. `event_bus` is this build's one channel for `track`/`state`/
/// `queue` (everything `subscribe` can ask for besides `sync`, which keeps
/// using `sync_runner`'s own broadcast channel) -- see
/// [`publish_events_for`].
struct AppState {
    pool: SqlitePool,
    sync_runner: Arc<SyncRunner>,
    player: Arc<Player>,
    started_at: Instant,
    event_bus: broadcast::Sender<Event>,
    /// Track ids of the last `likes.list` answer, in its order: what
    /// `likes.play` continues down, so the queue follows the list the
    /// menu showed. Empty until the first `likes.list`.
    likes_order: Mutex<Vec<i64>>,
    /// Set while `likes.list`'s background cover fetch runs, so a second
    /// menu open does not start another.
    covers_running: AtomicBool,
}

/// Acquires the daemon lock, binds the control socket, then accepts
/// connections forever, one `tokio::spawn`ed task each. Returns only on a
/// startup failure or an unrecoverable `accept` error; a clean shutdown is
/// out of scope for this skeleton (systemd's `Restart=on-failure` plus
/// SIGTERM/process exit is enough for T020 -- see `contrib/aurluned.service`).
pub async fn serve(config: DaemonConfig) -> Result<(), DaemonError> {
    let _lock = acquire_lock(&config.lock_path)?;
    let listener = bind_socket(&config.socket_path)?;

    // `_first_event_receiver`'s only job is keeping the channel alive past
    // `serve`'s own scope pointlessly -- `event_bus` (the `Sender` half,
    // cloned into `AppState`) is what actually keeps it alive; every real
    // receiver comes later from a `subscribe` request.
    let (event_bus, _first_event_receiver) = broadcast::channel(64);

    let state = Arc::new(AppState {
        pool: config.pool,
        sync_runner: config.sync_runner,
        player: config.player,
        started_at: Instant::now(),
        event_bus,
        likes_order: Mutex::new(Vec::new()),
        covers_running: AtomicBool::new(false),
    });

    tracing::info!(socket = %config.socket_path.display(), "aurluned listening");

    loop {
        let (stream, _addr) = listener.accept().await.map_err(DaemonError::Accept)?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            handle_connection(stream, state).await;
        });
    }
}

/// Exclusive, non-blocking `flock` on `lock_path` (creating the file if
/// missing). The returned [`File`] must be kept alive for as long as the
/// daemon runs: dropping it is what releases the lock.
fn acquire_lock(lock_path: &Path) -> Result<File, DaemonError> {
    create_parent_dir(lock_path)?;

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|source| DaemonError::OpenLock {
            path: lock_path.to_path_buf(),
            source,
        })?;

    match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(file),
        Err(Errno::WOULDBLOCK) => Err(DaemonError::AlreadyRunning {
            path: lock_path.to_path_buf(),
        }),
        Err(source) => Err(DaemonError::Lock {
            path: lock_path.to_path_buf(),
            source: source.into(),
        }),
    }
}

/// Binds `socket_path`, first unlinking any stale file left there -- safe
/// because [`serve`] only reaches this after [`acquire_lock`] succeeds, so
/// no live daemon can hold that path.
fn bind_socket(socket_path: &Path) -> Result<UnixListener, DaemonError> {
    create_parent_dir(socket_path)?;

    if socket_path.exists() {
        std::fs::remove_file(socket_path).map_err(|source| DaemonError::RemoveStaleSocket {
            path: socket_path.to_path_buf(),
            source,
        })?;
    }

    UnixListener::bind(socket_path).map_err(|source| DaemonError::Bind {
        path: socket_path.to_path_buf(),
        source,
    })
}

fn create_parent_dir(path: &Path) -> Result<(), DaemonError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent).map_err(|source| DaemonError::CreateDir {
        path: parent.to_path_buf(),
        source,
    })
}

/// One client connection: reads newline-delimited [`Request`]s and writes
/// back a [`Response`] per line, until EOF/a read error/a malformed line --
/// except a `subscribe` request, which acks once and then hands the
/// connection to [`stream_events`] for the rest of its life (contract:
/// "a subscribed connection carries only events from here on").
async fn handle_connection(stream: UnixStream, state: Arc<AppState>) {
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut writer = write_half;

    loop {
        let mut raw = String::new();
        match reader.read_line(&mut raw).await {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "control socket read failed");
                return;
            }
        }

        let request: Request = match serde_json::from_str(raw.trim_end()) {
            Ok(request) => request,
            Err(error) => {
                tracing::warn!(%error, line = raw.trim_end(), "malformed control-socket line");
                return;
            }
        };

        if let Command::Subscribe(args) = &request.command {
            // Subscribe to both broadcast channels before acking, so no
            // event sent between "client received the ack" and "server
            // started listening" can be missed.
            let sync_receiver = args
                .events
                .contains(&EventKind::Sync)
                .then(|| state.sync_runner.subscribe());
            let requested_general: Vec<EventKind> = args
                .events
                .iter()
                .copied()
                .filter(|kind| *kind != EventKind::Sync)
                .collect();
            let general_receiver = (!requested_general.is_empty())
                .then(|| (requested_general, state.event_bus.subscribe()));

            let ack = Response::ok(request.id, json!({}));
            if !write_response(&mut writer, &ack).await {
                return;
            }
            stream_events(&mut writer, &mut reader, sync_receiver, general_receiver).await;
            return;
        }

        let response = dispatch(&request, &state).await;
        if !write_response(&mut writer, &response).await {
            return;
        }
    }
}

/// Writes one line to `writer`. Returns `false` (instead of an error the
/// caller must match on) on any I/O failure, since every call site's only
/// reaction is "stop serving this connection".
async fn write_response(writer: &mut OwnedWriteHalf, response: &Response) -> bool {
    write_line(writer, response).await
}

async fn write_event(writer: &mut OwnedWriteHalf, event: &Event) -> bool {
    write_line(writer, event).await
}

async fn write_line<T: serde::Serialize>(writer: &mut OwnedWriteHalf, value: &T) -> bool {
    // `Response`/`Event` only ever hold `serde_json::Value` payloads built
    // by this module's own `json!` calls, so `to_string` failing here is
    // not a realistic runtime path -- but it is not a panic either way.
    let Ok(mut line) = serde_json::to_string(value) else {
        tracing::error!("failed to serialise a control-socket line");
        return false;
    };
    line.push('\n');
    if let Err(error) = writer.write_all(line.as_bytes()).await {
        tracing::warn!(%error, "control socket write failed");
        return false;
    }
    if let Err(error) = writer.flush().await {
        tracing::warn!(%error, "control socket flush failed");
        return false;
    }
    true
}

/// Every `cmd` this build answers with real data; anything else falls
/// through to the placeholder below. Playback/queue commands additionally
/// raise `track`/`state`/`queue` events on success (never on error --
/// a rejected command changed nothing) via [`publish_events_for`].
async fn dispatch(request: &Request, state: &Arc<AppState>) -> Response {
    let response = match &request.command {
        Command::Ping => Response::ok(
            request.id,
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "uptime_s": state.started_at.elapsed().as_secs(),
            }),
        ),
        Command::Status => status_response(request.id, state).await,
        Command::SyncRun => sync_run_response(request.id, &request.client, state).await,
        Command::SyncStatus => sync_status_response(request.id, state).await,
        Command::State => state_response(request.id, state).await,
        Command::Play(args) => {
            match state
                .player
                .play(args.track_id, &request.client.to_string())
                .await
            {
                Ok(()) => state_response(request.id, state).await,
                Err(error) => player_error_response(request.id, "play", error),
            }
        }
        Command::Pause => match state.player.pause().await {
            Ok(()) => state_response(request.id, state).await,
            Err(error) => player_error_response(request.id, "pause", error),
        },
        Command::Toggle => match state.player.toggle(&request.client.to_string()).await {
            Ok(()) => state_response(request.id, state).await,
            Err(error) => player_error_response(request.id, "toggle", error),
        },
        Command::Stop => match state.player.stop().await {
            Ok(()) => state_response(request.id, state).await,
            Err(error) => player_error_response(request.id, "stop", error),
        },
        Command::Next => match state.player.next(&request.client.to_string()).await {
            Ok(()) => state_response(request.id, state).await,
            Err(error) => player_error_response(request.id, "next", error),
        },
        Command::Prev => match state.player.prev(&request.client.to_string()).await {
            Ok(()) => state_response(request.id, state).await,
            Err(error) => player_error_response(request.id, "prev", error),
        },
        Command::Seek(args) => seek_response(request.id, args.position_ms, state).await,
        Command::Volume(args) => match state.player.set_volume(args.level).await {
            Ok(()) => state_response(request.id, state).await,
            Err(error) => player_error_response(request.id, "volume", error),
        },
        Command::QueueList => queue_list_response(request.id, &state.pool).await,
        Command::QueueAdd(args) => {
            match queue_add(&state.pool, &args.track_ids, &request.client.to_string()).await {
                Ok(()) => queue_list_response(request.id, &state.pool).await,
                Err(error) => queue_error_response(request.id, error),
            }
        }
        Command::QueueRemove(args) => match queue_remove(&state.pool, args.position).await {
            Ok(()) => queue_list_response(request.id, &state.pool).await,
            Err(error) => queue_error_response(request.id, error),
        },
        Command::QueueClear => match queue_clear(&state.pool).await {
            Ok(()) => Response::ok(request.id, json!({})),
            Err(error) => {
                tracing::error!(%error, "queue.clear failed");
                Response::err(
                    request.id,
                    ErrorPayload {
                        code: ErrorCode::DaemonBusy,
                        message: format!("queue.clear failed: {error}"),
                        need: None,
                        free: None,
                    },
                )
            }
        },
        Command::FilterSet(args) => {
            match state
                .player
                .set_filter_non_russian(args.non_russian_only)
                .await
            {
                Ok(()) => state_response(request.id, state).await,
                Err(error) => player_error_response(request.id, "filter.set", error),
            }
        }
        Command::LangOverride(args) => lang_override_response(request.id, args, &state.pool).await,
        Command::LangRecompute => lang_recompute_response(request.id, &state.pool).await,
        Command::Search(args) => search_local_response(request.id, args, &state.pool).await,
        Command::SearchYandex(args) => search_yandex_response(request.id, args, state).await,
        Command::Like(args) => like_response(request.id, args, true, state).await,
        Command::Unlike(args) => like_response(request.id, args, false, state).await,
        Command::History(args) => history_response(request.id, args, &state.pool).await,
        Command::Facets(args) => facets_response(request.id, args, &state.pool).await,
        Command::Profile(args) => profile_response(request.id, args, &state.pool).await,
        Command::FeedbackAdd(args) => {
            feedback_add_response(request.id, args, &request.client.to_string(), &state.pool).await
        }
        Command::Download(args) => download_response(request.id, args, state).await,
        Command::LikesList => likes_list_response(request.id, state).await,
        Command::LikesPlay(args) => {
            likes_play_response(request.id, args.track_id, &request.client, state).await
        }
        Command::WaveStart => match state.player.start_wave(&request.client.to_string()).await {
            Ok(()) => state_response(request.id, state).await,
            Err(error) => player_error_response(request.id, "wave.start", error),
        },
        _ => not_implemented_response(request.id),
    };

    if response.ok {
        publish_events_for(&request.command, &response, state).await;
    }
    response
}

/// A safety net, not a real code path: after T039 every `Command` variant
/// that can actually reach [`dispatch`]'s match has its own arm
/// (`Command::Subscribe` never does -- it is intercepted one layer up, see
/// its own handling before `dispatch` is even called). Kept as the
/// `match`'s fallback anyway so a future protocol variant that lands here
/// before its own daemon-side wiring fails honestly instead of refusing to
/// compile or panicking on an unmatched arm. The closed `ErrorCode` set
/// (contracts/control-protocol.md's `Errors:` line) has no dedicated
/// "not implemented" code; `bad_args` is the least-wrong existing one for
/// "this daemon build cannot service this request", named honestly in the
/// message rather than silently reused as if it meant something else.
fn not_implemented_response(id: u64) -> Response {
    Response::err(
        id,
        ErrorPayload {
            code: ErrorCode::BadArgs,
            message: "command not implemented in this daemon build yet".to_string(),
            need: None,
            free: None,
        },
    )
}

/// `status`: `{daemon, mpv, filter, disk: {used, budget}, last_sync, token_ok}`.
/// `mpv` reflects the supervised IPC session's live connection state
/// ([`Player::mpv_connected`]): `true` while a session is up, `false` in
/// the (normally brief) window between a lost session and the
/// supervisor's next respawn.
async fn status_response(id: u64, state: &Arc<AppState>) -> Response {
    let filter_non_russian = player_filter_non_russian(&state.pool)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "status: reading player_state.filter_non_russian failed");
            false
        });
    let budget_bytes = aurlune_core::catalogue::settings::get_budget_bytes(&state.pool)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "status: reading settings.budget_bytes failed");
            aurlune_core::catalogue::settings::DEFAULT_BUDGET_BYTES
        });
    let used_bytes = catalogue_used_bytes(&state.pool)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "status: reading catalogue disk usage failed");
            0
        });
    let last_sync = last_sync_run(&state.pool).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "status: reading the last sync_runs row failed");
        None
    });
    let token_ok = aurlune_core::config::read_token().is_ok();

    Response::ok(
        id,
        json!({
            "daemon": true,
            "mpv": state.player.mpv_connected(),
            "filter": filter_non_russian,
            "disk": { "used": used_bytes, "budget": budget_bytes },
            "last_sync": last_sync,
            "token_ok": token_ok,
        }),
    )
}

/// `sync.run`: runs one sync pass to completion on this connection --
/// `SyncRunner::run` is one atomic async call with no separate
/// "start"/"await" split to fire-and-forget it from (see its module doc),
/// so this request blocks its own caller until the run finishes. A client
/// subscribed to `sync` events on another connection still sees progress
/// live while this call is in flight (`tests/control_flow.rs` proves
/// exactly that).
async fn sync_run_response(id: u64, client: &ClientKind, state: &Arc<AppState>) -> Response {
    let trigger = trigger_for_client(client);
    match state.sync_runner.run(trigger).await {
        Ok(run) => Response::ok(id, json!({ "run_id": run.id })),
        Err(error) => {
            tracing::error!(%error, "sync.run failed to record a sync_runs row");
            // No code in the closed contract set names an internal storage
            // failure; `daemon_busy` is the least-wrong existing one for
            // "the daemon could not service this request right now".
            Response::err(
                id,
                ErrorPayload {
                    code: ErrorCode::DaemonBusy,
                    message: format!("sync run failed: {error}"),
                    need: None,
                    free: None,
                },
            )
        }
    }
}

/// `sync.status`: the last `sync_runs` row, or `null` if none exists yet.
async fn sync_status_response(id: u64, state: &Arc<AppState>) -> Response {
    match last_sync_run(&state.pool).await {
        Ok(row) => Response::ok(id, row.unwrap_or(Value::Null)),
        Err(error) => {
            tracing::error!(%error, "sync.status read failed");
            Response::ok(id, Value::Null)
        }
    }
}

/// `play`/`pause`/... arrive from `cli`/`tui`/an MCP session; only the
/// latter maps to the `mcp` trigger label -- `nightly` is reserved for the
/// scheduler's own automatic run (`scheduler.rs`, not wired yet).
fn trigger_for_client(client: &ClientKind) -> Trigger {
    match client {
        ClientKind::Mcp(_) => Trigger::Mcp,
        ClientKind::Cli | ClientKind::Tui => Trigger::Manual,
    }
}

/// `SELECT filter_non_russian FROM player_state WHERE id = 1` -- the
/// migration guarantees exactly one such row (data-model.md invariant).
async fn player_filter_non_russian(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    let row = sqlx::query("SELECT filter_non_russian FROM player_state WHERE id = 1")
        .fetch_one(pool)
        .await?;
    Ok(row.try_get::<i64, _>("filter_non_russian")? != 0)
}

/// `SUM(size_bytes)` across every catalogued track, `0` for an empty
/// catalogue -- the same accounting `sync/downloader.rs`'s budget check
/// uses, duplicated here as one line rather than widening that module's
/// visibility across the crate boundary for a single `status` field.
async fn catalogue_used_bytes(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let total: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(size_bytes), 0) FROM tracks")
        .fetch_one(pool)
        .await?;
    Ok(total.max(0) as u64)
}

/// The last `sync_runs` row (by `id`), shaped to match what `sync.status`
/// hands back over the wire, or `None` if no run has happened yet.
async fn last_sync_run(pool: &SqlitePool) -> Result<Option<Value>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, started_at, finished_at, \"trigger\", outcome, new_count, \
         unliked_count, failed_count, bytes_added, error \
         FROM sync_runs ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };

    Ok(Some(json!({
        "id": row.try_get::<i64, _>("id")?,
        "started_at": row.try_get::<Option<String>, _>("started_at")?,
        "finished_at": row.try_get::<Option<String>, _>("finished_at")?,
        "trigger": row.try_get::<String, _>("trigger")?,
        "outcome": row.try_get::<Option<String>, _>("outcome")?,
        "new_count": row.try_get::<Option<i64>, _>("new_count")?,
        "unliked_count": row.try_get::<Option<i64>, _>("unliked_count")?,
        "failed_count": row.try_get::<Option<i64>, _>("failed_count")?,
        "bytes_added": row.try_get::<Option<i64>, _>("bytes_added")?,
        "error": row.try_get::<Option<String>, _>("error")?,
    })))
}

/// `state`'s response body, shared by `state` itself and every playback
/// command that answers with the post-command state
/// (contracts/control-protocol.md: `play`/`pause`/`toggle`/`stop`/`next`/
/// `prev`/`seek`/`volume` all list `state` as their `data`).
async fn state_response(id: u64, state: &Arc<AppState>) -> Response {
    match state_data(state).await {
        Ok(data) => Response::ok(id, data),
        Err(error) => {
            tracing::error!(%error, "state: reading player_state/queue failed");
            Response::err(
                id,
                ErrorPayload {
                    code: ErrorCode::DaemonBusy,
                    message: format!("failed to read player state: {error}"),
                    need: None,
                    free: None,
                },
            )
        }
    }
}

/// Builds `{status, track, position_ms, duration_ms, started_by,
/// filter_non_russian, queue_len, volume, can_autostart, wave}`:
/// [`Player::snapshot`] for the in-memory half (status/track/position/
/// volume), one `player_state` row for `started_by`/`filter_non_russian`/
/// `paused_at` (persisted by every `Player::persist` call, so this is
/// never stale by more than the command that just ran), `COUNT(*)` on
/// `queue`, and `can_autostart` (mcp-tools.md `player_state`; T039) folded
/// in from those same two pieces plus `settings.autostart_idle_minutes` --
/// see [`can_autostart`]'s own doc for the exact rule.
async fn state_data(state: &Arc<AppState>) -> Result<Value, sqlx::Error> {
    let snapshot = state.player.snapshot().await;

    let row = sqlx::query(
        "SELECT started_by, filter_non_russian, paused_at FROM player_state WHERE id = 1",
    )
    .fetch_one(&state.pool)
    .await?;
    let started_by: Option<String> = row.try_get("started_by")?;
    let filter_non_russian = row.try_get::<i64, _>("filter_non_russian")? != 0;
    let paused_at: Option<String> = row.try_get("paused_at")?;
    let queue_len: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM queue")
        .fetch_one(&state.pool)
        .await?;

    let idle_minutes = aurlune_core::catalogue::settings::get_autostart_idle_minutes(&state.pool)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "state: reading settings.autostart_idle_minutes failed");
            aurlune_core::catalogue::settings::DEFAULT_AUTOSTART_IDLE_MINUTES
        });

    let duration_ms = snapshot
        .track
        .as_ref()
        .map(|track| track.duration_ms)
        .unwrap_or(0);

    Ok(json!({
        "status": playback_status_label(snapshot.status),
        "track": snapshot.track,
        "position_ms": snapshot.position_ms,
        "duration_ms": duration_ms,
        "started_by": started_by.unwrap_or_else(|| "auto".to_string()),
        "filter_non_russian": filter_non_russian,
        "queue_len": queue_len,
        "can_autostart": can_autostart(snapshot.status, paused_at.as_deref(), idle_minutes),
        "volume": snapshot.volume,
        "wave": state.player.wave_active().await,
    }))
}

fn playback_status_label(status: PlaybackStatus) -> &'static str {
    match status {
        PlaybackStatus::Playing => "playing",
        PlaybackStatus::Paused => "paused",
        PlaybackStatus::Stopped => "stopped",
    }
}

/// mcp-tools.md `player_state`: "`can_autostart` (true only when stopped,
/// or paused longer than idle minutes)" -- the etiquette guard a second
/// MCP session's `player_state` read relies on before it may start
/// playback unasked (contracts/mcp-tools.md: "Autonomous start is allowed
/// only when `can_autostart` is true"). `playing` is never autostart-
/// eligible no matter how long it has run; `stopped` always is; `paused`
/// becomes eligible once `paused_at` is older than `idle_minutes`. A
/// `paused` row with no `paused_at`, or one that fails to parse as RFC
/// 3339 (every `paused_at` this daemon writes is `DateTime<Utc>::
/// to_rfc3339()` -- see `player.rs`'s `persist` -- so a parse failure only
/// means corrupt/foreign data), degrades to `false`: fail closed, since
/// the whole point of this flag is to stop a second session from
/// interrupting a human who might still be at the keyboard.
fn can_autostart(status: PlaybackStatus, paused_at: Option<&str>, idle_minutes: u32) -> bool {
    match status {
        PlaybackStatus::Stopped => true,
        PlaybackStatus::Playing => false,
        PlaybackStatus::Paused => {
            let Some(paused_at) = paused_at else {
                return false;
            };
            let Ok(paused_at) = DateTime::parse_from_rfc3339(paused_at) else {
                return false;
            };
            let idle_since = Utc::now() - paused_at.with_timezone(&Utc);
            idle_since > Duration::minutes(i64::from(idle_minutes))
        }
    }
}

/// `seek {position_ms}`: contracts/control-protocol.md gives no `track_id`
/// (unlike mpris `SetPosition`, which races an explicit one against a
/// track change), so this seeks *the current track* -- reading it fresh
/// from [`Player::snapshot`] and calling [`Player::seek_absolute`] with its
/// own id closes that race the same way mpris's caller does. Nothing
/// currently playing is not an error: there is nothing to seek, so this
/// falls straight through to the (unchanged) state.
async fn seek_response(id: u64, position_ms: i64, state: &Arc<AppState>) -> Response {
    let snapshot = state.player.snapshot().await;
    if let Some(track) = snapshot.track
        && let Err(error) = state.player.seek_absolute(track.id, position_ms).await
    {
        return player_error_response(id, "seek", error);
    }
    state_response(id, state).await
}

/// Maps a [`PlayerError`] to contracts/control-protocol.md's closed
/// `error.code` set. `player.rs`'s error variants were never designed 1:1
/// against that set (it predates T025), so this is the same "least-wrong
/// existing code, honest message" policy [`not_implemented_response`] and
/// `sync_run_response` already use for the same reason: `TrackNotFound`
/// covers both "no such track" and "no file for a track that does exist"
/// (`player.rs`'s `start_track` conflates them, see its own doc), and every
/// catalogue/journal/settings/storage failure is an internal problem the
/// closed set has no dedicated code for either.
fn player_error_response(id: u64, context: &str, error: PlayerError) -> Response {
    let code = match &error {
        PlayerError::TrackNotFound(_) | PlayerError::NothingToPlay => ErrorCode::NotFound,
        PlayerError::Mpv(_) => ErrorCode::MpvDead,
        PlayerError::Live(_) => ErrorCode::Offline,
        PlayerError::Tracks(_)
        | PlayerError::Journal(_)
        | PlayerError::Settings(_)
        | PlayerError::Storage(_)
        | PlayerError::CorruptStatus(_) => ErrorCode::DaemonBusy,
    };
    if matches!(code, ErrorCode::DaemonBusy) {
        tracing::error!(%error, context, "player command failed on an internal error");
    } else {
        tracing::warn!(%error, context, "player command rejected");
    }
    Response::err(
        id,
        ErrorPayload {
            code,
            message: format!("{context}: {error}"),
            need: None,
            free: None,
        },
    )
}

/// `lang.override {track_id, lang}`: sets or clears (`lang: null`) the
/// manual override via `aurlune-core`'s `catalogue::tracks::set_lang_override`,
/// then answers with the updated `track` (contracts/control-protocol.md:
/// `lang.override` -> `track`). Bypasses nothing itself -- `filter.set`'s
/// bypass rules are about track *selection*, not this direct-by-id write.
async fn lang_override_response(id: u64, args: &LangOverrideArgs, pool: &SqlitePool) -> Response {
    if let Err(error) = tracks::set_lang_override(pool, args.track_id, args.lang).await {
        return tracks_error_response(id, "lang.override", error);
    }
    match tracks::by_id(pool, args.track_id).await {
        Ok(Some(track)) => Response::ok(id, json!(track_row_to_track(&track))),
        Ok(None) => {
            tracks_error_response(id, "lang.override", TracksError::NotFound(args.track_id))
        }
        Err(error) => tracks_error_response(id, "lang.override", error),
    }
}

/// `lang.recompute`: re-runs FR-013 classification over the whole catalogue
/// via `aurlune-core::lang::recompute_all`, answering `{changed}`
/// (contracts/control-protocol.md). Never touches `lang_override` (see that
/// function's own doc), so a manual override from `lang.override` survives
/// a recompute unchanged.
async fn lang_recompute_response(id: u64, pool: &SqlitePool) -> Response {
    match lang::recompute_all(pool).await {
        Ok(changed) => Response::ok(id, json!({ "changed": changed })),
        Err(error) => tracks_error_response(id, "lang.recompute", error),
    }
}

/// Maps a [`TracksError`] to contracts/control-protocol.md's closed
/// `error.code` set for `lang.override`/`lang.recompute` -- the same
/// "least-wrong existing code, honest message" policy [`player_error_response`]
/// and [`queue_error_response`] already use: this set predates a dedicated
/// code for a missing catalogue row or an internal storage/decode failure.
fn tracks_error_response(id: u64, context: &str, error: TracksError) -> Response {
    let code = match &error {
        TracksError::NotFound(_) => ErrorCode::NotFound,
        _ => ErrorCode::DaemonBusy,
    };
    if matches!(code, ErrorCode::DaemonBusy) {
        tracing::error!(%error, context, "lang command failed on an internal error");
    } else {
        tracing::warn!(%error, context, "lang command rejected");
    }
    Response::err(
        id,
        ErrorPayload {
            code,
            message: format!("{context}: {error}"),
            need: None,
            free: None,
        },
    )
}

/// contracts/control-protocol.md's default result count when `search`/
/// `search.yandex` omit `limit` -- research.md R1's own `/search` example
/// query (`page-size=20`).
const DEFAULT_SEARCH_LIMIT: u32 = 20;

/// `search {text, limit?}`: local catalogue only, via
/// `catalogue::tracks::search_local` (`aurlune-core` already owns this,
/// see that function's own doc for why it is a Rust-side Unicode-correct
/// filter rather than a SQL `LIKE`). Answers `{items: [track]}` -- the same
/// wire `track` shape every other command uses, unlike `search.yandex`
/// below, since a local result is already a full catalogue row.
async fn search_local_response(id: u64, args: &SearchArgs, pool: &SqlitePool) -> Response {
    let limit = args.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
    match tracks::search_local(pool, &args.text, limit).await {
        Ok(rows) => {
            let items: Vec<Value> = rows
                .iter()
                .map(|row| json!(track_row_to_track(row)))
                .collect();
            Response::ok(id, json!({ "items": items }))
        }
        Err(error) => tracks_error_response(id, "search", error),
    }
}

/// `search.yandex {text, limit?}`: remote-only, via the new
/// `SyncRunner::search` (a thin forward to `yandex::search::search_tracks`,
/// see that module's doc). Answers `{items: [track_remote]}` --
/// deliberately a *different*, smaller shape than `search`'s `track`
/// (contracts/control-protocol.md itself distinguishes `track` from
/// `track_remote`): a remote hit is not yet a catalogue row, so it has no
/// `lang`/`liked`/`source`/`file_present`/`cover_path` to report, only
/// `album_id` (contracts/cli.md needs it for the `y:<id>:<album>` short id
/// `lune search --yandex`/`lune download` build on top of this).
async fn search_yandex_response(id: u64, args: &SearchArgs, state: &Arc<AppState>) -> Response {
    let limit = args.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
    match state.sync_runner.search(&args.text, limit).await {
        Ok(tracks) => {
            let items: Vec<Value> = tracks.iter().map(remote_track_to_json).collect();
            Response::ok(id, json!({ "items": items }))
        }
        Err(error) => client_error_response(id, "search.yandex", error),
    }
}

/// One `yandex::models::FullTrack` -> one `track_remote` wire object. Only
/// the first `albums[]` entry is consulted (same convention
/// `catalogue::tracks::upsert` uses for a batched `/tracks` full track:
/// research.md R1 never documents a track carrying more than one album
/// pairing that matters here).
fn remote_track_to_json(track: &FullTrack) -> Value {
    let album = track.albums.first();
    let album_id = album.map(|a| a.id).unwrap_or(0);
    let explicit = track.content_warning.as_deref() == Some("explicit")
        || album.is_some_and(|a| a.content_warning.as_deref() == Some("explicit"));
    json!({
        "id": track.id,
        "album_id": album_id,
        "title": track.title,
        "artists": track.artists.iter().map(|a| a.name.clone()).collect::<Vec<_>>(),
        "album": album.and_then(|a| a.title.clone()),
        "genre": album.and_then(|a| a.genre.clone()),
        "year": album.and_then(|a| a.year),
        "duration_ms": track.duration_ms.unwrap_or(0),
        "explicit": explicit,
        "has_lyrics": track.lyrics_available.unwrap_or(false),
    })
}

/// Maps a [`ClientError`] (the canonical `yandex::client::YandexClient`
/// failure type -- `SyncRunner::search`'s own error) to
/// contracts/control-protocol.md's closed `error.code` set: `Transport`
/// (no response at all) is the one shape that unambiguously means
/// "offline" per that set's own `offline` code; everything else (a bad
/// status past the client's own retry ladder, a body that failed to
/// decode, a client that failed to build) is an internal problem the
/// closed set has no dedicated code for, so it falls to `daemon_busy` --
/// the same "least-wrong existing code, honest message" policy
/// [`player_error_response`]/[`tracks_error_response`]/[`queue_error_response`]
/// already use. `InvalidToken` maps to `token_invalid` since that is
/// exactly what the closed set's own code names.
fn client_error_response(id: u64, context: &str, error: ClientError) -> Response {
    let code = match &error {
        ClientError::Transport { .. } => ErrorCode::Offline,
        ClientError::InvalidToken => ErrorCode::TokenInvalid,
        ClientError::Status { .. } | ClientError::Decode { .. } | ClientError::Build(_) => {
            ErrorCode::DaemonBusy
        }
    };
    if matches!(code, ErrorCode::DaemonBusy) {
        tracing::error!(%error, context, "yandex request failed on an internal error");
    } else {
        tracing::warn!(%error, context, "yandex request failed");
    }
    Response::err(
        id,
        ErrorPayload {
            code,
            message: format!("{context}: {error}"),
            need: None,
            free: None,
        },
    )
}

/// Failure performing a `like`/`unlike` command, distinct from
/// [`QueueError`]/[`TracksError`] mapping alone: `NoCurrentTrack` is this
/// command's own concept (contracts/control-protocol.md: "no `track_id`
/// targets the current track"), not something `catalogue::tracks` could
/// ever report.
#[derive(Debug, Error)]
enum LikeCommandError {
    #[error("no track_id given and nothing is currently playing")]
    NoCurrentTrack,
    #[error("catalogue error: {0}")]
    Tracks(#[from] TracksError),
    #[error("catalogue storage error: {0}")]
    Storage(#[from] sqlx::Error),
}

fn like_error_response(id: u64, error: LikeCommandError) -> Response {
    let code = match &error {
        LikeCommandError::NoCurrentTrack => ErrorCode::NotFound,
        LikeCommandError::Tracks(TracksError::NotFound(_)) => ErrorCode::NotFound,
        LikeCommandError::Tracks(TracksError::ClaudeSourceProtected(_)) => ErrorCode::BadArgs,
        LikeCommandError::Tracks(_) | LikeCommandError::Storage(_) => ErrorCode::DaemonBusy,
    };
    if matches!(code, ErrorCode::DaemonBusy) {
        tracing::error!(%error, "like/unlike command failed on an internal error");
    } else {
        tracing::warn!(%error, "like/unlike command rejected");
    }
    Response::err(
        id,
        ErrorPayload {
            code,
            message: error.to_string(),
            need: None,
            free: None,
        },
    )
}

/// `like`/`unlike {track_id?}` -> `{track_id, liked, remote: "ok" or
/// "pending"}` (contracts/control-protocol.md). `want_liked` picks the
/// direction (`true` for `like`, `false` for `unlike`); both share every
/// other step: resolve the target track (explicit `track_id`, or the
/// current track from [`Player::snapshot`] when omitted), write the local
/// `liked` flag unconditionally, then attempt the live Yandex call and
/// report whichever `remote` outcome it produced.
///
/// FR-017 ("failure to reach Yandex MUST keep the local like and report
/// the pending remote update") applies all the way down: [`set_local_liked`]
/// always succeeds before any network is attempted, and every network
/// failure this function can hit -- resolving the account uid, or the
/// live `yandex::likes::like`/`unlike` call itself -- degrades to
/// `remote: "pending"` (queued in `pending_likes` for the next sync to
/// retry) rather than turning the whole command into an error response.
/// Only a *local* failure (no such track, a claude-protected unlike, a
/// storage error) is ever reported as one.
async fn like_response(
    id: u64,
    args: &LikeArgs,
    want_liked: bool,
    state: &Arc<AppState>,
) -> Response {
    let track_id = match args.track_id {
        Some(track_id) => track_id,
        None => match state.player.snapshot().await.track {
            Some(track) => track.id,
            None => return like_error_response(id, LikeCommandError::NoCurrentTrack),
        },
    };

    let track = match tracks::by_id(&state.pool, track_id).await {
        Ok(Some(track)) => track,
        Ok(None) => {
            return like_error_response(
                id,
                LikeCommandError::Tracks(TracksError::NotFound(track_id)),
            );
        }
        Err(error) => return like_error_response(id, LikeCommandError::Tracks(error)),
    };

    if let Err(error) = set_local_liked(&state.pool, track.id, want_liked).await {
        return like_error_response(id, error);
    }

    let remote = remote_like_outcome(state, track.id, track.album_id, want_liked).await;

    Response::ok(
        id,
        json!({
            "track_id": track_id,
            "liked": want_liked,
            "remote": remote_outcome_label(remote),
        }),
    )
}

/// The local half of [`like_response`]. `unlike` reuses
/// `catalogue::tracks::mark_unliked` verbatim (including its
/// `ClaudeSourceProtected` refusal -- data-model.md's "`source='claude'`
/// tracks are never touched by unlike-marking" invariant applies here too,
/// not just during sync). `like` has no equivalent catalogue function yet,
/// so this writes `tracks.liked`/`liked_at`/`unliked_at` directly, the same
/// direct-SQL approach this file already uses for `queue`/`player_state`/
/// `sync_runs`; `liked_at = COALESCE(liked_at, ?)` matches data-model.md's
/// "liked_at: first seen liked" wording -- a re-like after an unlike keeps
/// the original timestamp rather than overwriting it.
async fn set_local_liked(
    pool: &SqlitePool,
    track_id: i64,
    want_liked: bool,
) -> Result<(), LikeCommandError> {
    if want_liked {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE tracks SET liked = 1, liked_at = COALESCE(liked_at, ?), unliked_at = NULL \
             WHERE id = ?",
        )
        .bind(now)
        .bind(track_id)
        .execute(pool)
        .await
        .map_err(LikeCommandError::Storage)?;
        Ok(())
    } else {
        tracks::mark_unliked(pool, track_id, Utc::now())
            .await
            .map_err(LikeCommandError::Tracks)
    }
}

/// The remote half of [`like_response`]: never returns an error to its
/// caller (see that function's doc on why) -- every failure degrades to
/// [`RemoteOutcome::Pending`], either by falling through into
/// `yandex::likes::like`/`unlike`'s own pending-queue write (when the
/// account uid resolved but the live call itself failed) or, one step
/// earlier, this function's own [`enqueue_pending_like`] (when even
/// resolving the account uid failed, so `yandex::likes::like`/`unlike`
/// cannot be called at all).
async fn remote_like_outcome(
    state: &Arc<AppState>,
    track_id: i64,
    album_id: i64,
    want_liked: bool,
) -> RemoteOutcome {
    let uid = match state.sync_runner.account_uid().await {
        Ok(uid) => uid,
        Err(error) => {
            tracing::warn!(%error, track_id, "like/unlike: could not resolve the account uid, queuing pending_likes");
            return enqueue_pending_like(&state.pool, track_id, album_id, want_liked).await;
        }
    };

    let http = state.sync_runner.yandex_client();
    let result = if want_liked {
        likes::like(http, &state.pool, uid, track_id, album_id).await
    } else {
        likes::unlike(http, &state.pool, uid, track_id, album_id).await
    };

    match result {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::error!(%error, track_id, "like/unlike: pending_likes queue write failed");
            RemoteOutcome::Pending
        }
    }
}

/// Queues one `pending_likes` row directly (mirrors
/// `yandex::likes`'s own private `enqueue_pending`, which stays private --
/// see that module's doc on the pending-queue schema). Only reached from
/// [`remote_like_outcome`]
/// when the account uid itself could not be resolved, one step earlier
/// than where `yandex::likes::like`/`unlike` would have queued the same
/// row for the same reason.
async fn enqueue_pending_like(
    pool: &SqlitePool,
    track_id: i64,
    album_id: i64,
    want_liked: bool,
) -> RemoteOutcome {
    let action = if want_liked { "like" } else { "unlike" };
    let result = sqlx::query(
        "INSERT INTO pending_likes (track_id, album_id, action, created_at, attempts) \
         VALUES (?, ?, ?, ?, 0)",
    )
    .bind(track_id)
    .bind(album_id)
    .bind(action)
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await;

    if let Err(error) = result {
        tracing::error!(%error, track_id, "like/unlike: failed to queue a pending_likes row");
    }
    RemoteOutcome::Pending
}

fn remote_outcome_label(outcome: RemoteOutcome) -> &'static str {
    match outcome {
        RemoteOutcome::Ok => "ok",
        RemoteOutcome::Pending => "pending",
    }
}

/// `history`'s row count when `limit` is omitted -- contracts/control-
/// protocol.md leaves it unset with no stated default. Matches
/// `DEFAULT_SEARCH_LIMIT`'s own role: a generous-but-bounded answer for an
/// interactive `lune history` call, not a paging API.
const DEFAULT_HISTORY_LIMIT: u32 = 50;

/// Failure serving a `history` command.
#[derive(Debug, Error)]
enum HistoryError {
    #[error("catalogue storage error: {0}")]
    Storage(#[from] sqlx::Error),
    #[error("catalogue error: {0}")]
    Tracks(#[from] TracksError),
}

fn history_error_response(id: u64, error: HistoryError) -> Response {
    tracing::error!(%error, "history failed");
    Response::err(
        id,
        ErrorPayload {
            code: ErrorCode::DaemonBusy,
            message: format!("history: {error}"),
            need: None,
            free: None,
        },
    )
}

/// `history {limit?, since?}` -> `{items: [play_event_with_track]}`
/// (contracts/control-protocol.md). This is the read side of the journal
/// T037's own job names -- confirming every `play_events.source` string
/// (`cli` / `media-key` / `mpris` / `mcp:<session>` / `auto`) actually
/// reaches this table is `tests/journal_sources.rs`'s job, not this
/// function's; this function only has to surface whatever is already
/// there.
async fn history_response(id: u64, args: &HistoryArgs, pool: &SqlitePool) -> Response {
    let limit = args.limit.unwrap_or(DEFAULT_HISTORY_LIMIT);
    match history_items(pool, limit, args.since.as_deref()).await {
        Ok(items) => Response::ok(id, json!({ "items": items })),
        Err(error) => history_error_response(id, error),
    }
}

/// One raw `play_events` row, before it is known whether `track_id` still
/// resolves in `tracks`.
struct HistoryRow {
    id: i64,
    track_id: i64,
    started_at: String,
    ended_at: Option<String>,
    outcome: Option<String>,
    elapsed_ms: Option<i64>,
    source: String,
}

/// Newest-`started_at`-first (unlike `queue`, which is FIFO by
/// `position`, "history" reads naturally with the most recent play on
/// top), optionally filtered to `started_at >= since`. Every
/// `started_at` this daemon writes is `DateTime<Utc>::to_rfc3339()`,
/// whose fixed-width, zero-padded format sorts identically to
/// chronological order under a plain text `>=`, so `since` never needs
/// parsing on either side -- a malformed `since` string just matches
/// nothing rather than erroring.
async fn fetch_history_rows(
    pool: &SqlitePool,
    limit: u32,
    since: Option<&str>,
) -> Result<Vec<HistoryRow>, sqlx::Error> {
    let raw_rows = match since {
        Some(since) => {
            sqlx::query(
                "SELECT id, track_id, started_at, ended_at, outcome, elapsed_ms, source \
                 FROM play_events WHERE started_at >= ? \
                 ORDER BY started_at DESC, id DESC LIMIT ?",
            )
            .bind(since)
            .bind(i64::from(limit))
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query(
                "SELECT id, track_id, started_at, ended_at, outcome, elapsed_ms, source \
                 FROM play_events ORDER BY started_at DESC, id DESC LIMIT ?",
            )
            .bind(i64::from(limit))
            .fetch_all(pool)
            .await?
        }
    };

    raw_rows
        .into_iter()
        .map(|row| {
            Ok(HistoryRow {
                id: row.try_get("id")?,
                track_id: row.try_get("track_id")?,
                started_at: row.try_get("started_at")?,
                ended_at: row.try_get("ended_at")?,
                outcome: row.try_get("outcome")?,
                elapsed_ms: row.try_get("elapsed_ms")?,
                source: row.try_get("source")?,
            })
        })
        .collect()
}

/// One `play_event_with_track` per row, joined against `tracks` one row
/// at a time -- the same one-row-at-a-time approach `queue_items` uses
/// against the same table, and for the same reason (a declared, not
/// enforced, foreign key). A row whose `track_id` no longer resolves is
/// skipped rather than failing the whole page.
async fn history_items(
    pool: &SqlitePool,
    limit: u32,
    since: Option<&str>,
) -> Result<Vec<Value>, HistoryError> {
    let rows = fetch_history_rows(pool, limit, since).await?;

    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(track) = tracks::by_id(pool, row.track_id).await? else {
            continue;
        };
        items.push(json!({
            "id": row.id,
            "track_id": row.track_id,
            "started_at": row.started_at,
            "ended_at": row.ended_at,
            "outcome": row.outcome,
            "elapsed_ms": row.elapsed_ms,
            "source": row.source,
            "track": track_row_to_track(&track),
        }));
    }
    Ok(items)
}

/// `facets {genre?, lang?, has_lyrics?, decade?, artist?, min_ms?, max_ms?,
/// exclude_recent_hours?, limit?}` -> `{items, facet_counts}`
/// (contracts/control-protocol.md), a thin forward onto
/// `aurlune-core::select::facets` (T038) -- every filter and the
/// candidate/counts shape live there, not in this daemon.
async fn facets_response(id: u64, args: &FacetsArgs, pool: &SqlitePool) -> Response {
    match select::facets(pool, args).await {
        Ok(result) => Response::ok(id, json!(result)),
        Err(error) => select_error_response(id, "facets", error),
    }
}

/// `profile {days?}` -> `{genres, artists, decades, recent,
/// feedback_summary, totals}` (contracts/control-protocol.md), a thin
/// forward onto `aurlune-core::select::profile` (T038).
async fn profile_response(id: u64, args: &ProfileArgs, pool: &SqlitePool) -> Response {
    match select::profile(pool, args.days).await {
        Ok(result) => Response::ok(id, json!(result)),
        Err(error) => select_error_response(id, "profile", error),
    }
}

/// Maps a [`SelectError`] (`facets`/`profile`'s own failure type) to the
/// closed `error.code` set: nothing in the set names "a stored value
/// failed to parse" or "a query failed", so every variant falls to the
/// same `daemon_busy` policy this file already uses for other internal
/// storage errors elsewhere (`tracks_error_response`,
/// `client_error_response`).
fn select_error_response(id: u64, context: &str, error: SelectError) -> Response {
    tracing::error!(%error, context, "select command failed on an internal error");
    Response::err(
        id,
        ErrorPayload {
            code: ErrorCode::DaemonBusy,
            message: format!("{context}: {error}"),
            need: None,
            free: None,
        },
    )
}

/// `feedback.add {track_id?, session_key?, verdict, note?}` -> a
/// `feedback` row (contracts/control-protocol.md), via
/// `catalogue::feedback::add` (data-model.md `feedback`). `asked_by` is
/// `request.client.to_string()` -- the same actor string every other
/// command in this file threads through verbatim (`like`/`unlike`'s
/// `remote_like_outcome`, `journal::start`'s `source`).
async fn feedback_add_response(
    id: u64,
    args: &FeedbackAddArgs,
    asked_by: &str,
    pool: &SqlitePool,
) -> Response {
    match feedback::add(
        pool,
        args.track_id,
        args.session_key.as_deref(),
        args.verdict,
        args.note.as_deref(),
        asked_by,
        Utc::now(),
    )
    .await
    {
        Ok(row) => Response::ok(id, feedback_row_to_json(&row)),
        Err(error) => {
            tracing::error!(%error, "feedback.add failed on an internal error");
            Response::err(
                id,
                ErrorPayload {
                    code: ErrorCode::DaemonBusy,
                    message: format!("feedback.add: {error}"),
                    need: None,
                    free: None,
                },
            )
        }
    }
}

/// One `catalogue::feedback::FeedbackRow` -> the wire `feedback` row
/// (contracts/control-protocol.md `feedback.add`'s `data`).
fn feedback_row_to_json(row: &FeedbackRow) -> Value {
    json!({
        "id": row.id,
        "track_id": row.track_id,
        "session_key": row.session_key,
        "verdict": row.verdict,
        "note": row.note,
        "asked_by": row.asked_by,
        "recorded_at": row.recorded_at,
    })
}

/// `download {track_id, album_id?}` or `{yandex_query}` -> `{track,
/// bytes}` (contracts/control-protocol.md), via the new
/// `SyncRunner::download_track` -- see that method's own doc for the
/// `source='claude'`/never-forced-liked rule. An over-budget attempt
/// answers `error.code = "over_budget"` with `need`/`free`
/// (contracts/control-protocol.md's closed error set already names it;
/// mcp-tools.md's `download` row and this task's own proof both name this
/// exact mapping) instead of a success payload.
async fn download_response(id: u64, args: &DownloadArgs, state: &Arc<AppState>) -> Response {
    let (track_id, album_id) = match resolve_download_target(id, args, state).await {
        Ok(pair) => pair,
        Err(response) => return response,
    };

    match state
        .sync_runner
        .download_track(track_id, album_id, TrackSource::Claude)
        .await
    {
        Ok(DownloadTrackOutcome::Downloaded { track, size_bytes }) => Response::ok(
            id,
            json!({
                "track": track_row_to_track(&track),
                "bytes": size_bytes,
            }),
        ),
        Ok(DownloadTrackOutcome::OverBudget { need, free }) => Response::err(
            id,
            ErrorPayload {
                code: ErrorCode::OverBudget,
                message: "download refused: over the disk budget".to_string(),
                need: Some(need),
                free: Some(free),
            },
        ),
        Err(error) => download_error_response(id, error),
    }
}

/// Resolves `download`'s two argument shapes into a concrete `(track_id,
/// album_id)` pair. `ById` uses its own `album_id` when given, else the
/// catalogue's own pairing for that id if it is already known there, else
/// `0` (data-model.md: "0 if unknown" -- the same fallback `ShortTrack`
/// itself uses for a missing `albumId`). `ByQuery` resolves via
/// `search.yandex`'s own `SyncRunner::search` and takes the first hit --
/// the same "first result wins" policy contracts/cli.md's `y:<id>:<album>`
/// short id already assumes for a Yandex search result.
async fn resolve_download_target(
    id: u64,
    args: &DownloadArgs,
    state: &Arc<AppState>,
) -> Result<(i64, i64), Response> {
    match args {
        DownloadArgs::ById { track_id, album_id } => {
            let album_id = match album_id {
                Some(album_id) => *album_id,
                None => tracks::by_id(&state.pool, *track_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|row| row.album_id)
                    .unwrap_or(0),
            };
            Ok((*track_id, album_id))
        }
        DownloadArgs::ByQuery { yandex_query } => {
            match state.sync_runner.search(yandex_query, 1).await {
                Ok(results) => match results.first() {
                    Some(track) => {
                        let album_id = track.albums.first().map(|album| album.id).unwrap_or(0);
                        Ok((track.id, album_id))
                    }
                    None => Err(Response::err(
                        id,
                        ErrorPayload {
                            code: ErrorCode::NotFound,
                            message: format!("no Yandex search results for {yandex_query:?}"),
                            need: None,
                            free: None,
                        },
                    )),
                },
                Err(error) => Err(client_error_response(id, "download", error)),
            }
        }
    }
}

/// Maps a [`DownloadTrackError`] to the closed `error.code` set.
/// `Client(ClientError)` reuses [`client_error_response`] verbatim (the
/// same failure type `search.yandex` already maps); `MetadataNotFound` and
/// a catalogue `NotFound` both mean "no such track" (`not_found`);
/// everything else (a resolve-to-direct-url failure, a downloader I/O/
/// storage failure) is an internal problem the closed set has no
/// dedicated code for, so it falls to `daemon_busy` -- the same
/// "least-wrong existing code, honest message" policy this file already
/// uses throughout.
fn download_error_response(id: u64, error: DownloadTrackError) -> Response {
    match error {
        DownloadTrackError::Client(error) => client_error_response(id, "download", error),
        DownloadTrackError::MetadataNotFound(track_id) => {
            tracing::warn!(
                track_id,
                "download: yandex returned no metadata for this id"
            );
            Response::err(
                id,
                ErrorPayload {
                    code: ErrorCode::NotFound,
                    message: format!("no Yandex metadata for track {track_id}"),
                    need: None,
                    free: None,
                },
            )
        }
        DownloadTrackError::Tracks(TracksError::NotFound(track_id)) => Response::err(
            id,
            ErrorPayload {
                code: ErrorCode::NotFound,
                message: format!("track {track_id} not found"),
                need: None,
                free: None,
            },
        ),
        DownloadTrackError::Tracks(error) => {
            tracing::error!(%error, "download: catalogue error");
            Response::err(
                id,
                ErrorPayload {
                    code: ErrorCode::DaemonBusy,
                    message: format!("download: {error}"),
                    need: None,
                    free: None,
                },
            )
        }
        DownloadTrackError::Resolve(reason) => {
            tracing::error!(reason, "download: could not resolve a direct download url");
            Response::err(
                id,
                ErrorPayload {
                    code: ErrorCode::DaemonBusy,
                    message: format!("download: {reason}"),
                    need: None,
                    free: None,
                },
            )
        }
        DownloadTrackError::Downloader(error) => {
            tracing::error!(%error, "download: downloader failed");
            Response::err(
                id,
                ErrorPayload {
                    code: ErrorCode::DaemonBusy,
                    message: format!("download: {error}"),
                    need: None,
                    free: None,
                },
            )
        }
    }
}

/// Failure performing a `queue.*` command. `aurlune-core` has no queue
/// module yet (`catalogue::queue` is still an empty stub -- this file
/// talks to the `queue` table directly with its own SQL, the same way
/// `status_response` already does for `sync_runs`/`player_state`), so this
/// stays local rather than reusing a shared error type.
#[derive(Debug, Error)]
enum QueueError {
    #[error("catalogue storage error: {0}")]
    Storage(#[from] sqlx::Error),
    #[error("catalogue error: {0}")]
    Tracks(#[from] TracksError),
    #[error("track {0} not found in the catalogue")]
    TrackNotFound(i64),
    #[error(
        "track {0} has no downloaded file (data-model.md invariant: a track with file_path \
         NULL never enters the queue)"
    )]
    NoFile(i64),
    #[error("no queue entry at position {0}")]
    PositionNotFound(i64),
}

fn queue_error_response(id: u64, error: QueueError) -> Response {
    let code = match &error {
        QueueError::TrackNotFound(_) | QueueError::PositionNotFound(_) => ErrorCode::NotFound,
        QueueError::NoFile(_) => ErrorCode::NoFile,
        QueueError::Storage(_) | QueueError::Tracks(_) => ErrorCode::DaemonBusy,
    };
    if matches!(code, ErrorCode::DaemonBusy) {
        tracing::error!(%error, "queue command failed on an internal error");
    }
    Response::err(
        id,
        ErrorPayload {
            code,
            message: error.to_string(),
            need: None,
            free: None,
        },
    )
}

/// `queue.list`'s `{items: [{position, track}]}`.
async fn queue_list_response(id: u64, pool: &SqlitePool) -> Response {
    match queue_items(pool).await {
        Ok(items) => Response::ok(id, json!({ "items": items })),
        Err(error) => queue_error_response(id, error),
    }
}

/// One `{position, track}` per `queue` row, joined against `tracks` one row
/// at a time -- the same one-row-at-a-time approach `player.rs`'s
/// `select_next` uses against the same table, and for the same reason: the
/// queue is expected to stay short (a shuffle player, not a saved
/// playlist), so there is no need for a single join query here. A queued
/// `track_id` no longer in the catalogue is skipped rather than failing
/// the whole listing -- `queue.track_id REFERENCES tracks(id)` is a
/// declared, not enforced, foreign key unless the connection turns
/// `PRAGMA foreign_keys` on.
async fn queue_items(pool: &SqlitePool) -> Result<Vec<Value>, QueueError> {
    let rows = sqlx::query("SELECT position, track_id FROM queue ORDER BY position")
        .fetch_all(pool)
        .await?;

    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let position: i64 = row.try_get("position")?;
        let track_id: i64 = row.try_get("track_id")?;
        if let Some(track) = tracks::by_id(pool, track_id).await? {
            items.push(json!({ "position": position, "track": track_row_to_track(&track) }));
        }
    }
    Ok(items)
}

/// `queue.add {track_ids}`: validates every id up front (must exist, must
/// have a file -- data-model.md's "a track with `file_path` NULL never
/// enters the queue" invariant, enforced here since nothing else does) so
/// a bad id anywhere in the batch leaves the queue untouched, then appends
/// all of them in one transaction at dense, increasing positions.
async fn queue_add(pool: &SqlitePool, track_ids: &[i64], added_by: &str) -> Result<(), QueueError> {
    for &track_id in track_ids {
        let track = tracks::by_id(pool, track_id)
            .await?
            .ok_or(QueueError::TrackNotFound(track_id))?;
        if track.file_path.is_none() {
            return Err(QueueError::NoFile(track_id));
        }
    }

    let mut next_position: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(position), -1) + 1 FROM queue")
            .fetch_one(pool)
            .await?;
    let now = Utc::now().to_rfc3339();

    let mut tx = pool.begin().await?;
    for &track_id in track_ids {
        sqlx::query(
            "INSERT INTO queue (position, track_id, added_by, added_at) VALUES (?, ?, ?, ?)",
        )
        .bind(next_position)
        .bind(track_id)
        .bind(added_by)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        next_position += 1;
    }
    tx.commit().await?;
    Ok(())
}

/// `queue.remove {position}`: deletes that one row and closes the gap so
/// `position` stays dense (data-model.md), the same shape `player.rs`'s
/// private `pop_queue_head` uses for the head specifically -- this handles
/// any position, not just the head.
async fn queue_remove(pool: &SqlitePool, position: i64) -> Result<(), QueueError> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query("DELETE FROM queue WHERE position = ?")
        .bind(position)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        return Err(QueueError::PositionNotFound(position));
    }
    sqlx::query("UPDATE queue SET position = position - 1 WHERE position > ?")
        .bind(position)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn queue_clear(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM queue").execute(pool).await?;
    Ok(())
}

/// Maps a catalogue row to the control-protocol `track` DTO. Duplicated
/// from `player.rs`'s private `track_row_to_protocol` (same field-by-field
/// shape) rather than making that one `pub(crate)`: this task's file list
/// is `control.rs` only, and the two call sites want the conversion at
/// different points (a `TrackRow` this file already has to hand, versus
/// one `player.rs` builds mid-transition) -- worth the integrator's
/// attention as a candidate to consolidate, not worth widening `player.rs`'s
/// visibility from this task's file list to save one small function.
fn track_row_to_track(row: &TrackRow) -> Track {
    Track {
        id: row.id,
        album_id: row.album_id,
        title: row.title.clone(),
        artists: row.artists.clone(),
        album: row.album.clone(),
        genre: row.genre.clone(),
        year: row.year,
        duration_ms: row.duration_ms.unwrap_or(0),
        explicit: row.explicit,
        has_lyrics: row.has_lyrics,
        lang: row.effective_lang(),
        liked: row.liked,
        source: row.source,
        file_present: row.file_path.is_some(),
        cover_path: None,
    }
}

/// Raises `track`/`state`/`queue` on [`AppState::event_bus`] for a command
/// [`dispatch`] just answered successfully. Deliberately driven off the
/// *command that was dispatched*, not off a generic "did anything change"
/// diff: every command this build routes through `player`/the `queue`
/// table funnels through this one call site, so this is a complete list of
/// this build's own causes of change --with one known gap this task's file
/// list cannot close: a track change driven by mpv `eof` (auto-advance,
/// `player.rs`'s own background task) or by an mpris/media-key call
/// (`player.rs`'s `PlayerControl` impl, reached from `mpris.rs`, never from
/// here) updates `player_state` and pushes a desktop notification, but
/// raises no control-socket event, because neither path calls through this
/// function. Closing that gap needs `Player` itself to own a broadcast
/// channel (a `player.rs` change), which is out of scope for a task
/// restricted to `control.rs` -- named here for whichever task does that
/// next.
async fn publish_events_for(command: &Command, response: &Response, state: &Arc<AppState>) {
    let is_playback_command = matches!(
        command,
        Command::Play(_)
            | Command::Pause
            | Command::Toggle
            | Command::Stop
            | Command::Next
            | Command::Prev
            | Command::Seek(_)
            | Command::Volume(_)
            | Command::LikesPlay(_)
            | Command::WaveStart
    );
    let changes_track = matches!(
        command,
        Command::Play(_)
            | Command::Toggle
            | Command::Stop
            | Command::Next
            | Command::Prev
            | Command::LikesPlay(_)
            | Command::WaveStart
    );
    let changes_queue = matches!(
        command,
        Command::Play(_)
            | Command::LikesPlay(_)
            | Command::WaveStart
            | Command::Next
            | Command::Prev
            | Command::QueueAdd(_)
            | Command::QueueRemove(_)
            | Command::QueueClear
    );

    if is_playback_command && let Some(data) = &response.data {
        // `send` only fails when every receiver has been dropped, which
        // just means no subscriber currently cares -- not an error (same
        // reasoning as `sync_progress`'s own broadcast sends elsewhere in
        // this file).
        let _ = state.event_bus.send(Event {
            event: EventKind::State,
            data: data.clone(),
        });
        if changes_track {
            let track = data.get("track").cloned().unwrap_or(Value::Null);
            let _ = state.event_bus.send(Event {
                event: EventKind::Track,
                data: track,
            });
        }
    }

    if changes_queue && let Ok(items) = queue_items(&state.pool).await {
        let _ = state.event_bus.send(Event {
            event: EventKind::Queue,
            data: json!({ "items": items }),
        });
    }
}

/// Hands a subscribed connection over to pushing events until the client
/// disconnects (or, in this build, until every channel it asked for has
/// closed -- see [`recv_broadcast`]'s doc). `sync` and everything else
/// (`track`/`state`/`queue`) live on two different broadcast channels
/// ([`AppState::sync_runner`] vs [`AppState::event_bus`]), so this drives
/// both concurrently and forwards whichever fires, filtering the second by
/// `general_kinds` (a subscriber that asked only for `track` must not see
/// a `queue` push meant for someone else).
async fn stream_events(
    writer: &mut OwnedWriteHalf,
    reader: &mut BufReader<OwnedReadHalf>,
    mut sync_receiver: Option<broadcast::Receiver<SyncProgress>>,
    general: Option<(Vec<EventKind>, broadcast::Receiver<Event>)>,
) {
    let (general_kinds, mut general_receiver) = match general {
        Some((kinds, receiver)) => (kinds, Some(receiver)),
        None => (Vec::new(), None),
    };

    if sync_receiver.is_none() && general_receiver.is_none() {
        // No event kind this subscriber asked for has a live source (or it
        // asked for none at all); just wait for the client to hang up so
        // this task does not linger forever.
        let mut discard = String::new();
        let _ = reader.read_line(&mut discard).await;
        return;
    }

    // A subscribed client's own contract (`aurlune_core::client::Client::
    // subscribe`) is to never send another request and to drop its write
    // half right away, which half-closes this direction immediately --
    // watching the read half for EOF here would fire on every well-behaved
    // subscriber, not just a real disconnect. A failed write is the only
    // reliable disconnect signal for a connection that only ever pushes.
    loop {
        tokio::select! {
            progress = recv_broadcast(&mut sync_receiver), if sync_receiver.is_some() => {
                match progress {
                    Some(progress) => {
                        let event = Event {
                            event: EventKind::Sync,
                            data: sync_progress_to_json(&progress),
                        };
                        if !write_event(writer, &event).await {
                            return;
                        }
                    }
                    None => {
                        sync_receiver = None;
                        if general_receiver.is_none() {
                            return;
                        }
                    }
                }
            }
            event = recv_broadcast(&mut general_receiver), if general_receiver.is_some() => {
                match event {
                    Some(event) => {
                        if general_kinds.contains(&event.event) && !write_event(writer, &event).await {
                            return;
                        }
                    }
                    None => {
                        general_receiver = None;
                        if sync_receiver.is_none() {
                            return;
                        }
                    }
                }
            }
        }
    }
}

/// Drains one broadcast receiver, transparently retrying past a lagged
/// subscriber (a slow reader missed some events -- not an error worth
/// surfacing) and reporting a closed sender as `None` so the caller can
/// retire that branch. Generic over this file's two broadcast payloads
/// (`SyncProgress`, `Event`) so [`stream_events`]'s two `select!` branches
/// share one implementation instead of two near-identical copies.
async fn recv_broadcast<T: Clone>(receiver: &mut Option<broadcast::Receiver<T>>) -> Option<T> {
    let receiver = receiver.as_mut()?;
    loop {
        match receiver.recv().await {
            Ok(value) => return Some(value),
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return None,
        }
    }
}

fn sync_progress_to_json(progress: &SyncProgress) -> Value {
    match progress {
        SyncProgress::Started { trigger } => json!({
            "phase": "started",
            "trigger": trigger_label(*trigger),
        }),
        SyncProgress::Planned {
            to_fetch,
            to_mark_unliked,
        } => json!({
            "phase": "planned",
            "to_fetch": to_fetch,
            "to_mark_unliked": to_mark_unliked,
        }),
        SyncProgress::TrackDownloaded { track_id } => json!({
            "phase": "track_downloaded",
            "track_id": track_id,
        }),
        SyncProgress::TrackOverBudget { track_id } => json!({
            "phase": "track_over_budget",
            "track_id": track_id,
        }),
        SyncProgress::TrackFailed { track_id, reason } => json!({
            "phase": "track_failed",
            "track_id": track_id,
            "reason": reason,
        }),
        SyncProgress::Finished { outcome } => json!({
            "phase": "finished",
            "outcome": outcome_label(*outcome),
        }),
    }
}

fn trigger_label(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Nightly => "nightly",
        Trigger::Manual => "manual",
        Trigger::Mcp => "mcp",
    }
}

fn outcome_label(outcome: SyncOutcome) -> &'static str {
    match outcome {
        SyncOutcome::Ok => "ok",
        SyncOutcome::Partial => "partial",
        SyncOutcome::Failed => "failed",
        SyncOutcome::SkippedOffline => "skipped-offline",
        SyncOutcome::OverBudget => "over-budget",
    }
}
