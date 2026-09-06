//! `lune queue` / `lune queue add <ID..>` / `lune queue rm <N>` /
//! `lune queue clear` (contracts/cli.md), plus the top-level `lune add
//! <ID..>` alias -- [`add`] is `pub` and called directly from `main.rs`'s
//! `SubCommand::Add` arm, so both spellings run the exact same
//! `queue.add` round trip.
//!
//! Every action answers with the shared `{items: [{position, track}]}`
//! shape (`queue.list`, and `queue.add`/`queue.remove` re-read the same
//! list after mutating -- `aurlune-daemon/src/control.rs`'s
//! `queue_list_response`), except `queue.clear` (`{}`); `position` is the
//! id `lune queue rm <N>` takes back, so it is printed first on each line.
//!
//! Exit codes: contracts/cli.md gives this whole row a flat `0`; a
//! `queue.remove` at an out-of-range position comes back `not_found`,
//! which -- like `lang.override`'s and `play`'s own `not_found` case --
//! maps through `crate::client::report_error` to the generic exit code
//! `1`, not the `4` `search` alone gets (contracts/cli.md names `4` only
//! for `search`'s "if none" row).

use std::path::PathBuf;
use std::process::ExitCode;

use aurlune_core::protocol::{Command, QueueAddArgs, QueueRemoveArgs};
use clap::Subcommand;
use serde_json::Value;

use crate::client::{self, ClientKind};

/// `lune queue <action>` (contracts/cli.md). Bare `lune queue` (no
/// subcommand) lists instead -- see `main.rs`'s `SubCommand::Queue` field
/// being `Option<QueueCommand>`.
#[derive(Debug, Clone, Subcommand)]
pub enum QueueCommand {
    /// Append tracks to the queue; also reachable as the top-level `lune
    /// add <ID..>` alias.
    Add {
        /// Track ids to enqueue, in order.
        #[arg(required = true)]
        ids: Vec<i64>,
    },
    /// Remove the queue entry at position `N` (`lune queue` shows
    /// positions).
    Rm {
        /// Zero-based queue position, as printed by `lune queue`.
        position: i64,
    },
    /// Empty the queue.
    Clear,
}

/// Runs `lune queue` (`action: None`) or one of its subcommands.
pub async fn run(socket_path: PathBuf, json: bool, action: Option<QueueCommand>) -> ExitCode {
    match action {
        None => list(socket_path, json).await,
        Some(QueueCommand::Add { ids }) => add(socket_path, json, ids).await,
        Some(QueueCommand::Rm { position }) => remove(socket_path, json, position).await,
        Some(QueueCommand::Clear) => clear(socket_path, json).await,
    }
}

/// `lune queue` (no subcommand): `queue.list`.
pub async fn list(socket_path: PathBuf, json: bool) -> ExitCode {
    run_queue_command(socket_path, json, Command::QueueList, "queue.list").await
}

/// `lune queue add <ID..>` and the top-level `lune add <ID..>` alias:
/// `queue.add {track_ids}`.
pub async fn add(socket_path: PathBuf, json: bool, ids: Vec<i64>) -> ExitCode {
    run_queue_command(
        socket_path,
        json,
        Command::QueueAdd(QueueAddArgs { track_ids: ids }),
        "queue.add",
    )
    .await
}

/// `lune queue rm <N>`: `queue.remove {position}`.
async fn remove(socket_path: PathBuf, json: bool, position: i64) -> ExitCode {
    run_queue_command(
        socket_path,
        json,
        Command::QueueRemove(QueueRemoveArgs { position }),
        "queue.remove",
    )
    .await
}

/// `lune queue clear`: `queue.clear`, answered `{}` rather than a list.
async fn clear(socket_path: PathBuf, json: bool) -> ExitCode {
    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(daemon_client) => daemon_client,
        Err(code) => return code,
    };

    match daemon_client
        .request(Command::QueueClear, ClientKind::Cli)
        .await
    {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            if json {
                println!("{data}");
            } else {
                println!("queue cleared");
            }
            ExitCode::SUCCESS
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: queue.clear request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

/// Shared body for `queue.list` / `queue.add` / `queue.remove`: all three
/// answer with the same `{items: [{position, track}]}` shape on success.
async fn run_queue_command(
    socket_path: PathBuf,
    json: bool,
    command: Command,
    label: &str,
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
                print_queue(&data);
            }
            ExitCode::SUCCESS
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: {label} request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

fn print_queue(data: &Value) {
    let items = data
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        println!("queue is empty");
        return;
    }
    for item in &items {
        println!("{}", format_queue_line(item));
    }
}

/// `{position: 0, track: {id, title, artists, ...}}` -> `"0: 42 Title -
/// Artist"`; `position` leads since that is the id `lune queue rm <N>`
/// takes back.
fn format_queue_line(item: &Value) -> String {
    let position = item.get("position").and_then(Value::as_i64).unwrap_or(0);
    let track = item.get("track");
    let id = track
        .and_then(|track| track.get("id"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let title = track
        .and_then(|track| track.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    let artists = track
        .and_then(|track| track.get("artists"))
        .and_then(Value::as_array)
        .map(|artists| {
            artists
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    format!("{position}: {id} {title} - {artists}")
}
