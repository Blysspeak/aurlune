//! Control socket: single-instance lock, `control.sock` bind, the
//! newline-delimited JSON request loop and dispatch to `aurlune-core`
//! (contracts/control-protocol.md).
//!
//! T020 scope only: `ping`, `status`, `sync.run`, `sync.status` and
//! `subscribe` (events limited to `sync`, the only progress source that
//! exists before mpv/player land in T023-T025). Every other `Command`
//! variant is wire-valid (protocol.rs already parses it) but this build
//! cannot service it yet, so dispatch answers those with a single, honest
//! placeholder error rather than refusing to compile or panicking on an
//! unmatched arm -- see [`dispatch`]'s doc.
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
use std::time::Instant;

use rustix::fs::FlockOperation;
use rustix::io::Errno;
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast;

use aurlune_core::protocol::{
    ClientKind, Command, ErrorCode, ErrorPayload, Event, EventKind, Request, Response,
};
use aurlune_core::sync::runner::{SyncOutcome, SyncProgress, SyncRunner, Trigger};

/// Everything [`serve`] needs to start the daemon: the two runtime paths
/// it owns exclusively, an already-open catalogue pool and an already-built
/// [`SyncRunner`] (production wires the real Yandex API; tests point it at
/// a local `wiremock` server -- see `tests/control_flow.rs`).
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub lock_path: PathBuf,
    pub pool: SqlitePool,
    pub sync_runner: Arc<SyncRunner>,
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
/// task.
struct AppState {
    pool: SqlitePool,
    sync_runner: Arc<SyncRunner>,
    started_at: Instant,
}

/// Acquires the daemon lock, binds the control socket, then accepts
/// connections forever, one `tokio::spawn`ed task each. Returns only on a
/// startup failure or an unrecoverable `accept` error; a clean shutdown is
/// out of scope for this skeleton (systemd's `Restart=on-failure` plus
/// SIGTERM/process exit is enough for T020 -- see `contrib/aurluned.service`).
pub async fn serve(config: DaemonConfig) -> Result<(), DaemonError> {
    let _lock = acquire_lock(&config.lock_path)?;
    let listener = bind_socket(&config.socket_path)?;

    let state = Arc::new(AppState {
        pool: config.pool,
        sync_runner: config.sync_runner,
        started_at: Instant::now(),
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
            // Subscribe to the broadcast channel before acking, so no event
            // sent between "client received the ack" and "server started
            // listening" can be missed.
            let sync_receiver = args
                .events
                .contains(&EventKind::Sync)
                .then(|| state.sync_runner.subscribe());

            let ack = Response::ok(request.id, json!({}));
            if !write_response(&mut writer, &ack).await {
                return;
            }
            stream_events(&mut writer, &mut reader, sync_receiver).await;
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
/// through to the placeholder below.
async fn dispatch(request: &Request, state: &Arc<AppState>) -> Response {
    match &request.command {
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
        _ => not_implemented_response(request.id),
    }
}

/// Every `Command` this build has not wired yet (play/pause/.../facets/...
/// -- Phase 4 onward per tasks.md). The closed `ErrorCode` set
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
/// `mpv` is unconditionally `false` -- T020 has no mpv at all yet (T023).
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
            "mpv": false,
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

/// Hands a subscribed connection over to pushing events until the client
/// disconnects. Only `sync` has a live source in this build (mpv/player
/// land in T023-T025); a subscription that did not ask for `sync` (or
/// asked only for `track`/`state`/`queue`) just watches for disconnect so
/// its task does not leak.
async fn stream_events(
    writer: &mut OwnedWriteHalf,
    reader: &mut BufReader<OwnedReadHalf>,
    sync_receiver: Option<broadcast::Receiver<SyncProgress>>,
) {
    let Some(mut receiver) = sync_receiver else {
        // No live source for this build's other event kinds (track/state/
        // queue -- mpv/player land in T023-T025); just wait for the client
        // to hang up so this task does not linger forever.
        let mut discard = String::new();
        let _ = reader.read_line(&mut discard).await;
        return;
    };

    // A subscribed client's own contract (`aurlune_core::client::Client::
    // subscribe`) is to never send another request and to drop its write
    // half right away, which half-closes this direction immediately --
    // watching the read half for EOF here would fire on every well-behaved
    // subscriber, not just a real disconnect. A failed write is the only
    // reliable disconnect signal for a connection that only ever pushes.
    loop {
        match receiver.recv().await {
            Ok(progress) => {
                let event = Event {
                    event: EventKind::Sync,
                    data: sync_progress_to_json(&progress),
                };
                if !write_event(writer, &event).await {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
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
