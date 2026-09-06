//! `lune status`: daemon, mpv, filter, disk used/budget, last sync, token
//! (contracts/cli.md, contracts/control-protocol.md's `status` command).
//!
//! Exit codes: `0` on any answer from `aurluned` (even one reporting
//! `token_ok: false` -- this command's job is to *show* that, not to fail
//! on it), `7` if `aurluned` was not reachable at all, `1` for any other
//! wire-level failure.

use std::path::PathBuf;
use std::process::ExitCode;

use aurlune_core::protocol::Command;
use serde_json::Value;

use crate::client::{self, ClientKind};

/// Runs `lune status`. `json` prints the raw `status` response body
/// instead of the default human-readable lines.
pub async fn run(socket_path: PathBuf, json: bool) -> ExitCode {
    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(client) => client,
        Err(code) => return code,
    };

    match daemon_client
        .request(Command::Status, ClientKind::Cli)
        .await
    {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            if json {
                println!("{data}");
            } else {
                print_human(&data);
            }
            ExitCode::SUCCESS
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: status request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

fn print_human(data: &Value) {
    let daemon = data.get("daemon").and_then(Value::as_bool).unwrap_or(false);
    let mpv = data.get("mpv").and_then(Value::as_bool).unwrap_or(false);
    let filter = data.get("filter").and_then(Value::as_bool).unwrap_or(false);
    let used = data
        .get("disk")
        .and_then(|disk| disk.get("used"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let budget = data
        .get("disk")
        .and_then(|disk| disk.get("budget"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let token_ok = data
        .get("token_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_sync = match data.get("last_sync") {
        Some(Value::Null) | None => "never".to_string(),
        Some(row) => row
            .get("outcome")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
    };

    println!("daemon: {}", bool_word(daemon));
    println!("mpv: {}", bool_word(mpv));
    println!("filter (non-Russian only): {}", bool_word(filter));
    println!("disk: {used} / {budget} bytes");
    println!("last sync: {last_sync}");
    println!("token: {}", if token_ok { "ok" } else { "invalid" });
}

fn bool_word(value: bool) -> &'static str {
    if value { "up" } else { "down" }
}
