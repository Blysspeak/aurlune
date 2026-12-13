//! `lune play`, `pause`, `toggle`, `stop`, `next`, `prev`, `now`
//! (contracts/cli.md). Every one of these proxies a single control-protocol
//! command (`play`/`pause`/`toggle`/`stop`/`next`/`prev`/`state`) whose
//! `data` is the shared `state` shape
//! (`aurlune-daemon/src/control.rs`'s `state_data`:
//! `{status, track, position_ms, duration_ms, started_by,
//! filter_non_russian, queue_len, volume}`).
//!
//! `lune play [ID]` covers only the numeric-id half of contracts/cli.md's
//! `play [ID or query]` row: turning free text into a track (local search)
//! is out of scope for this task (Phase 6/T035) and the control protocol's
//! `play` args only ever carry a `track_id: Option<i64>`
//! (`aurlune_core::protocol::PlayArgs`) -- there is nothing to send a query
//! string to yet. `clap` itself rejects a non-numeric `ID` with its own
//! usage-error exit code (`2`, contracts/cli.md's "bad args") before this
//! module ever runs.
//!
//! Exit codes: contracts/cli.md gives `play`/`pause`/`toggle`/`stop`/
//! `next`/`prev` a flat `0` on any successful response -- even one whose
//! resulting `status` happens to be `stopped` (`stop` itself is the
//! obvious case). Only `now` carries the extra "`3` if stopped" rule, so
//! that check lives solely in [`now`], not in the shared
//! [`run_playback_command`] helper the other six use. Any wire-level
//! failure or an `ok: false` response with an `error` (contracts/control-
//! protocol.md's closed `error.code` set) is mapped by
//! `crate::client::report_error` the same way `status`/`sync` already do.

use std::path::PathBuf;
use std::process::ExitCode;

use aurlune_core::protocol::{Command, PlayArgs, VolumeArgs};
use serde_json::Value;

use crate::client::{self, ClientKind};

/// contracts/cli.md: "`lune now` | ... | 0; 3 if stopped" -- the one exit
/// code this file adds beyond what `crate::client` already names.
const EXIT_STOPPED: u8 = 3;

/// `lune play [ID]`: `id.is_none()` resumes or starts shuffle; `Some(id)`
/// plays that specific (or queued) track, bypassing shuffle entirely
/// (`player.rs`'s `play` doc).
pub async fn play(socket_path: PathBuf, json: bool, id: Option<i64>) -> ExitCode {
    run_playback_command(socket_path, json, Command::Play(PlayArgs { track_id: id })).await
}

/// `lune pause`.
pub async fn pause(socket_path: PathBuf, json: bool) -> ExitCode {
    run_playback_command(socket_path, json, Command::Pause).await
}

/// `lune toggle`.
pub async fn toggle(socket_path: PathBuf, json: bool) -> ExitCode {
    run_playback_command(socket_path, json, Command::Toggle).await
}

/// `lune stop`.
pub async fn stop(socket_path: PathBuf, json: bool) -> ExitCode {
    run_playback_command(socket_path, json, Command::Stop).await
}

/// `lune next`.
pub async fn next(socket_path: PathBuf, json: bool) -> ExitCode {
    run_playback_command(socket_path, json, Command::Next).await
}

/// `lune prev`.
pub async fn prev(socket_path: PathBuf, json: bool) -> ExitCode {
    run_playback_command(socket_path, json, Command::Prev).await
}

/// `lune wave`: start My Wave ("Моя волна").
pub async fn wave(socket_path: PathBuf, json: bool) -> ExitCode {
    run_playback_command(socket_path, json, Command::WaveStart).await
}

/// `lune volume [LEVEL]`: set the volume, 0..=100 of loudness as heard;
/// bare prints the current one.
pub async fn volume(socket_path: PathBuf, json: bool, level: Option<u8>) -> ExitCode {
    let Some(level) = level else {
        let mut daemon_client = match client::connect_or_report(&socket_path).await {
            Ok(daemon_client) => daemon_client,
            Err(code) => return code,
        };
        return match daemon_client.request(Command::State, ClientKind::Cli).await {
            Ok(response) if response.ok => {
                let volume = response
                    .data
                    .as_ref()
                    .and_then(|data| data.get("volume"))
                    .cloned()
                    .unwrap_or(Value::Null);
                if json {
                    println!("{}", serde_json::json!({ "volume": volume }));
                } else {
                    println!("volume: {volume}");
                }
                ExitCode::SUCCESS
            }
            Ok(response) => response
                .error
                .as_ref()
                .map(client::report_error)
                .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
            Err(error) => {
                eprintln!("error: volume request failed: {error}");
                ExitCode::from(client::EXIT_GENERIC)
            }
        };
    };
    run_playback_command(socket_path, json, Command::Volume(VolumeArgs { level })).await
}

/// `lune now`: prints title, artists, album, `mm:ss / mm:ss`, source
/// (contracts/cli.md) and exits `3` instead of `0` when `status` came back
/// `stopped`.
pub async fn now(socket_path: PathBuf, json: bool) -> ExitCode {
    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(daemon_client) => daemon_client,
        Err(code) => return code,
    };

    match daemon_client.request(Command::State, ClientKind::Cli).await {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            print_state(&data, json);
            if is_stopped(&data) {
                ExitCode::from(EXIT_STOPPED)
            } else {
                ExitCode::SUCCESS
            }
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: now request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

/// Shared body for the six commands whose `data` is the `state` shape and
/// whose exit code is a flat `0` on success: connect, send `command`,
/// print the resulting state, map any failure the way every other command
/// in this crate already does.
async fn run_playback_command(socket_path: PathBuf, json: bool, command: Command) -> ExitCode {
    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(daemon_client) => daemon_client,
        Err(code) => return code,
    };

    match daemon_client.request(command, ClientKind::Cli).await {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            print_state(&data, json);
            ExitCode::SUCCESS
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: playback request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

/// `true` when the `state` shape's `status` is `"stopped"`.
fn is_stopped(data: &Value) -> bool {
    data.get("status").and_then(Value::as_str) == Some("stopped")
}

fn print_state(data: &Value, json: bool) {
    if json {
        println!("{data}");
        return;
    }
    let status = data.get("status").and_then(Value::as_str).unwrap_or("?");
    println!("status: {status}");
    match data.get("track") {
        Some(Value::Null) | None => {}
        Some(track) => print_track_line(track, data),
    }
}

/// The line contracts/cli.md's `now` row spells out: title, artists,
/// album, `mm:ss / mm:ss`, source. `position_ms`/`duration_ms` are read
/// from the outer `state` object (not `track.duration_ms`): that is the
/// one `state_data` keeps fresh across seeks, `track`'s own `duration_ms`
/// never changes.
fn print_track_line(track: &Value, state: &Value) {
    let title = track.get("title").and_then(Value::as_str).unwrap_or("?");
    let artists = track
        .get("artists")
        .and_then(Value::as_array)
        .map(|artists| {
            artists
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let album = track.get("album").and_then(Value::as_str).unwrap_or("");
    let source = track.get("source").and_then(Value::as_str).unwrap_or("?");
    let position_ms = state
        .get("position_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let duration_ms = state
        .get("duration_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    println!(
        "{title} - {artists} ({album}) {} / {} [{source}]",
        format_mmss(position_ms),
        format_mmss(duration_ms),
    );
}

/// `mm:ss`, floor-truncated from milliseconds; a negative input (never
/// expected on this wire, but not this module's job to assert) clamps to
/// `0:00` rather than printing a sign.
fn format_mmss(ms: i64) -> String {
    let total_secs = ms.max(0) / 1000;
    format!("{}:{:02}", total_secs / 60, total_secs % 60)
}
