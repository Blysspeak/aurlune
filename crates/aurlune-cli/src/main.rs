//! `lune`: the CLI client for `aurluned` (contracts/cli.md). This build
//! wires only the two commands Phase 3/US1 needs (`sync`, `status`); every
//! other row of the contract's table lands with its own task and extends
//! [`SubCommand`] the same way.

mod client;
mod commands;
mod tui;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Global flags apply to every subcommand (contracts/cli.md: "Global
/// flags: `--json`, `--socket <path>`").
#[derive(Debug, Parser)]
#[command(about = "Control aurluned: sync, playback, search", version)]
struct Cli {
    /// Machine-readable output instead of human-readable lines.
    #[arg(long, global = true)]
    json: bool,

    /// Control-socket path override (default: `$XDG_RUNTIME_DIR/aurlune/control.sock`).
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: SubCommand,
}

#[derive(Debug, Subcommand)]
enum SubCommand {
    /// Run a sync pass now and stream its progress.
    Sync,
    /// Print daemon/mpv/filter/disk/token status.
    Status,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let socket_path = match client::resolve_socket(cli.socket) {
        Ok(path) => path,
        Err(code) => return code,
    };

    match cli.command {
        SubCommand::Sync => commands::sync::run(socket_path, cli.json).await,
        SubCommand::Status => commands::status::run(socket_path, cli.json).await,
    }
}
