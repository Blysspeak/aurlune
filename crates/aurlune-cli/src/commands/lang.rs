//! `lune lang set <ID> ru|other|auto` / `lune lang recompute`
//! (contracts/cli.md): the two control-protocol commands
//! `crates/aurlune-daemon/src/control.rs` (T030) wires onto
//! `aurlune_core::catalogue::tracks::set_lang_override` and
//! `aurlune_core::lang::recompute_all`.
//!
//! `lang set` sends `lang.override {track_id, lang}`; `auto` on the CLI
//! sends `lang: null`, clearing a manual override rather than choosing a
//! third classification (data-model.md `lang_override` -- automatic
//! classification only ever produces `ru`/`other`, `null` is not a
//! separate class). `clap`'s `ValueEnum` derive default-cases each of
//! `Ru`/`Other`/`Auto` to kebab-case, which for these single-word variants
//! is just lower-case -- exactly `ru`/`other`/`auto` -- so an unrecognised
//! fourth word is rejected by `clap` itself (exit `2`, the same
//! "bad-args-before-any-connect" path `commands::play`'s non-numeric id
//! test proves) rather than reaching the daemon at all.
//!
//! `lang recompute` sends `lang.recompute`, answered `{changed}`.
//!
//! Exit codes: contracts/cli.md gives this row a flat `0`; wire-level
//! failures map through `crate::client::report_error` like every other
//! command here.

use std::path::PathBuf;
use std::process::ExitCode;

use aurlune_core::protocol::{Command, LangClass, LangOverrideArgs};
use clap::{Subcommand, ValueEnum};
use serde_json::Value;

use crate::client::{self, ClientKind};

/// `lune lang <action>` (contracts/cli.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum LangCommand {
    /// Set, or clear (`auto`), the manual language override for one track.
    Set {
        /// Track id to override.
        id: i64,
        /// `ru`, `other`, or `auto` to clear the override.
        lang: LangArg,
    },
    /// Re-run the FR-013 classification rule over the whole catalogue.
    Recompute,
}

/// `ru`, `other` or `auto` on the CLI; see this module's doc for why
/// `auto` maps to `lang: null` rather than a third [`LangClass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LangArg {
    Ru,
    Other,
    Auto,
}

impl From<LangArg> for Option<LangClass> {
    fn from(value: LangArg) -> Self {
        match value {
            LangArg::Ru => Some(LangClass::Ru),
            LangArg::Other => Some(LangClass::Other),
            LangArg::Auto => None,
        }
    }
}

/// Runs `lune lang set` / `lune lang recompute`.
pub async fn run(socket_path: PathBuf, json: bool, command: LangCommand) -> ExitCode {
    match command {
        LangCommand::Set { id, lang } => set(socket_path, json, id, lang).await,
        LangCommand::Recompute => recompute(socket_path, json).await,
    }
}

async fn set(socket_path: PathBuf, json: bool, track_id: i64, lang: LangArg) -> ExitCode {
    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(daemon_client) => daemon_client,
        Err(code) => return code,
    };

    let request = Command::LangOverride(LangOverrideArgs {
        track_id,
        lang: lang.into(),
    });
    match daemon_client.request(request, ClientKind::Cli).await {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            if json {
                println!("{data}");
            } else {
                print_track_lang(&data);
            }
            ExitCode::SUCCESS
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: lang set request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

async fn recompute(socket_path: PathBuf, json: bool) -> ExitCode {
    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(daemon_client) => daemon_client,
        Err(code) => return code,
    };

    match daemon_client
        .request(Command::LangRecompute, ClientKind::Cli)
        .await
    {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            if json {
                println!("{data}");
            } else {
                let changed = data.get("changed").and_then(Value::as_u64).unwrap_or(0);
                println!("recomputed: {changed} track(s) changed");
            }
            ExitCode::SUCCESS
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: lang recompute request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

/// `lang.override`'s `data` is the updated `track` object
/// (contracts/control-protocol.md); prints its `title` and `lang` --
/// enough to confirm the override took, without duplicating
/// `commands::play`'s full track-line formatting for a command that never
/// carries playback position.
fn print_track_lang(data: &Value) {
    let title = data.get("title").and_then(Value::as_str).unwrap_or("?");
    let lang = data.get("lang").and_then(Value::as_str).unwrap_or("?");
    println!("{title}: lang {lang}");
}
