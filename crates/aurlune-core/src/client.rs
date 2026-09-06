//! Shared control-socket client module (feature "client"), reused by `lune` and `aurlune-mcp`.
//!
//! Transport per contracts/control-protocol.md: a Unix stream socket at
//! `$XDG_RUNTIME_DIR/aurlune/control.sock`, one JSON object per line. This
//! module owns the wire framing ([`Client::request`]), the `subscribe`
//! event stream ([`Client::subscribe`]) and the autostart contract
//! ([`connect`]): if the socket is not there, spawn `aurluned` detached and
//! retry the connect every 200 ms for up to 3 s before giving up with
//! [`ClientError::DaemonUnavailable`].

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use futures::Stream;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::Instant;

pub use crate::protocol::ClientKind;
use crate::protocol::{Command, Event, EventKind, Request, Response, SubscribeArgs};

/// Everything that can go wrong talking to `aurluned` over the control
/// socket.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The socket read/write itself failed.
    #[error("io error talking to the control socket: {0}")]
    Io(#[from] std::io::Error),
    /// A line on the socket was not valid JSON, or not the expected shape.
    #[error("malformed line on the control socket: {0}")]
    Json(#[from] serde_json::Error),
    /// The peer closed the connection before a full line arrived.
    #[error("control socket closed before a response arrived")]
    ConnectionClosed,
    /// The daemon answered a different request than the one just sent;
    /// callers must serialise requests on a `Client` (no pipelining).
    #[error("response id {got} did not match request id {expected}")]
    IdMismatch { expected: u64, got: u64 },
    /// Autostart contract: no live socket, and either autostart was
    /// disabled or the 3 s retry window elapsed with no live socket.
    #[error("could not reach aurluned (autostart {autostart})")]
    DaemonUnavailable { autostart: bool },
}

/// Autostart behaviour for [`connect`].
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// When `false`, a failed first connect returns
    /// [`ClientError::DaemonUnavailable`] immediately instead of spawning
    /// `aurluned` and retrying.
    pub autostart: bool,
    /// Delay between retry attempts once `aurluned` has been spawned.
    pub retry_interval: Duration,
    /// Total time budget for the retry loop, per contract "3 s".
    pub retry_timeout: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        ConnectOptions {
            autostart: true,
            retry_interval: Duration::from_millis(200),
            retry_timeout: Duration::from_secs(3),
        }
    }
}

/// A stream of [`Event`]s pushed by the daemon after `subscribe`; ends on
/// EOF, or after yielding one [`ClientError`] on a read/decode failure.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<Event, ClientError>> + Send>>;

/// One connection to `aurluned`'s control socket.
pub struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Client {
    fn from_stream(stream: UnixStream) -> Self {
        let (read_half, write_half) = stream.into_split();
        Client {
            reader: BufReader::new(read_half),
            writer: write_half,
            next_id: 1,
        }
    }

    /// Sends one [`Command`] as a [`Request`] and waits for its matching
    /// [`Response`]. Requests are not pipelined: call this to completion
    /// before sending the next one.
    pub async fn request(
        &mut self,
        command: Command,
        client: ClientKind,
    ) -> Result<Response, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request {
            id,
            command,
            client,
        };
        self.write_line(&request).await?;

        let response: Response = self.read_line().await?;
        if response.id != id {
            return Err(ClientError::IdMismatch {
                expected: id,
                got: response.id,
            });
        }
        Ok(response)
    }

    /// Sends `subscribe` and, once acknowledged, hands back both that
    /// acknowledgement and an [`EventStream`] over the rest of this
    /// connection. Consumes the client: per the contract a subscribed
    /// connection carries only events from here on, no further requests.
    pub async fn subscribe(
        mut self,
        events: Vec<EventKind>,
        client: ClientKind,
    ) -> Result<(Response, EventStream), ClientError> {
        let ack = self
            .request(Command::Subscribe(SubscribeArgs { events }), client)
            .await?;
        let stream = futures::stream::unfold(Some(self.reader), |state| async move {
            let mut reader = state?;
            let mut raw = String::new();
            match reader.read_line(&mut raw).await {
                Ok(0) => None,
                Ok(_) => {
                    let parsed =
                        serde_json::from_str::<Event>(raw.trim_end()).map_err(ClientError::from);
                    Some((parsed, Some(reader)))
                }
                Err(error) => Some((Err(ClientError::from(error)), None)),
            }
        });
        Ok((ack, Box::pin(stream)))
    }

    async fn write_line(&mut self, request: &Request) -> Result<(), ClientError> {
        let mut line = serde_json::to_string(request)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }

    async fn read_line(&mut self) -> Result<Response, ClientError> {
        let mut raw = String::new();
        let n = self.reader.read_line(&mut raw).await?;
        if n == 0 {
            return Err(ClientError::ConnectionClosed);
        }
        Ok(serde_json::from_str(raw.trim_end())?)
    }
}

/// Connects to the control socket at `socket_path`, applying the autostart
/// contract from contracts/control-protocol.md: if the first connect fails
/// and `options.autostart` is set, spawn `aurluned` (path from
/// `AURLUNE_DAEMON_BIN`, else `aurluned` on `PATH`) detached, then retry
/// the connect every `retry_interval` until `retry_timeout` elapses.
pub async fn connect(
    socket_path: impl AsRef<Path>,
    options: &ConnectOptions,
) -> Result<Client, ClientError> {
    let path = socket_path.as_ref();
    if let Ok(stream) = UnixStream::connect(path).await {
        return Ok(Client::from_stream(stream));
    }
    if !options.autostart {
        return Err(ClientError::DaemonUnavailable { autostart: false });
    }

    spawn_daemon();
    let deadline = Instant::now() + options.retry_timeout;
    loop {
        tokio::time::sleep(options.retry_interval).await;
        if let Ok(stream) = UnixStream::connect(path).await {
            return Ok(Client::from_stream(stream));
        }
        if Instant::now() >= deadline {
            return Err(ClientError::DaemonUnavailable { autostart: true });
        }
    }
}

/// Resolves the `aurluned` binary to spawn: `AURLUNE_DAEMON_BIN` if set and
/// non-empty, else the bare name resolved through `PATH`.
fn daemon_binary() -> PathBuf {
    match std::env::var_os("AURLUNE_DAEMON_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from("aurluned"),
    }
}

/// Best-effort, detached spawn of `aurluned`. A failure to spawn (binary
/// missing, exec error) is logged, not propagated: the caller's retry loop
/// still owns the final `daemon_unavailable` verdict.
fn spawn_daemon() {
    let bin = daemon_binary();
    let mut command = tokio::process::Command::new(&bin);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    match command.spawn() {
        // Default `kill_on_drop` is `false`: dropping this handle does not
        // stop the process, which is the point of "detached".
        Ok(child) => drop(child),
        Err(error) => {
            tracing::warn!(
                %error,
                daemon_bin = %bin.display(),
                "autostart: failed to spawn aurluned"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialises tests in this module that read/write `AURLUNE_DAEMON_BIN`
    /// (a process-wide env var), mirroring the guard pattern in
    /// `config.rs` since `cargo test` runs unit tests on multiple threads.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn daemon_binary_defaults_to_bare_name() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let saved = std::env::var_os("AURLUNE_DAEMON_BIN");
        // Safety: `_guard` holds `ENV_LOCK` for this whole scope.
        unsafe { std::env::remove_var("AURLUNE_DAEMON_BIN") };

        assert_eq!(daemon_binary(), PathBuf::from("aurluned"));

        match saved {
            Some(value) => unsafe { std::env::set_var("AURLUNE_DAEMON_BIN", value) },
            None => unsafe { std::env::remove_var("AURLUNE_DAEMON_BIN") },
        }
    }

    #[test]
    fn daemon_binary_honours_env_override() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let saved = std::env::var_os("AURLUNE_DAEMON_BIN");
        // Safety: `_guard` holds `ENV_LOCK` for this whole scope.
        unsafe { std::env::set_var("AURLUNE_DAEMON_BIN", "/opt/aurlune/bin/aurluned") };

        assert_eq!(daemon_binary(), PathBuf::from("/opt/aurlune/bin/aurluned"));

        match saved {
            Some(value) => unsafe { std::env::set_var("AURLUNE_DAEMON_BIN", value) },
            None => unsafe { std::env::remove_var("AURLUNE_DAEMON_BIN") },
        }
    }

    #[test]
    fn connect_options_default_matches_contract() {
        let options = ConnectOptions::default();
        assert!(options.autostart);
        assert_eq!(options.retry_interval, Duration::from_millis(200));
        assert_eq!(options.retry_timeout, Duration::from_secs(3));
    }
}
