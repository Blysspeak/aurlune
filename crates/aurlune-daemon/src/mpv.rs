//! JSON IPC client for mpv (research.md R2): spawns mpv in idle/no-video
//! mode with `--input-ipc-server=<mpv.sock path>` and speaks its
//! newline-delimited JSON protocol -- one `{"command": [...], "request_id":
//! n}` line per request, mpv answering `{"request_id": n, "error": "...",
//! "data": ...}` on its own line, plus unsolicited `{"event": "..."}`
//! lines for property changes and `end-file`.
//!
//! Scope: this module is a transport, not a policy. It exposes the mpv
//! verbs the control layer needs (`loadfile`, `set_property`, `seek`,
//! `observe_property`) and turns mpv's wire events into [`MpvEvent`]; it
//! does not decide *which* properties to watch or *when* to load a file --
//! that is `player.rs`'s job (T024). Rejected alternative: having this
//! module remember the caller's last `observe_property`/`loadfile` calls
//! and replay them itself after a respawn. Kept out on purpose: "what to
//! resume" (current queue position, not just a raw property list) is
//! state this module has no business holding, so it only emits
//! [`MpvEvent::Reconnected`] and leaves replay to whoever does hold that
//! state.
//!
//! mpv is the *server* side of the IPC socket (`--input-ipc-server` makes
//! mpv bind and listen); this module only ever connects to it, never
//! binds or unlinks the socket path itself -- unlike `control.rs`'s
//! `bind_socket`, which owns `control.sock` outright. [`spawn_and_connect`]
//! does `create_dir_all` the socket's *parent directory* before spawning
//! mpv (a clean `XDG_RUNTIME_DIR` has no `aurlune/` subdirectory the very
//! first time a daemon runs there), but that is the extent of this
//! module's involvement with the path on disk -- mpv still binds the
//! socket file itself, this module only guarantees the directory it will
//! bind into already exists.
//!
//! Process supervision: [`Mpv::spawn`] starts a background task that
//! spawns mpv, connects, and runs the request/event loop; if that session
//! ever ends (mpv exited, crashed, or the socket otherwise dropped) the
//! same task respawns mpv and reconnects rather than giving up, emitting
//! [`MpvEvent::Reconnected`] once the new session is up. The mpv binary is
//! resolved through [`MPV_BIN_ENV`] when set -- tests point it at a
//! harmless stub so `cargo test` never launches the real player, since the
//! fake IPC server they bind stands in for mpv itself regardless of what
//! that stub process does.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::sleep;

/// Overrides the mpv binary [`Mpv::spawn`] launches; unset means the bare
/// `mpv` resolved through `PATH`.
pub const MPV_BIN_ENV: &str = "AURLUNE_MPV_BIN";
const DEFAULT_MPV_BIN: &str = "mpv";

/// How long [`Mpv`] keeps retrying the IPC connect after a spawn before
/// giving up on that generation and looping back to respawn.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// Pause between a lost session and the next respawn attempt, so an mpv
/// that dies instantly on start does not spin the supervisor loop hot.
const RESPAWN_BACKOFF: Duration = Duration::from_millis(200);
/// How long a single request waits for mpv's response line before
/// [`MpvError::Timeout`].
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Failure talking to mpv over its IPC socket.
#[derive(Debug, thiserror::Error)]
pub enum MpvError {
    #[error("failed to create mpv socket directory {path}: {source}")]
    CreateSocketDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to spawn mpv binary {bin}: {source}")]
    Spawn {
        bin: String,
        #[source]
        source: std::io::Error,
    },
    #[error("mpv never accepted a connection on {path} within {timeout_ms} ms")]
    ConnectTimeout { path: PathBuf, timeout_ms: u128 },
    #[error("failed to encode an mpv IPC command: {0}")]
    Encode(#[source] serde_json::Error),
    #[error("the mpv IPC session ended before this request got a response")]
    Disconnected,
    #[error("mpv did not answer within {}s", REQUEST_TIMEOUT.as_secs())]
    Timeout,
    #[error("mpv rejected the request: {0}")]
    Mpv(String),
}

/// `loadfile`'s replace/append mode -- mpv's own closed three-value enum.
/// Research.md R2's gapless scheme loads the next track `AppendPlay` one
/// track ahead of `end-file`, never a bare `Append`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadMode {
    Replace,
    Append,
    AppendPlay,
}

impl LoadMode {
    fn as_str(self) -> &'static str {
        match self {
            LoadMode::Replace => "replace",
            LoadMode::Append => "append",
            LoadMode::AppendPlay => "append-play",
        }
    }
}

/// `end-file`'s `reason` field. mpv's IPC protocol documents exactly these
/// plus an open-ended future set, hence `Unknown`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndFileReason {
    Eof,
    Stop,
    Quit,
    Redirect,
    Error(String),
    Unknown(String),
}

impl EndFileReason {
    /// Reads `reason` (and, for `error`, `file_error`) off an `end-file`
    /// event object.
    fn from_event(event: &Value) -> Self {
        match event.get("reason").and_then(Value::as_str) {
            Some("eof") => EndFileReason::Eof,
            Some("stop") => EndFileReason::Stop,
            Some("quit") => EndFileReason::Quit,
            Some("redirect") => EndFileReason::Redirect,
            Some("error") => EndFileReason::Error(
                event
                    .get("file_error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown mpv error")
                    .to_string(),
            ),
            Some(other) => EndFileReason::Unknown(other.to_string()),
            None => EndFileReason::Unknown(String::new()),
        }
    }
}

/// What this module surfaces to callers: property changes it was asked to
/// observe, `end-file` notices, and a marker that a fresh mpv session just
/// replaced a dead one (see the module doc's "transport, not policy" note).
#[derive(Debug, Clone)]
pub enum MpvEvent {
    PropertyChange { name: String, data: Value },
    EndFile { reason: EndFileReason },
    Reconnected,
}

/// One in-flight request: the wire command and where its result goes.
struct Outgoing {
    command: Vec<Value>,
    reply: oneshot::Sender<Result<Value, MpvError>>,
}

/// A handle to a supervised mpv session. Cheap to clone -- every clone
/// shares the same outgoing-command queue and event bus, so `player.rs`
/// can hand one copy to its state machine and another to whatever streams
/// events, without either side needing a lock.
#[derive(Clone)]
pub struct Mpv {
    commands: mpsc::Sender<Outgoing>,
    events: broadcast::Sender<MpvEvent>,
    /// Whether the supervised IPC session is currently connected -- set by
    /// [`supervisor`], read by [`Self::is_connected`] (`control.rs`'s
    /// `status` response).
    connected: Arc<AtomicBool>,
}

impl Mpv {
    /// Starts the background supervisor (spawn mpv, connect, serve
    /// requests, respawn on disconnect, forever) and returns immediately;
    /// the first real command blocks until the initial connection is up.
    pub fn spawn(socket_path: PathBuf) -> Self {
        let (commands_tx, commands_rx) = mpsc::channel(32);
        let (events_tx, _first_receiver) = broadcast::channel(64);
        let supervised_events = events_tx.clone();
        let connected = Arc::new(AtomicBool::new(false));
        let supervised_connected = Arc::clone(&connected);
        tokio::spawn(supervisor(
            socket_path,
            commands_rx,
            supervised_events,
            supervised_connected,
        ));
        Mpv {
            commands: commands_tx,
            events: events_tx,
            connected,
        }
    }

    /// Subscribes to this session's event stream. Only events sent after
    /// this call are visible (`tokio::sync::broadcast` semantics) --
    /// callers that must not miss a `Reconnected` should subscribe before
    /// issuing their first command.
    pub fn subscribe(&self) -> broadcast::Receiver<MpvEvent> {
        self.events.subscribe()
    }

    /// Whether the supervised IPC session is currently connected -- `true`
    /// from just after a successful [`spawn_and_connect`] until
    /// `run_session` returns (mpv exited, the socket dropped, or every
    /// [`Mpv`] handle was dropped), `false` otherwise, including the whole
    /// window between a lost session and the next respawn.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    pub async fn loadfile(&self, path: &str, mode: LoadMode) -> Result<Value, MpvError> {
        self.call(vec![json!("loadfile"), json!(path), json!(mode.as_str())])
            .await
    }

    /// `set_property <name> <value>` -- the generic mpv verb; `set_pause`
    /// below is the one instance the control protocol needs today
    /// (contracts/control-protocol.md's `pause`/`toggle`), `volume` (T025)
    /// is the same verb with a different name/value and needs no new
    /// method here.
    pub async fn set_property(&self, name: &str, value: Value) -> Result<Value, MpvError> {
        self.call(vec![json!("set_property"), json!(name), value])
            .await
    }

    pub async fn set_pause(&self, paused: bool) -> Result<Value, MpvError> {
        self.set_property("pause", json!(paused)).await
    }

    /// `seek <target> <flags>`; `flags` is passed through verbatim (mpv
    /// accepts combinations like `"absolute+exact"`), not re-typed here.
    pub async fn seek(&self, target_seconds: f64, flags: &str) -> Result<Value, MpvError> {
        self.call(vec![json!("seek"), json!(target_seconds), json!(flags)])
            .await
    }

    /// `observe_property <id> <name>`; `id` is echoed back on every
    /// `property-change` event for this observation, chosen by the caller
    /// (research.md R2 names `time-pos`, `duration`, `eof-reached`).
    pub async fn observe_property(&self, id: i64, name: &str) -> Result<Value, MpvError> {
        self.call(vec![json!("observe_property"), json!(id), json!(name)])
            .await
    }

    async fn call(&self, command: Vec<Value>) -> Result<Value, MpvError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(Outgoing {
                command,
                reply: reply_tx,
            })
            .await
            .map_err(|_send_error| MpvError::Disconnected)?;

        match tokio::time::timeout(REQUEST_TIMEOUT, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_canceled)) => Err(MpvError::Disconnected),
            Err(_elapsed) => Err(MpvError::Timeout),
        }
    }
}

/// Resolves the mpv binary: [`MPV_BIN_ENV`] if set and non-empty, else the
/// bare name (mirrors `client.rs`'s `daemon_binary` resolution).
fn mpv_binary() -> PathBuf {
    match std::env::var_os(MPV_BIN_ENV) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(DEFAULT_MPV_BIN),
    }
}

/// Runs forever: spawn mpv, connect, serve the session until it ends,
/// respawn. Returns only once every [`Mpv`] handle (and therefore the
/// command channel) has been dropped -- there is no one left to serve.
async fn supervisor(
    socket_path: PathBuf,
    mut commands: mpsc::Receiver<Outgoing>,
    events: broadcast::Sender<MpvEvent>,
    connected: Arc<AtomicBool>,
) {
    let mut next_request_id: i64 = 1;
    let mut is_reconnect = false;

    loop {
        let stream = match spawn_and_connect(&socket_path).await {
            Ok(stream) => stream,
            Err(error) => {
                connected.store(false, Ordering::Relaxed);
                tracing::warn!(%error, "mpv spawn/connect failed, retrying");
                sleep(RESPAWN_BACKOFF).await;
                continue;
            }
        };
        connected.store(true, Ordering::Relaxed);

        if is_reconnect {
            // `send` only fails when every receiver has been dropped,
            // which just means no one currently cares -- not an error.
            let _ = events.send(MpvEvent::Reconnected);
        }
        is_reconnect = true;

        let session_end = run_session(stream, &mut commands, &events, &mut next_request_id).await;
        connected.store(false, Ordering::Relaxed);
        match session_end {
            SessionEnd::ChannelClosed => return,
            SessionEnd::Disconnected => {
                tracing::warn!("mpv IPC session ended, respawning");
                sleep(RESPAWN_BACKOFF).await;
            }
        }
    }
}

/// Ensures `socket_path`'s parent directory exists (a clean
/// `XDG_RUNTIME_DIR` has no `aurlune/` subdirectory the first time any
/// generation of mpv runs there), then spawns mpv with research.md R2's
/// flags and retries connecting to its IPC socket until it succeeds or
/// [`CONNECT_TIMEOUT`] elapses. mpv binds that socket itself (it is the
/// IPC server); this function only ever connects, never binds or removes
/// anything at `socket_path` -- only the directory it lives in.
async fn spawn_and_connect(socket_path: &Path) -> Result<UnixStream, MpvError> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| MpvError::CreateSocketDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let bin = mpv_binary();
    let child = Command::new(&bin)
        // Skip the user's mpv.conf and any auto-loaded scripts (e.g.
        // mpv-mpris's mpris.so under /etc/mpv/scripts): this daemon passes
        // every option it needs explicitly below, and inheriting a
        // film-oriented config plus its scripts is what registers a second,
        // half-functional MPRIS service on the session bus and steals the
        // media keys from aurluned's own org.mpris.MediaPlayer2.aurlune.
        .arg("--no-config")
        .arg("--idle=yes")
        .arg("--no-video")
        .arg("--no-terminal")
        .arg("--audio-display=no")
        .arg("--gapless-audio=yes")
        .arg(format!("--input-ipc-server={}", socket_path.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|source| MpvError::Spawn {
            bin: bin.display().to_string(),
            source,
        })?;

    // `aurluned` outlives every mpv generation it spawns (unlike
    // `client.rs`'s detached `aurluned` autostart, which exits with its
    // caller): reap each child in the background so a long-running daemon
    // never accumulates zombies across respawns.
    tokio::spawn(async move {
        let mut child = child;
        let _ = child.wait().await;
    });

    connect_retrying(socket_path).await
}

async fn connect_retrying(socket_path: &Path) -> Result<UnixStream, MpvError> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match UnixStream::connect(socket_path).await {
            Ok(stream) => return Ok(stream),
            Err(_error) if Instant::now() < deadline => {
                sleep(CONNECT_RETRY_INTERVAL).await;
            }
            Err(_error) => {
                return Err(MpvError::ConnectTimeout {
                    path: socket_path.to_path_buf(),
                    timeout_ms: CONNECT_TIMEOUT.as_millis(),
                });
            }
        }
    }
}

enum SessionEnd {
    /// mpv exited or the socket otherwise dropped -- respawn.
    Disconnected,
    /// Every [`Mpv`] handle was dropped -- stop supervising.
    ChannelClosed,
}

/// Serves one mpv session: writes outgoing commands with a fresh
/// `request_id` each, matches responses back to their waiting caller, and
/// turns unsolicited lines into [`MpvEvent`]s.
async fn run_session(
    stream: UnixStream,
    commands: &mut mpsc::Receiver<Outgoing>,
    events: &broadcast::Sender<MpvEvent>,
    next_request_id: &mut i64,
) -> SessionEnd {
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    let mut pending: HashMap<i64, oneshot::Sender<Result<Value, MpvError>>> = HashMap::new();

    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(raw)) => handle_line(&raw, &mut pending, events),
                    Ok(None) => {
                        fail_pending(pending);
                        return SessionEnd::Disconnected;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "mpv IPC read failed");
                        fail_pending(pending);
                        return SessionEnd::Disconnected;
                    }
                }
            }
            outgoing = commands.recv() => {
                let Some(outgoing) = outgoing else {
                    fail_pending(pending);
                    return SessionEnd::ChannelClosed;
                };
                let request_id = *next_request_id;
                *next_request_id += 1;

                let payload = json!({ "command": outgoing.command, "request_id": request_id });
                let encoded = match serde_json::to_string(&payload) {
                    Ok(encoded) => encoded,
                    Err(error) => {
                        let _ = outgoing.reply.send(Err(MpvError::Encode(error)));
                        continue;
                    }
                };

                if let Err(error) = write_half.write_all(format!("{encoded}\n").as_bytes()).await {
                    tracing::warn!(%error, "mpv IPC write failed");
                    let _ = outgoing.reply.send(Err(MpvError::Disconnected));
                    fail_pending(pending);
                    return SessionEnd::Disconnected;
                }
                pending.insert(request_id, outgoing.reply);
            }
        }
    }
}

/// One incoming line: either a response to a pending request (matched by
/// `request_id`) or an unsolicited event.
fn handle_line(
    raw: &str,
    pending: &mut HashMap<i64, oneshot::Sender<Result<Value, MpvError>>>,
    events: &broadcast::Sender<MpvEvent>,
) {
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            tracing::warn!(%error, line = raw, "malformed mpv IPC line");
            return;
        }
    };

    if let Some(request_id) = parsed.get("request_id").and_then(Value::as_i64) {
        if let Some(reply) = pending.remove(&request_id) {
            let result = match parsed.get("error").and_then(Value::as_str) {
                Some("success") => Ok(parsed.get("data").cloned().unwrap_or(Value::Null)),
                Some(other) => Err(MpvError::Mpv(other.to_string())),
                None => Err(MpvError::Mpv(
                    "mpv response carried no error field".to_string(),
                )),
            };
            let _ = reply.send(result);
        }
        return;
    }

    match parsed.get("event").and_then(Value::as_str) {
        Some("end-file") => {
            let _ = events.send(MpvEvent::EndFile {
                reason: EndFileReason::from_event(&parsed),
            });
        }
        Some("property-change") => {
            if let Some(name) = parsed.get("name").and_then(Value::as_str) {
                let _ = events.send(MpvEvent::PropertyChange {
                    name: name.to_string(),
                    data: parsed.get("data").cloned().unwrap_or(Value::Null),
                });
            }
        }
        // idle/shutdown/log-message/... -- not needed by this task.
        _ => {}
    }
}

/// Fails every request still waiting on a response when a session ends,
/// so no caller hangs until [`REQUEST_TIMEOUT`] just because mpv died.
fn fail_pending(pending: HashMap<i64, oneshot::Sender<Result<Value, MpvError>>>) {
    for (_id, reply) in pending {
        let _ = reply.send(Err(MpvError::Disconnected));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Both cases live in one test, run sequentially: cargo test runs the
    // tests of a binary on separate threads of the same process, and
    // `AURLUNE_MPV_BIN` is process-wide state, so a default-case test and
    // an override-case test racing on two threads can observe each
    // other's `set_var`/`remove_var` mid-assertion (flaky failure fixed
    // during phase-6 integration, T033-T036 verify-run).
    #[test]
    fn mpv_binary_defaults_then_honours_env_override() {
        // Safety: this test only reads/writes `AURLUNE_MPV_BIN`, which no
        // other test in this crate touches (the fake_mpv integration test
        // runs in its own process), so no cross-test race is possible.
        unsafe { std::env::remove_var(MPV_BIN_ENV) };
        assert_eq!(mpv_binary(), PathBuf::from(DEFAULT_MPV_BIN));

        unsafe { std::env::set_var(MPV_BIN_ENV, "/opt/mpv/bin/mpv") };
        assert_eq!(mpv_binary(), PathBuf::from("/opt/mpv/bin/mpv"));
        unsafe { std::env::remove_var(MPV_BIN_ENV) };
    }

    #[test]
    fn load_mode_maps_to_mpv_wire_strings() {
        assert_eq!(LoadMode::Replace.as_str(), "replace");
        assert_eq!(LoadMode::Append.as_str(), "append");
        assert_eq!(LoadMode::AppendPlay.as_str(), "append-play");
    }

    #[test]
    fn end_file_reason_parses_known_and_unknown_reasons() {
        assert_eq!(
            EndFileReason::from_event(&json!({"reason": "eof"})),
            EndFileReason::Eof
        );
        assert_eq!(
            EndFileReason::from_event(&json!({"reason": "stop"})),
            EndFileReason::Stop
        );
        assert_eq!(
            EndFileReason::from_event(&json!({"reason": "error", "file_error": "boom"})),
            EndFileReason::Error("boom".to_string())
        );
        assert_eq!(
            EndFileReason::from_event(&json!({"reason": "future-thing"})),
            EndFileReason::Unknown("future-thing".to_string())
        );
    }
}
