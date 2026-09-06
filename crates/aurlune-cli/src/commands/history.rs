//! `lune history [--limit N]` (contracts/cli.md): proxies `history
//! {limit?, since?}`, answered `{items: [play_event_with_track]}`
//! (contracts/control-protocol.md). This task (Phase 6/T035) only wires
//! `--limit`; `since` has no CLI flag in contracts/cli.md's `history` row,
//! so [`Command::History`]'s `since` is always sent `None` here -- the
//! daemon-side command itself (T037) can still be driven with `since` by
//! `aurlune-mcp` or the TUI directly.
//!
//! Exit codes: contracts/cli.md gives this row a flat `0`; wire-level
//! failures map through `crate::client::report_error` like every other
//! command in this crate.

use std::path::PathBuf;
use std::process::ExitCode;

use aurlune_core::protocol::{Command, HistoryArgs};
use serde_json::Value;

use crate::client::{self, ClientKind};

/// Runs `lune history [--limit N]`.
pub async fn run(socket_path: PathBuf, json: bool, limit: Option<u32>) -> ExitCode {
    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(daemon_client) => daemon_client,
        Err(code) => return code,
    };

    let request = Command::History(HistoryArgs { limit, since: None });
    match daemon_client.request(request, ClientKind::Cli).await {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            if json {
                println!("{data}");
            } else {
                print_history(&data);
            }
            ExitCode::SUCCESS
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: history request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

fn print_history(data: &Value) {
    let items = data
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        println!("no history yet");
        return;
    }
    for item in &items {
        println!("{}", format_history_line(item));
    }
}

/// One `play_event_with_track` row -> `"<started_at>  <title> - <artists>
/// [<outcome>] (<source>)"`.
fn format_history_line(item: &Value) -> String {
    let started_at = item
        .get("started_at")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let outcome = item
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("playing");
    let source = item.get("source").and_then(Value::as_str).unwrap_or("?");
    let track = item.get("track");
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

    format!("{started_at}  {title} - {artists} [{outcome}] ({source})")
}
