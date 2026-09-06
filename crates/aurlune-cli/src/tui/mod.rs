//! `lune tui` (contracts/cli.md): a `ratatui`/`crossterm` app over the
//! same control socket every other `lune` command uses.
//!
//! [`state`] (this directory's `state.rs`) owns the pure part: the
//! [`state::AppState`] shape and [`state::draw`], neither of which touch
//! the network or a real terminal -- see that file's top doc for why it is
//! written not to depend on this module, and `tests/tui_render.rs` for the
//! render proof. This file owns everything that does touch the outside
//! world: two control-socket connections (one for request/response
//! actions, one handed to [`aurlune_core::client::Client::subscribe`] --
//! that call consumes its `Client`, so a single connection cannot do both),
//! the `crossterm`/`ratatui` terminal lifecycle, and the key bindings
//! contracts/cli.md names for `lune tui`: `space` toggles play/pause, `n`/
//! `p` skip, `l` likes the current track, `q` quits. `enter` and a `Tab`
//! this task adds beyond that list move focus between the queue pane and
//! the search box (see [`state::Focus`]'s doc) -- the contract names a key
//! set, not a full interaction model, and a search box needs some way to
//! start typing without `n`/`p`/`l`/`space` also firing as commands.

mod state;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use aurlune_core::protocol::{
    ClientKind, Command, Event as ControlEvent, EventKind, LikeArgs, SearchArgs,
};
use crossterm::event::{Event as TermEvent, KeyCode, KeyEventKind};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::client::{self, Client};
use state::{AppState, Focus};

/// How long one loop iteration waits for a key press before it redraws
/// anyway -- the tick that keeps the queue/now-playing panes in step with
/// events pushed by another client (media key, MPRIS, an MCP session).
const TICK: Duration = Duration::from_millis(150);

/// `lune tui`: connects, fetches the starting `state`/`queue.list`, opens a
/// second `subscribe`d connection, then hands both to the terminal event
/// loop until `q` or a fatal error.
pub async fn run(socket_path: PathBuf) -> ExitCode {
    let mut cmd_client = match client::connect_or_report(&socket_path).await {
        Ok(cmd_client) => cmd_client,
        Err(code) => return code,
    };

    let mut app = AppState::default();
    if let Err(code) = refresh_now_playing(&mut cmd_client, &mut app).await {
        return code;
    }
    if let Err(code) = refresh_queue(&mut cmd_client, &mut app).await {
        return code;
    }

    let events_client = match client::connect_or_report(&socket_path).await {
        Ok(events_client) => events_client,
        Err(code) => return code,
    };
    let (_ack, mut events) = match events_client
        .subscribe(vec![EventKind::State, EventKind::Queue], ClientKind::Tui)
        .await
    {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("error: tui subscribe failed: {error}");
            return ExitCode::from(client::EXIT_GENERIC);
        }
    };

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<ControlEvent>();
    tokio::spawn(async move {
        while let Some(item) = events.next().await {
            let Ok(event) = item else { return };
            if event_tx.send(event).is_err() {
                return;
            }
        }
    });

    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(error) => {
            eprintln!("error: could not start terminal: {error}");
            return ExitCode::from(client::EXIT_GENERIC);
        }
    };

    let outcome = event_loop(&mut terminal, &mut cmd_client, &mut app, &mut event_rx).await;
    if let Err(error) = ratatui::try_restore() {
        eprintln!("error: terminal restore failed: {error}");
    }

    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::from(client::EXIT_GENERIC)
        }
    }
}

/// Draws, drains any events pushed since the last tick, then waits up to
/// [`TICK`] for one key press. Returns once `q` is pressed outside the
/// search box, or a draw/read call itself fails.
async fn event_loop(
    terminal: &mut DefaultTerminal,
    cmd_client: &mut Client,
    app: &mut AppState,
    event_rx: &mut mpsc::UnboundedReceiver<ControlEvent>,
) -> Result<(), String> {
    loop {
        terminal
            .draw(|frame| state::draw(frame, app))
            .map_err(|error| error.to_string())?;

        while let Ok(event) = event_rx.try_recv() {
            apply_event(app, event);
        }

        if crossterm::event::poll(TICK).unwrap_or(false) {
            match crossterm::event::read() {
                Ok(TermEvent::Key(key)) if key.kind == KeyEventKind::Press => {
                    if handle_key(key.code, cmd_client, app).await {
                        return Ok(());
                    }
                }
                Ok(_) => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
}

/// One pushed `subscribe` event: `state` refreshes the now-playing pane,
/// `queue` refreshes the queue pane. `track`/`sync` were never asked for
/// (this connection only subscribes to `state`/`queue`, see [`run`]).
fn apply_event(app: &mut AppState, event: ControlEvent) {
    match event.event {
        EventKind::State => app.now_playing = Some(state::now_playing_from_state(&event.data)),
        EventKind::Queue => app.queue = state::queue_rows_from_list(&event.data),
        EventKind::Track | EventKind::Sync => {}
    }
}

/// `true` return means "quit". `q` only quits while the queue pane has
/// focus -- while typing a search query it is just a letter.
async fn handle_key(code: KeyCode, cmd_client: &mut Client, app: &mut AppState) -> bool {
    if app.focus == Focus::Queue && code == KeyCode::Char('q') {
        return true;
    }

    match app.focus {
        Focus::Search => handle_search_key(code, cmd_client, app).await,
        Focus::Queue => handle_queue_key(code, cmd_client, app).await,
    }
    false
}

async fn handle_queue_key(code: KeyCode, cmd_client: &mut Client, app: &mut AppState) {
    match code {
        KeyCode::Char(' ') => run_state_command(cmd_client, app, Command::Toggle).await,
        KeyCode::Char('n') => run_state_command(cmd_client, app, Command::Next).await,
        KeyCode::Char('p') => run_state_command(cmd_client, app, Command::Prev).await,
        KeyCode::Char('l') => run_like(cmd_client, app).await,
        KeyCode::Tab | KeyCode::Enter => app.focus = Focus::Search,
        _ => {}
    }
}

async fn handle_search_key(code: KeyCode, cmd_client: &mut Client, app: &mut AppState) {
    match code {
        KeyCode::Tab | KeyCode::Esc => app.focus = Focus::Queue,
        KeyCode::Enter => run_search(cmd_client, app).await,
        KeyCode::Backspace => {
            app.search_input.pop();
        }
        KeyCode::Char(character) => app.search_input.push(character),
        _ => {}
    }
}

/// Shared body for `toggle`/`next`/`prev`: all three answer with the
/// `state` shape (contracts/control-protocol.md), same as the initial
/// fetch and the pushed `state` event.
async fn run_state_command(cmd_client: &mut Client, app: &mut AppState, command: Command) {
    match cmd_client.request(command, ClientKind::Tui).await {
        Ok(response) if response.ok => {
            app.now_playing = Some(state::now_playing_from_state(
                &response.data.unwrap_or(Value::Null),
            ));
        }
        Ok(response) => set_status_from_error(app, response),
        Err(error) => app.status_line = error.to_string(),
    }
}

/// `l`: likes whatever is currently playing (`like {track_id: None}`
/// targets the current track per contracts/control-protocol.md).
async fn run_like(cmd_client: &mut Client, app: &mut AppState) {
    let command = Command::Like(LikeArgs { track_id: None });
    match cmd_client.request(command, ClientKind::Tui).await {
        Ok(response) if response.ok => {
            let data = response.data.unwrap_or(Value::Null);
            let liked = data.get("liked").and_then(Value::as_bool).unwrap_or(false);
            let remote = data.get("remote").and_then(Value::as_str).unwrap_or("");
            app.status_line = format!("liked={liked} remote={remote}");
        }
        Ok(response) => set_status_from_error(app, response),
        Err(error) => app.status_line = error.to_string(),
    }
}

/// `enter` in the search box: runs the local `search` command against
/// whatever has been typed so far. An empty query is not sent -- the
/// daemon would just echo back an empty result set.
async fn run_search(cmd_client: &mut Client, app: &mut AppState) {
    if app.search_input.trim().is_empty() {
        return;
    }
    let args = SearchArgs {
        text: app.search_input.clone(),
        limit: Some(20),
    };
    match cmd_client
        .request(Command::Search(args), ClientKind::Tui)
        .await
    {
        Ok(response) if response.ok => {
            app.search_results =
                state::search_rows_from(&response.data.unwrap_or(Value::Null), false);
        }
        Ok(response) => set_status_from_error(app, response),
        Err(error) => app.status_line = error.to_string(),
    }
}

fn set_status_from_error(app: &mut AppState, response: aurlune_core::protocol::Response) {
    app.status_line = response
        .error
        .map(|error| error.message)
        .unwrap_or_default();
}

/// Initial `state` fetch (contracts/cli.md's `lune tui` starts already
/// showing whatever is playing, not a blank pane).
async fn refresh_now_playing(cmd_client: &mut Client, app: &mut AppState) -> Result<(), ExitCode> {
    match cmd_client.request(Command::State, ClientKind::Tui).await {
        Ok(response) if response.ok => {
            app.now_playing = Some(state::now_playing_from_state(
                &response.data.unwrap_or(Value::Null),
            ));
            Ok(())
        }
        Ok(response) => {
            set_status_from_error(app, response);
            Ok(())
        }
        Err(error) => {
            eprintln!("error: tui initial state request failed: {error}");
            Err(ExitCode::from(client::EXIT_GENERIC))
        }
    }
}

/// Initial `queue.list` fetch, same reasoning as [`refresh_now_playing`].
async fn refresh_queue(cmd_client: &mut Client, app: &mut AppState) -> Result<(), ExitCode> {
    match cmd_client
        .request(Command::QueueList, ClientKind::Tui)
        .await
    {
        Ok(response) if response.ok => {
            app.queue = state::queue_rows_from_list(&response.data.unwrap_or(Value::Null));
            Ok(())
        }
        Ok(response) => {
            set_status_from_error(app, response);
            Ok(())
        }
        Err(error) => {
            eprintln!("error: tui initial queue.list request failed: {error}");
            Err(ExitCode::from(client::EXIT_GENERIC))
        }
    }
}
