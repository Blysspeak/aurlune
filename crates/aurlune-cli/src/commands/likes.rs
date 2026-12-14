//! `lune likes` (every liked track, newest like first) and `lune likes play
//! <ID>` (play it, then carry on down the list). Both are thin wrappers
//! over the daemon's `likes.list` / `likes.play`.

use std::path::PathBuf;
use std::process::ExitCode;

use aurlune_core::protocol::{Command, LikesPlayArgs};
use clap::Subcommand;
use serde_json::Value;

use crate::client::{self, ClientKind};

/// `lune likes <action>`; bare `lune likes` lists.
#[derive(Debug, Clone, Subcommand)]
pub enum LikesCommand {
    /// Play a liked track, then the likes after it in list order.
    Play {
        /// Track id from `lune likes`.
        id: i64,
    },
}

pub async fn run(socket_path: PathBuf, json: bool, action: Option<LikesCommand>) -> ExitCode {
    let command = match action {
        None => Command::LikesList,
        Some(LikesCommand::Play { id }) => Command::LikesPlay(LikesPlayArgs { track_id: id }),
    };
    let listing = matches!(command, Command::LikesList);

    let mut daemon_client = match client::connect_or_report(&socket_path).await {
        Ok(daemon_client) => daemon_client,
        Err(code) => return code,
    };
    match daemon_client.request(command, ClientKind::Cli).await {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            if json {
                println!("{data}");
            } else if listing {
                print_likes(&data);
            } else {
                let status = data.get("status").and_then(Value::as_str).unwrap_or("?");
                println!("status: {status}");
            }
            ExitCode::SUCCESS
        }
        Ok(response) => response
            .error
            .as_ref()
            .map(client::report_error)
            .unwrap_or(ExitCode::from(client::EXIT_GENERIC)),
        Err(error) => {
            eprintln!("error: likes request failed: {error}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

/// One line per like: id, title, artists, and `(stream)` for a like with
/// no file yet. A note goes to stderr when the list is the catalogue's own
/// because Yandex could not be reached.
fn print_likes(data: &Value) {
    if data.get("live").and_then(Value::as_bool) == Some(false) {
        eprintln!("note: Yandex unreachable, order is the catalogue's");
    }
    let tracks = data
        .get("tracks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for track in tracks {
        let id = track.get("id").and_then(Value::as_i64).unwrap_or(0);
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
        let stream = if track.get("file_present").and_then(Value::as_bool) == Some(false) {
            " (stream)"
        } else {
            ""
        };
        println!("{id}\t{title} - {artists}{stream}");
    }
}
