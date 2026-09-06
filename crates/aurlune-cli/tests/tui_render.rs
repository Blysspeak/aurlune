//! Proof for T036: `crates/aurlune-cli/src/tui/`'s pure render path
//! (`state::draw`), driven directly rather than through the compiled
//! `lune` binary -- a `ratatui::backend::TestBackend` render is only
//! observable by calling into the render function itself, which a
//! subprocess-and-fake-socket test (the pattern every other
//! `crates/aurlune-cli/tests/*.rs` file uses) cannot do.
//!
//! `tui/state.rs` is written with no `crate::`-relative imports precisely
//! so this file can include the exact same source with
//! `#[path = "../src/tui/state.rs"]` and exercise it as a standalone
//! module, without giving this binary-only crate a `lib.rs` target (see
//! that file's top doc). Every helper `tui/mod.rs` calls
//! (`now_playing_from_state`, `queue_rows_from_list`, `search_rows_from`)
//! is also exercised at least once below, and both `Focus` variants are
//! constructed -- otherwise this second compilation of the same file
//! would flag them as dead code under `cargo clippy --all-targets -D
//! warnings` (nothing in *this* crate would call them, unlike the real
//! `lune` binary where `tui/mod.rs` does).

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

#[path = "../src/tui/state.rs"]
mod state;

use state::{AppState, Focus, NowPlaying, QueueRow, SearchRow};

fn sample_app(focus: Focus) -> AppState {
    AppState {
        now_playing: Some(NowPlaying {
            status: "playing".to_string(),
            title: "Test Track".to_string(),
            artists: "Test Artist".to_string(),
            album: "Test Album".to_string(),
            source: "sync".to_string(),
            position_ms: 61_000,
            duration_ms: 200_000,
        }),
        queue: vec![QueueRow {
            position: 0,
            title: "Queued Song".to_string(),
            artists: "Someone".to_string(),
        }],
        search_input: "kaleo".to_string(),
        search_results: vec![SearchRow {
            id: "42".to_string(),
            title: "A Result".to_string(),
            artists: "Result Artist".to_string(),
            album: "Result Album".to_string(),
        }],
        focus,
        status_line: String::new(),
    }
}

fn rendered_text(app: &AppState) -> String {
    let backend = TestBackend::new(60, 20);
    let mut terminal = Terminal::new(backend).expect("construct terminal over TestBackend");
    terminal
        .draw(|frame| state::draw(frame, app))
        .expect("draw one frame");
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[test]
fn renders_three_panes_and_playing_title() {
    let app = sample_app(Focus::Queue);
    let rendered = rendered_text(&app);

    assert!(
        rendered.contains("Now Playing"),
        "missing now-playing pane title: {rendered}"
    );
    assert!(
        rendered.contains("Queue"),
        "missing queue pane title: {rendered}"
    );
    assert!(
        rendered.contains("Search"),
        "missing search pane title: {rendered}"
    );
    assert!(
        rendered.contains("Test Track"),
        "missing the playing track's title: {rendered}"
    );
    assert!(
        rendered.contains("Queued Song"),
        "missing the queued track: {rendered}"
    );
}

#[test]
fn search_focus_marks_the_search_pane_and_steals_letters() {
    let app = sample_app(Focus::Search);
    let rendered = rendered_text(&app);

    assert!(
        rendered.contains("[typing]"),
        "search focus must be visible in the pane title: {rendered}"
    );
}

#[test]
fn now_playing_from_state_parses_a_playing_track() {
    let data = json!({
        "status": "playing",
        "position_ms": 5_000,
        "duration_ms": 180_000,
        "track": {
            "id": 1,
            "album_id": 2,
            "title": "Parsed Title",
            "artists": ["Parsed Artist"],
            "album": "Parsed Album",
            "genre": "rock",
            "year": 2020,
            "duration_ms": 180_000,
            "explicit": false,
            "has_lyrics": false,
            "lang": "other",
            "liked": true,
            "source": "sync",
            "file_present": true,
            "cover_path": null,
        },
    });

    let now_playing = state::now_playing_from_state(&data);

    assert_eq!(now_playing.status, "playing");
    assert_eq!(now_playing.title, "Parsed Title");
    assert_eq!(now_playing.artists, "Parsed Artist");
    assert_eq!(now_playing.album, "Parsed Album");
    assert_eq!(now_playing.source, "sync");
    assert_eq!(now_playing.position_ms, 5_000);
    assert_eq!(now_playing.duration_ms, 180_000);
}

#[test]
fn now_playing_from_state_handles_a_stopped_state_with_no_track() {
    let data = json!({
        "status": "stopped",
        "position_ms": 0,
        "duration_ms": 0,
        "track": null,
    });

    let now_playing = state::now_playing_from_state(&data);

    assert_eq!(now_playing.status, "stopped");
    assert!(now_playing.title.is_empty());
}

#[test]
fn queue_rows_from_list_parses_items() {
    let data = json!({
        "items": [
            {
                "position": 0,
                "track": { "title": "First", "artists": ["A", "B"] },
            },
            {
                "position": 1,
                "track": { "title": "Second", "artists": [] },
            },
        ],
    });

    let rows = state::queue_rows_from_list(&data);

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].position, 0);
    assert_eq!(rows[0].title, "First");
    assert_eq!(rows[0].artists, "A, B");
    assert_eq!(rows[1].position, 1);
    assert_eq!(rows[1].title, "Second");
    assert_eq!(rows[1].artists, "");
}

#[test]
fn search_rows_from_formats_local_and_yandex_short_ids() {
    let data = json!({
        "items": [
            { "id": 108_088_677, "album_id": 12345, "title": "A Song", "artists": ["Kaleo"], "album": "An Album" },
        ],
    });

    let local = state::search_rows_from(&data, false);
    assert_eq!(local.len(), 1);
    assert_eq!(local[0].id, "108088677");
    assert_eq!(local[0].title, "A Song");
    assert_eq!(local[0].artists, "Kaleo");
    assert_eq!(local[0].album, "An Album");

    let remote = state::search_rows_from(&data, true);
    assert_eq!(remote[0].id, "y:108088677:12345");
}
