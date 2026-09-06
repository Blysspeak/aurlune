//! `lune tui`'s state and rendering (T036, contracts/cli.md's `lune tui`
//! row).
//!
//! Deliberately dependency-light: everything here reaches only external
//! crates (`ratatui`, `aurlune_core::protocol`, `serde_json`), never
//! `crate::` siblings. That is what lets `tests/tui_render.rs` include this
//! exact file with `#[path = "../src/tui/state.rs"] mod state;` and call
//! [`draw`] against a hand-built [`AppState`] and a real
//! `ratatui::backend::TestBackend` -- proving the same render path a live
//! session uses, without giving this binary-only crate a `lib.rs` target
//! this task's brief does not ask for (`tui/mod.rs` keeps the socket/
//! terminal wiring that only makes sense compiled once, as part of `lune`
//! itself).
//!
//! The three panes contracts/cli.md's `lune tui` row names: now-playing,
//! queue, search. [`AppState`] holds exactly what [`draw`] needs for all
//! three; `tui/mod.rs`'s event loop is the only thing that mutates it, by
//! either a control-socket response's `data` or a pushed `subscribe`
//! [`aurlune_core::protocol::Event`].

use aurlune_core::protocol::{Track, TrackSource};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph};
use serde_json::Value;

/// Which pane currently owns letter keys. `Search` is the only state where
/// typing a query must not also trigger the global playback hotkeys
/// (space/n/p/l) -- contracts/cli.md names those keys but says nothing
/// about a mode switch, so `Tab`/`Enter` (see `tui/mod.rs::handle_key`)
/// toggling this is this task's own minimal answer to "how do you type at
/// all", named here since a later task may want to revisit it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    Queue,
    Search,
}

/// Now-playing pane content. `position_ms`/`duration_ms` come from the
/// outer `state` shape, never `track.duration_ms` -- same convention
/// `commands/play.rs`'s `print_track_line` already uses, since `state`'s
/// own fields are the ones that stay fresh across seeks.
#[derive(Debug, Clone, Default)]
pub struct NowPlaying {
    pub status: String,
    pub title: String,
    pub artists: String,
    pub album: String,
    pub source: String,
    pub position_ms: i64,
    pub duration_ms: i64,
}

/// One `queue.list` row (`{items: [{position, track}]}`).
#[derive(Debug, Clone, Default)]
pub struct QueueRow {
    pub position: i64,
    pub title: String,
    pub artists: String,
}

/// One `search`/`search.yandex` result row. `id` is already the short id
/// contracts/cli.md names: a plain number locally, `y:<id>:<album>`
/// remotely -- same convention as `commands/search.rs`'s
/// `format_result_line`.
#[derive(Debug, Clone, Default)]
pub struct SearchRow {
    pub id: String,
    pub title: String,
    pub artists: String,
    pub album: String,
}

/// Everything [`draw`] reads. `tui/mod.rs` owns the only mutable copy,
/// refreshed from either a request's own response `data` (immediate, for
/// an action this client itself just took) or a pushed `subscribe` event
/// (for a change some other client caused).
#[derive(Debug, Clone, Default)]
pub struct AppState {
    pub now_playing: Option<NowPlaying>,
    pub queue: Vec<QueueRow>,
    pub search_input: String,
    pub search_results: Vec<SearchRow>,
    pub focus: Focus,
    pub status_line: String,
}

/// Builds [`NowPlaying`] from the `state` shape
/// (`aurlune-daemon/src/control.rs`'s `state_data`): shared verbatim by the
/// `state`/`play`/`pause`/`toggle`/`stop`/`next`/`prev` responses and the
/// pushed `state` event. A `track: null` (stopped, nothing queued) yields
/// an empty title rather than `None` -- `draw` still has a `status` to
/// show either way.
pub fn now_playing_from_state(data: &Value) -> NowPlaying {
    let status = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("stopped")
        .to_string();
    let position_ms = data.get("position_ms").and_then(Value::as_i64).unwrap_or(0);
    let duration_ms = data.get("duration_ms").and_then(Value::as_i64).unwrap_or(0);

    let track = match data.get("track") {
        Some(value) if !value.is_null() => value.clone(),
        _ => {
            return NowPlaying {
                status,
                position_ms,
                duration_ms,
                ..NowPlaying::default()
            };
        }
    };
    let Ok(track) = serde_json::from_value::<Track>(track) else {
        return NowPlaying {
            status,
            position_ms,
            duration_ms,
            ..NowPlaying::default()
        };
    };

    NowPlaying {
        status,
        title: track.title,
        artists: track.artists.join(", "),
        album: track.album.unwrap_or_default(),
        source: track_source_label(track.source).to_string(),
        position_ms,
        duration_ms,
    }
}

fn track_source_label(source: TrackSource) -> &'static str {
    match source {
        TrackSource::Sync => "sync",
        TrackSource::Claude => "claude",
        TrackSource::Manual => "manual",
    }
}

/// Builds queue rows from `queue.list`'s (and the pushed `queue` event's)
/// `{items: [{position, track}]}`.
pub fn queue_rows_from_list(data: &Value) -> Vec<QueueRow> {
    data.get("items")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(queue_row_from_item).collect())
        .unwrap_or_default()
}

fn queue_row_from_item(item: &Value) -> QueueRow {
    let position = item.get("position").and_then(Value::as_i64).unwrap_or(0);
    let track = item.get("track");
    let title = track
        .and_then(|track| track.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let artists = track
        .and_then(|track| track.get("artists"))
        .and_then(Value::as_array)
        .map(|artists| {
            artists
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    QueueRow {
        position,
        title,
        artists,
    }
}

/// Builds search-result rows from `search`/`search.yandex`'s `{items:
/// [track]}`, `yandex` picking the id format the same way
/// `commands/search.rs`'s `format_result_line` does.
pub fn search_rows_from(data: &Value, yandex: bool) -> Vec<SearchRow> {
    data.get("items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| search_row_from_item(item, yandex))
                .collect()
        })
        .unwrap_or_default()
}

fn search_row_from_item(item: &Value, yandex: bool) -> SearchRow {
    let id = item.get("id").and_then(Value::as_i64).unwrap_or(0);
    let title = item
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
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
    let album = item
        .get("album")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let id = if yandex {
        let album_id = item.get("album_id").and_then(Value::as_i64).unwrap_or(0);
        format!("y:{id}:{album_id}")
    } else {
        id.to_string()
    };
    SearchRow {
        id,
        title,
        artists,
        album,
    }
}

/// Renders the three panes: now-playing (top), queue (middle, gets
/// whatever height is left), search box plus its results (bottom). Pure:
/// no socket, no real terminal, just a `Frame` -- so a fake [`AppState`]
/// against `ratatui::backend::TestBackend` exercises exactly this.
pub fn draw(frame: &mut Frame<'_>, app: &AppState) {
    let area = frame.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(3),
            Constraint::Length(6),
        ])
        .split(area);

    draw_now_playing(frame, rows[0], app);
    draw_queue(frame, rows[1], app);
    draw_search(frame, rows[2], app);
}

fn pane_border_style(active: bool) -> Style {
    if active {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    }
}

fn draw_now_playing(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let block = Block::new().title("Now Playing").borders(Borders::ALL);
    let text = match &app.now_playing {
        Some(now_playing) if !now_playing.title.is_empty() => format!(
            "{} - {} ({})\n{} / {} [{}]",
            now_playing.title,
            now_playing.artists,
            now_playing.album,
            format_mmss(now_playing.position_ms),
            format_mmss(now_playing.duration_ms),
            now_playing.source,
        ),
        Some(now_playing) => format!("status: {}", now_playing.status),
        None => "connecting...".to_string(),
    };
    frame.render_widget(Paragraph::new(text).block(block), area);
}

fn draw_queue(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let active = app.focus == Focus::Queue;
    let block = Block::new()
        .title(format!("Queue ({})", app.queue.len()))
        .borders(Borders::ALL)
        .border_style(pane_border_style(active));
    if app.queue.is_empty() {
        frame.render_widget(Paragraph::new("empty").block(block), area);
        return;
    }
    let items: Vec<ListItem<'_>> = app
        .queue
        .iter()
        .map(|row| ListItem::new(format!("{}: {} - {}", row.position, row.title, row.artists)))
        .collect();
    frame.render_widget(List::new(items).block(block), area);
}

fn draw_search(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let active = app.focus == Focus::Search;
    let title = if active { "Search [typing]" } else { "Search" };
    let block = Block::new()
        .title(title)
        .borders(Borders::ALL)
        .border_style(pane_border_style(active));

    let mut lines = vec![format!("> {}", app.search_input)];
    for row in &app.search_results {
        lines.push(format!(
            "{}  {} - {} ({})",
            row.id, row.title, row.artists, row.album
        ));
    }
    if !app.status_line.is_empty() {
        lines.push(app.status_line.clone());
    }
    frame.render_widget(Paragraph::new(lines.join("\n")).block(block), area);
}

/// `mm:ss`, floor-truncated from milliseconds; matches
/// `commands/play.rs`'s `format_mmss` (small, deliberate duplication --
/// that one lives in a module this file must not depend on, see this
/// file's top doc).
fn format_mmss(ms: i64) -> String {
    let total_secs = ms.max(0) / 1000;
    format!("{}:{:02}", total_secs / 60, total_secs % 60)
}
