//! Proof for FIX-SEARCH: `search_tracks` against a real-shaped `/search`
//! response that repeats the `albums` key twice inside one track object
//! (T033's live-smoke finding, `au search "duplicate field albums"`).
//!
//! `tests/fixtures/search.json` now carries that duplicate for real (a
//! second, byte-identical `"albums": [...]` block was added right after
//! the first inside the one track object) -- confirmed to reproduce
//! serde's `Error("duplicate field \`albums\`", ...)` against the old
//! derived `Deserialize` before `models.rs`'s `FullTrack` custom impl
//! landed. `set_body_raw` (not `set_body_json`) is required here: building
//! a response body through `serde_json::json!`/`Value` would silently
//! dedupe the repeated key before it ever hit the wire, defeating the
//! whole point of this test.
//!
//! This exercises the same path the daemon's `search.yandex` control
//! command uses (`sync/runner.rs::search` -> `yandex::search::search_tracks`
//! -> `yandex::models::SearchResponse`), not a raw-`Value` workaround
//! local to this test.

use aurlune_core::yandex::client::YandexClient;
use aurlune_core::yandex::search::search_tracks;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SEARCH_FIXTURE: &str = include_str!("fixtures/search.json");

#[tokio::test]
async fn search_tracks_parses_a_response_with_a_repeated_albums_key() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SEARCH_FIXTURE, "application/json"))
        .expect(1)
        .mount(&server)
        .await;

    let client = YandexClient::with_base_url("test-token", server.uri())
        .expect("build YandexClient against the local mock server");

    let results = search_tracks(&client, "noize mc", 5)
        .await
        .expect("search_tracks should tolerate the response's repeated albums key");

    assert_eq!(results.len(), 1);
    let track = &results[0];
    assert_eq!(track.id, 40_053_650);
    assert_eq!(track.title, "Выдыхай");
    assert_eq!(track.artists[0].name, "Noize MC");
    assert_eq!(track.content_warning.as_deref(), Some("explicit"));

    // The two repeated `albums` occurrences are byte-identical in the
    // fixture, so last-wins still leaves exactly one album with the
    // expected fields -- proving the duplicate collapsed rather than
    // silently doubling the array or getting dropped.
    assert_eq!(track.albums.len(), 1);
    assert_eq!(track.albums[0].id, 25_433_372);
    assert_eq!(track.albums[0].genre.as_deref(), Some("rusrap"));
    assert_eq!(track.albums[0].year, Some(2008));
}
