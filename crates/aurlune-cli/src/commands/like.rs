//! `lune like [ID]` / `lune unlike [ID]` (contracts/cli.md): "local +
//! Yandex; prints `pending` if offline". Both send the same `LikeArgs`
//! shape (`track_id: Option<i64>` -- omitted targets the current track,
//! `aurlune_core::protocol::LikeArgs`'s doc) to `like` or `unlike`, and
//! both answer `{track_id, liked, remote: "ok" or "pending"}`
//! (contracts/control-protocol.md) -- FR-017's "failure to reach Yandex
//! MUST keep the local like and report the pending remote update" is
//! entirely the daemon's job (T033/T034); this file only surfaces
//! whatever `remote` value comes back, verbatim, so `pending` always
//! reaches the terminal.
//!
//! Exit codes: contracts/cli.md gives this row a flat `0` -- a `pending`
//! remote is still a successful local like, not a failure -- so only a
//! wire-level error (mapped through `crate::client::report_error`, same
//! as every other command in this crate) changes the exit code.

use std::path::PathBuf;
use std::process::ExitCode;

use aurlune_core::protocol::{Command, LikeArgs};
use serde_json::Value;

use crate::client::{self, ClientKind};

/// `lune like [ID]`.
pub async fn like(socket_path: PathBuf, json: bool, id: Option<i64>) -> ExitCode {
    run_like_command(
        socket_path,
        json,
        Command::Like(LikeArgs { track_id: id }),
        "liked",
    )
    .await
}

/// `lune unlike [ID]`.
pub async fn unlike(socket_path: PathBuf, json: bool, id: Option<i64>) -> ExitCode {
    run_like_command(
        socket_path,
        json,
        Command::Unlike(LikeArgs { track_id: id }),
        "unliked",
    )
    .await
}

/// Shared body for `like`/`unlike`: same request/response shape, only the
/// `Command` and the past-tense verb printed on success differ.
async fn run_like_command(
    socket_path: PathBuf,
    json: bool,
    command: Command,
    verb: &'static str,
) -> ExitCode {
    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(daemon_client) => daemon_client,
        Err(code) => return code,
    };

    match daemon_client.request(command, ClientKind::Cli).await {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            if json {
                println!("{data}");
            } else {
                print_like_result(&data, verb);
            }
            ExitCode::SUCCESS
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: {verb} request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

/// `{track_id, liked, remote}` -> one line naming the track id and the
/// `remote` value verbatim, so `remote: "pending"` always prints the
/// literal word `pending` contracts/cli.md requires.
fn print_like_result(data: &Value, verb: &str) {
    let remote = data.get("remote").and_then(Value::as_str).unwrap_or("ok");
    match data.get("track_id").and_then(Value::as_i64) {
        Some(track_id) => println!("{verb}: {track_id} (remote: {remote})"),
        None => println!("{verb} (remote: {remote})"),
    }
}
