//! Remote track search against the Yandex Music API.
//!
//! research.md R1: `GET /search?text=&type=track&page=0&page-size=<limit>`
//! -> `result.tracks.results[]`. This module is the one place that builds
//! that query and decodes the response into [`FullTrack`]s; callers
//! (`sync/runner.rs::search`, in turn `aurlune-daemon`'s `control.rs`
//! `search.yandex` dispatch) never build the query string themselves.
//!
//! Known landmine for a future live smoke test (recorded by T033's
//! executor against the real API, not reproducible against a `wiremock`
//! fixture): a real `/search` response has been observed to repeat the
//! `albums` key twice inside one track object, which trips a "duplicate
//! field" error decoding straight into [`FullTrack`] via `serde_json`.
//! `search_tracks` below decodes through the typed
//! [`crate::yandex::models::SearchResponse`] like every other typed
//! endpoint in this crate, matching production's `GET /tracks` batch
//! decode; the live-only workaround (decode as a raw `serde_json::Value`
//! first) belongs to whichever task adds a `--ignored` live smoke for
//! `search.yandex`, not to this offline-tested module.

use crate::yandex::client::{ClientError, YandexClient};
use crate::yandex::models::{FullTrack, SearchResponse};

/// `GET /search?text=<text>&type=track&page=0&page-size=<limit>`, returning
/// a flat `Vec<FullTrack>` rather than the raw envelope: nothing downstream
/// needs `result.tracks.total`/`per_page`, and Yandex omits `tracks`
/// entirely (not an empty object) on a query with zero track hits, so that
/// case folds into an empty vec here instead of every caller re-deriving
/// the same `Option` handling.
pub async fn search_tracks(
    client: &YandexClient,
    text: &str,
    limit: u32,
) -> Result<Vec<FullTrack>, ClientError> {
    let limit_text = limit.to_string();
    let query: [(&str, &str); 4] = [
        ("text", text),
        ("type", "track"),
        ("page", "0"),
        ("page-size", &limit_text),
    ];
    let response: SearchResponse = client.get_json("/search", &query).await?;
    Ok(response
        .result
        .tracks
        .map(|tracks| tracks.results)
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn search_tracks_decodes_results_and_builds_the_right_query() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param("text", "kaleo"))
            .and(query_param("type", "track"))
            .and(query_param("page", "0"))
            .and(query_param("page-size", "5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "type": "track",
                    "text": "kaleo",
                    "tracks": {
                        "total": 1,
                        "perPage": 20,
                        "results": [{
                            "id": 108088677,
                            "title": "Way Down We Go",
                            "artists": [{"id": 1, "name": "KALEO"}],
                            "albums": [{
                                "id": 25628771,
                                "title": "A/B",
                                "genre": "indie",
                                "year": 2016,
                            }],
                            "durationMs": 254000,
                            "lyricsAvailable": true,
                        }],
                    },
                },
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = YandexClient::with_base_url("test-token", server.uri())
            .expect("build YandexClient against the local mock server");
        let results = search_tracks(&client, "kaleo", 5)
            .await
            .expect("search_tracks");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, 108088677);
        assert_eq!(results[0].title, "Way Down We Go");
        assert_eq!(results[0].artists[0].name, "KALEO");
        assert_eq!(results[0].albums[0].id, 25628771);
    }

    #[tokio::test]
    async fn search_tracks_treats_a_missing_tracks_field_as_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": { "type": "track", "text": "zzz-no-hits" },
            })))
            .mount(&server)
            .await;

        let client = YandexClient::with_base_url("test-token", server.uri())
            .expect("build YandexClient against the local mock server");
        let results = search_tracks(&client, "zzz-no-hits", 20)
            .await
            .expect("search_tracks");
        assert!(results.is_empty());
    }
}
