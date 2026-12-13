//! `lune`: the CLI client for `aurluned` (contracts/cli.md). Phase 3/US1
//! wired `sync` and `status`; T029 adds `daemon install|start|stop|status`
//! (`commands::daemon`, systemd user unit management -- no control socket
//! involved); T028 adds `play`/`pause`/`toggle`/`stop`/`next`/`prev`/`now`
//! (`commands::play`, one control-socket command each); T031 adds
//! `filter on|off` (`commands::filter`) and `lang set|recompute`
//! (`commands::lang`); T035 adds `search [--yandex]` (`commands::search`),
//! `queue [add|rm|clear]` plus the top-level `add` alias
//! (`commands::queue`), `like`/`unlike` (`commands::like`) and `history`
//! (`commands::history`); T036 adds `tui` (`tui::run`, the only variant
//! that is not a thin `commands::` wrapper -- it owns a second,
//! `subscribe`d control-socket connection alongside the usual one, see
//! `tui/mod.rs`'s top doc). Every other row of the contract's table lands
//! with its own task and extends [`SubCommand`] the same way.

mod client;
mod commands;
mod tui;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use commands::daemon::DaemonCommand;
use commands::filter::FilterCommand;
use commands::lang::LangCommand;
use commands::likes::LikesCommand;
use commands::mcp::McpCommand;
use commands::queue::QueueCommand;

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
    /// Manage the `aurluned` systemd user service (install the unit,
    /// start/stop it, or ask systemd for its status).
    Daemon {
        #[command(subcommand)]
        action: DaemonCommand,
    },
    /// Resume, start shuffle, or play a specific track by id.
    Play {
        /// Track id to play; omit to resume or start shuffle.
        id: Option<i64>,
    },
    /// Pause playback.
    Pause,
    /// Toggle play/pause.
    Toggle,
    /// Stop playback.
    Stop,
    /// Skip to the next track.
    Next,
    /// Go back to the previous track.
    Prev,
    /// Show what is currently playing.
    Now,
    /// Toggle the non-Russian-only automatic-selection filter.
    Filter {
        #[command(subcommand)]
        action: FilterCommand,
    },
    /// Manage per-track language classification.
    Lang {
        #[command(subcommand)]
        action: LangCommand,
    },
    /// Search the local catalogue, or Yandex directly with `--yandex`.
    Search {
        /// Text to match against title, artist and album.
        text: String,
        /// Search Yandex directly instead of the local catalogue.
        #[arg(long)]
        yandex: bool,
        /// Cap the number of results.
        #[arg(long)]
        limit: Option<u32>,
    },
    /// List, add to, remove from, or clear the queue (bare `lune queue`
    /// lists).
    Queue {
        #[command(subcommand)]
        action: Option<QueueCommand>,
    },
    /// Append tracks to the queue; alias of `lune queue add <ID..>`.
    Add {
        /// Track ids to enqueue, in order.
        #[arg(required = true)]
        ids: Vec<i64>,
    },
    /// Like the current or a given track, locally and in Yandex.
    Like {
        /// Track id; omit to like whatever is currently playing.
        id: Option<i64>,
    },
    /// Unlike the current or a given track, locally and in Yandex.
    Unlike {
        /// Track id; omit to unlike whatever is currently playing.
        id: Option<i64>,
    },
    /// List every liked track, newest like first; `lune likes play <ID>`
    /// plays one and carries on down the list.
    Likes {
        #[command(subcommand)]
        action: Option<LikesCommand>,
    },
    /// Start My Wave ("Моя волна").
    Wave,
    /// Set the volume, 0-100 of loudness as heard (50 sounds half as loud
    /// as 100); bare prints the current one.
    Volume {
        #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
        level: Option<u8>,
    },
    /// Show recent play history.
    History {
        /// Cap the number of rows shown.
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Full-screen `ratatui` app: now-playing, queue, search.
    Tui,
    /// Register `aurlune-mcp` with Claude Code (writes `~/.claude.json`,
    /// or prints the `claude mcp add` line if that file does not exist).
    Mcp {
        #[command(subcommand)]
        action: McpCommand,
    },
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
        SubCommand::Daemon { action } => commands::daemon::run(action).await,
        SubCommand::Play { id } => commands::play::play(socket_path, cli.json, id).await,
        SubCommand::Pause => commands::play::pause(socket_path, cli.json).await,
        SubCommand::Toggle => commands::play::toggle(socket_path, cli.json).await,
        SubCommand::Stop => commands::play::stop(socket_path, cli.json).await,
        SubCommand::Next => commands::play::next(socket_path, cli.json).await,
        SubCommand::Prev => commands::play::prev(socket_path, cli.json).await,
        SubCommand::Now => commands::play::now(socket_path, cli.json).await,
        SubCommand::Filter { action } => commands::filter::run(socket_path, cli.json, action).await,
        SubCommand::Lang { action } => commands::lang::run(socket_path, cli.json, action).await,
        SubCommand::Search {
            text,
            yandex,
            limit,
        } => commands::search::run(socket_path, cli.json, text, yandex, limit).await,
        SubCommand::Queue { action } => commands::queue::run(socket_path, cli.json, action).await,
        SubCommand::Add { ids } => commands::queue::add(socket_path, cli.json, ids).await,
        SubCommand::Like { id } => commands::like::like(socket_path, cli.json, id).await,
        SubCommand::Unlike { id } => commands::like::unlike(socket_path, cli.json, id).await,
        SubCommand::Likes { action } => commands::likes::run(socket_path, cli.json, action).await,
        SubCommand::Wave => commands::play::wave(socket_path, cli.json).await,
        SubCommand::Volume { level } => commands::play::volume(socket_path, cli.json, level).await,
        SubCommand::History { limit } => commands::history::run(socket_path, cli.json, limit).await,
        SubCommand::Tui => tui::run(socket_path).await,
        SubCommand::Mcp { action } => commands::mcp::run(action),
    }
}
