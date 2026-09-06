//! `lune filter on|off` (contracts/cli.md): toggles the non-Russian-only
//! restriction that FR-013/T030 apply to *automatic* selection (shuffle
//! and auto-advance) only -- an explicit `lune play <ID>` or `lune queue
//! add` still bypasses it, per `crates/aurlune-daemon/src/control.rs`'s
//! `Command::FilterSet` dispatch, which this file talks to. `lune status`
//! (`crate::commands::status`, wired in T021/T030) already prints the
//! resulting `filter` value read back from the daemon; this file only
//! owns setting it.
//!
//! Wire shape: `filter.set {non_russian_only: bool}` answers with the
//! shared `state` object (contracts/control-protocol.md), the same shape
//! `crate::commands::play` already prints -- so this file reuses that
//! contract's one human-readable line rather than the whole `state` dump,
//! since the CLI's `on`/`off` argument already says what changed.
//!
//! Exit codes: contracts/cli.md gives this row a flat `0`; any wire-level
//! failure is mapped by `crate::client::report_error` exactly like every
//! other command in this crate.

use std::path::PathBuf;
use std::process::ExitCode;

use aurlune_core::protocol::{Command, FilterSetArgs};
use clap::Subcommand;
use serde_json::Value;

use crate::client::{self, ClientKind};

/// `lune filter <action>` (contracts/cli.md: "`lune filter on|off`").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum FilterCommand {
    /// Restrict automatic selection to non-Russian tracks.
    On,
    /// Lift the restriction; automatic selection may pick Russian tracks
    /// again.
    Off,
}

/// Runs `lune filter on` / `lune filter off`.
pub async fn run(socket_path: PathBuf, json: bool, command: FilterCommand) -> ExitCode {
    let non_russian_only = matches!(command, FilterCommand::On);

    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(daemon_client) => daemon_client,
        Err(code) => return code,
    };

    let request = Command::FilterSet(FilterSetArgs { non_russian_only });
    match daemon_client.request(request, ClientKind::Cli).await {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            if json {
                println!("{data}");
            } else {
                println!(
                    "filter (non-Russian only): {}",
                    if non_russian_only { "on" } else { "off" }
                );
            }
            ExitCode::SUCCESS
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: filter request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}
