//! `lune sync`: run one sync pass now and stream its progress
//! (contracts/cli.md).
//!
//! Exit codes: `0` ok/partial/skipped-offline, `5` the run ended
//! `over-budget`, `6` the local token file does not look like a Yandex
//! Music OAuth token, `7` `aurluned` was not reachable, `1` anything else
//! (a hard `failed` run, or a wire-level error this contract does not name
//! a code for).
//!
//! `sync.run` blocks its own connection until the run finishes
//! (`aurlune-daemon/src/control.rs`'s doc), so live progress needs a
//! second connection subscribed to `sync` events opened *before* `sync.run`
//! is sent -- the same two-connection shape
//! `aurlune-daemon/tests/control_flow.rs` proves for T020. That second
//! connection's `finished` event carries the authoritative outcome; this
//! command never needs a separate `sync.status` round trip.

use std::path::PathBuf;
use std::process::ExitCode;

use aurlune_core::protocol::{Command, EventKind};
use futures::StreamExt;
use serde_json::Value;

use crate::client::{self, ClientKind};

/// Runs `lune sync`. `json` selects one JSON object per progress line
/// (and one final summary object) instead of the default human-readable
/// text.
pub async fn run(socket_path: PathBuf, json: bool) -> ExitCode {
    if let Err(error) = aurlune_core::config::read_token() {
        eprintln!("error: {error}");
        return ExitCode::from(client::EXIT_TOKEN);
    }

    let events_client = match client::connect_or_report(&socket_path).await {
        Ok(client) => client,
        Err(code) => return code,
    };
    let (ack, events) = match events_client
        .subscribe(vec![EventKind::Sync], ClientKind::Cli)
        .await
    {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("error: failed to subscribe to sync progress: {error}");
            return ExitCode::from(client::EXIT_GENERIC);
        }
    };
    if !ack.ok {
        eprintln!("error: aurluned refused the sync subscription");
        return ExitCode::from(client::EXIT_GENERIC);
    }

    let mut primary = match client::connect_or_report(&socket_path).await {
        Ok(client) => client,
        Err(code) => return code,
    };

    let progress_task = tokio::spawn(drain_progress(events, json));
    let run_response = primary.request(Command::SyncRun, ClientKind::Cli).await;
    let outcome = progress_task.await.ok().flatten();

    match run_response {
        Ok(response) if response.ok => finish(outcome),
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: sync.run request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

/// Prints each `sync` event as it arrives (progress lines) and returns the
/// `outcome` string carried by the terminal `finished` event, or `None` if
/// the stream ended before one arrived (a disconnect or a malformed line).
async fn drain_progress(
    mut events: aurlune_core::client::EventStream,
    json: bool,
) -> Option<String> {
    while let Some(item) = events.next().await {
        let Ok(event) = item else {
            return None;
        };
        print_progress_line(&event.data, json);
        if event.data.get("phase").and_then(Value::as_str) == Some("finished") {
            return event
                .data
                .get("outcome")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
    }
    None
}

fn print_progress_line(data: &Value, json: bool) {
    if json {
        println!("{data}");
        return;
    }
    match data.get("phase").and_then(Value::as_str) {
        Some("started") => {
            let trigger = data.get("trigger").and_then(Value::as_str).unwrap_or("?");
            println!("sync: started (trigger={trigger})");
        }
        Some("planned") => {
            let to_fetch = data.get("to_fetch").and_then(Value::as_u64).unwrap_or(0);
            let to_unlike = data
                .get("to_mark_unliked")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            println!("sync: planned {to_fetch} to fetch, {to_unlike} to unlike");
        }
        Some("track_downloaded") => {
            let track_id = data.get("track_id").and_then(Value::as_i64).unwrap_or(0);
            println!("sync: downloaded track {track_id}");
        }
        Some("track_over_budget") => {
            let track_id = data.get("track_id").and_then(Value::as_i64).unwrap_or(0);
            println!("sync: track {track_id} over budget, skipped");
        }
        Some("track_failed") => {
            let track_id = data.get("track_id").and_then(Value::as_i64).unwrap_or(0);
            let reason = data.get("reason").and_then(Value::as_str).unwrap_or("?");
            println!("sync: track {track_id} failed: {reason}");
        }
        Some("finished") => {
            let outcome = data.get("outcome").and_then(Value::as_str).unwrap_or("?");
            println!("sync: finished ({outcome})");
        }
        _ => println!("sync: {data}"),
    }
}

/// Maps the captured final `outcome` (or its absence) onto this contract's
/// exit codes: `over-budget` -> `5`, a hard `failed` (or a stream that
/// never reached `finished` at all) -> the generic `1`, everything else
/// (`ok`, `partial`, `skipped-offline`) -> `0`. The `finished` line itself
/// (human or JSON) was already printed by [`drain_progress`]; this only
/// decides the process's exit code.
fn finish(outcome: Option<String>) -> ExitCode {
    match outcome.as_deref() {
        Some("over-budget") => {
            eprintln!("error: sync run refused by the disk budget");
            ExitCode::from(client::EXIT_BUDGET)
        }
        Some("failed") => {
            eprintln!("error: sync run failed");
            ExitCode::from(client::EXIT_GENERIC)
        }
        Some(_) => ExitCode::SUCCESS,
        None => {
            eprintln!("error: sync.run finished without a reported outcome");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}
