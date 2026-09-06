//! `lune search <text>` / `lune search --yandex <text>` (contracts/cli.md).
//!
//! Both forms proxy one control-protocol command with the same
//! [`SearchArgs`] shape (`text`, optional `limit`) -- `--yandex` only picks
//! which one: `search` (local catalogue, FR-016's "stable short
//! identifier" is the track's own numeric `id`) or `search.yandex` (remote
//! results, contracts/cli.md: `y:<id>:<album>` ids, since a remote track
//! is not yet a row in our `tracks` table and `download` needs the album
//! pairing to fetch it).
//!
//! Exit codes: contracts/cli.md gives plain `search` (local) "0; 4 if
//! none" -- the only row in the whole contract with a non-zero success
//! exit code that is not one of `crate::client`'s wire-level codes, so it
//! is decided here from the returned `items` array, not from any
//! `error.code`. `search --yandex` keeps a flat `0` per its own row (an
//! empty remote result set is not this command's failure to report).
//! Wire-level failures map through `crate::client::report_error` like
//! every other command in this crate.

use std::path::PathBuf;
use std::process::ExitCode;

use aurlune_core::protocol::{Command, SearchArgs};
use serde_json::Value;

use crate::client::{self, ClientKind};

/// contracts/cli.md: "`lune search <text>` | local results with short
/// ids | 0; 4 if none".
pub const EXIT_NOT_FOUND: u8 = 4;

/// Runs `lune search <text>` (`yandex: false`) or `lune search --yandex
/// <text>` (`yandex: true`).
pub async fn run(
    socket_path: PathBuf,
    json: bool,
    text: String,
    yandex: bool,
    limit: Option<u32>,
) -> ExitCode {
    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(daemon_client) => daemon_client,
        Err(code) => return code,
    };

    let args = SearchArgs { text, limit };
    let request = if yandex {
        Command::SearchYandex(args)
    } else {
        Command::Search(args)
    };

    match daemon_client.request(request, ClientKind::Cli).await {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            let items = data
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if json {
                println!("{data}");
            } else {
                print_results(&items, yandex);
            }
            if !yandex && items.is_empty() {
                ExitCode::from(EXIT_NOT_FOUND)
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
            eprintln!("error: search request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

fn print_results(items: &[Value], yandex: bool) {
    if items.is_empty() {
        println!("no matches");
        return;
    }
    for item in items {
        println!("{}", format_result_line(item, yandex));
    }
}

/// One line per result: the short id (plain numeric for local, `y:<id>:
/// <album>` for remote per contracts/cli.md), then title, artists and
/// album for the human to recognise the track by.
fn format_result_line(item: &Value, yandex: bool) -> String {
    let id = item.get("id").and_then(Value::as_i64).unwrap_or(0);
    let title = item.get("title").and_then(Value::as_str).unwrap_or("?");
    let artists = item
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
    let album = item.get("album").and_then(Value::as_str).unwrap_or("");

    let short_id = if yandex {
        let album_id = item.get("album_id").and_then(Value::as_i64).unwrap_or(0);
        format!("y:{id}:{album_id}")
    } else {
        id.to_string()
    };

    format!("{short_id}  {title} - {artists} ({album})")
}
