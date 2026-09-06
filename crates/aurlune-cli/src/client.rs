//! Thin CLI wrapper over `aurlune_core::client`.
//!
//! Owns two concerns specific to `lune` rather than to the wire protocol
//! itself: resolving the control-socket path (an explicit `--socket`
//! override, else the XDG default from `aurlune_core::config`) and mapping
//! a failed connect or a failed [`Response`] onto the exit codes
//! contracts/cli.md names (`5` over budget, `6` token, `7` daemon
//! unavailable, `1` anything else this contract does not name).

use std::path::PathBuf;
use std::process::ExitCode;

pub use aurlune_core::client::{Client, ClientKind};
use aurlune_core::client::{ClientError, ConnectOptions, connect};
use aurlune_core::protocol::{ErrorCode, ErrorPayload};

/// contracts/cli.md: "5 budget".
pub const EXIT_BUDGET: u8 = 5;
/// contracts/cli.md: "6 token".
pub const EXIT_TOKEN: u8 = 6;
/// contracts/cli.md: "7 daemon unavailable".
pub const EXIT_DAEMON_UNAVAILABLE: u8 = 7;
/// contracts/cli.md: "1 generic" -- every failure this contract does not
/// name a dedicated code for.
pub const EXIT_GENERIC: u8 = 1;

/// Resolves the control-socket path: the `--socket` override if the user
/// gave one, else `aurlune_core::config::control_socket_path()`.
pub fn resolve_socket(socket_override: Option<PathBuf>) -> Result<PathBuf, ExitCode> {
    match socket_override {
        Some(path) => Ok(path),
        None => aurlune_core::config::control_socket_path().map_err(|error| {
            eprintln!("error: {error}");
            ExitCode::from(EXIT_GENERIC)
        }),
    }
}

/// Connects to `aurluned` at `socket_path` under the default autostart
/// contract (spawn + retry 200 ms up to 3 s, contracts/control-protocol.md).
/// `lune` itself does not resolve the daemon binary -- [`ConnectOptions::default`]
/// leaves `autostart: true` and `aurlune_core::client::connect` does the
/// spawning, picking the binary from `AURLUNE_DAEMON_BIN` if set (else the
/// bare `aurluned` on `PATH`); this is also the hook `tests/cli_daemon_autostart.rs`
/// and `tests/cli_sync.rs` use to swap in a stub or a deliberately-missing
/// path without touching the real daemon.
/// On [`ClientError::DaemonUnavailable`] prints one line to stderr and
/// returns exit code `7`; any other connect failure (a raw I/O error) is
/// reported too, under the generic exit code, since it is not one of this
/// contract's named cases.
pub async fn connect_or_report(socket_path: &PathBuf) -> Result<Client, ExitCode> {
    match connect(socket_path, &ConnectOptions::default()).await {
        Ok(client) => Ok(client),
        Err(ClientError::DaemonUnavailable { .. }) => {
            eprintln!(
                "error: aurluned is not reachable at {}",
                socket_path.display()
            );
            Err(ExitCode::from(EXIT_DAEMON_UNAVAILABLE))
        }
        Err(error) => {
            eprintln!("error: {error}");
            Err(ExitCode::from(EXIT_GENERIC))
        }
    }
}

/// Maps a failed [`Response`](aurlune_core::protocol::Response)'s `error`
/// onto the exit code contracts/cli.md names for it, printing the error's
/// message to stderr first.
pub fn report_error(error: &ErrorPayload) -> ExitCode {
    eprintln!("error: {}", error.message);
    ExitCode::from(match error.code {
        ErrorCode::OverBudget => EXIT_BUDGET,
        ErrorCode::TokenInvalid => EXIT_TOKEN,
        ErrorCode::DaemonUnavailable => EXIT_DAEMON_UNAVAILABLE,
        ErrorCode::DaemonBusy
        | ErrorCode::NotFound
        | ErrorCode::NoFile
        | ErrorCode::Offline
        | ErrorCode::MpvDead
        | ErrorCode::BadArgs => EXIT_GENERIC,
    })
}
