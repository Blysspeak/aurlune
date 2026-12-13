//! The shell menu's live reads (`SyncRunner::liked_tracks`, `wave_batch`,
//! `stream_url`) against a wiremock Yandex: the likes list follows Yandex's
//! order and catalogues likes newer than the last sync, the wave keeps
//! rows the catalogue already has and stores new ones as `manual`, and a
//! stream URL resolves through the same download-info chain a sync uses.

use aurlune_core::catalogue::{db, tracks};
use aurlune_core::protocol::TrackSource;
use aurlune_core::sync::runner::SyncRunner;
use aurlune_core::yandex::client::YandexClient;
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCOUNT_FIXTURE: &str = include_str!("fixtures/account_status.json");
const LIKES_FIXTURE: &str = include_str!("fixtures/likes_tracks.json");
const TRACKS_FIXTURE: &str = include_str!("fixtures/tracks_batch.json");

const UID: i64 = 123_456_789;
/// `likes_tracks.json` lists these three, in this order.
const ADELEINE_ID: i64 = 108_088_677;
const MI_LOVE_ID: i64 = 153_992_687;
const DRAMA_ID: i64 = 147_905_229;

async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("temp dir for the catalogue");
    let pool = db::open(&dir.path().join("aurlune.db"))
        .await
        .expect("open catalogue db");
    (dir, pool)
}

/// The raw `tracks_batch.json` object of `id`.
fn fixture_track(id: i64) -> Value {
    let root: Value = serde_json::from_str(TRACKS_FIXTURE).expect("parse tracks_batch.json");
    root["result"]
        .as_array()
        .expect("fixture result is an array")
        .iter()
        .find(|track| track["id"] == json!(id.to_string()))
        .cloned()
        .expect("fixture has the track")
}

fn runner(pool: &SqlitePool, server: &MockServer, dirs: &tempfile::TempDir) -> SyncRunner {
    let yandex = YandexClient::with_base_url("test-token", server.uri()).expect("yandex client");
    SyncRunner::new(
        pool.clone(),
        yandex,
        "test-token".to_string(),
        dirs.path().join("music"),
        dirs.path().join("covers"),
    )
    .expect("build SyncRunner")
    .with_download_scheme("http")
    .with_cover_scheme("http")
}

async fn store(pool: &SqlitePool, raw: &Value, source: TrackSource, liked: bool) {
    tracks::upsert(pool, raw, source, liked, Utc::now())
        .await
        .expect("upsert a track");
}

#[tokio::test]
async fn liked_tracks_follow_yandex_order_and_catalogue_new_likes() {
    let (dirs, pool) = fresh_pool().await;
    let server = MockServer::start().await;

    // Already synced, liked.
    store(&pool, &fixture_track(DRAMA_ID), TrackSource::Sync, true).await;
    // Unliked locally, Yandex has not caught up: stays out of the list.
    store(&pool, &fixture_track(MI_LOVE_ID), TrackSource::Sync, false).await;
    // Liked offline, the like still waits in pending_likes: leads.
    let pending_like = json!({
        "id": "999", "title": "Pending like", "artists": [{"name": "Somebody"}],
        "albums": [{"id": 1}], "durationMs": 1000
    });
    store(&pool, &pending_like, TrackSource::Sync, true).await;
    sqlx::query(
        "INSERT INTO pending_likes (track_id, album_id, action, created_at) \
         VALUES (999, 1, 'like', '2026-12-14T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .expect("queue a pending like");
    // Liked here at the last sync, unliked in Yandex since: left out.
    let unliked_remotely = json!({
        "id": "998", "title": "Unliked in Yandex", "artists": [{"name": "Somebody"}],
        "albums": [{"id": 1}], "durationMs": 1000
    });
    store(&pool, &unliked_remotely, TrackSource::Sync, true).await;

    Mock::given(method("GET"))
        .and(path("/account/status"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ACCOUNT_FIXTURE, "application/json"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/users/{UID}/likes/tracks")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(LIKES_FIXTURE, "application/json"))
        .mount(&server)
        .await;
    // Only the like the catalogue has never seen is looked up.
    Mock::given(method("GET"))
        .and(path("/tracks"))
        .and(query_param("track-ids", "108088677:25628771"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "result": [fixture_track(ADELEINE_ID)] })),
        )
        .expect(1)
        .mount(&server)
        .await;

    let liked = runner(&pool, &server, &dirs)
        .liked_tracks()
        .await
        .expect("liked_tracks");

    let ids: Vec<i64> = liked.iter().map(|row| row.id).collect();
    assert_eq!(ids, vec![999, ADELEINE_ID, DRAMA_ID]);

    let adeleine = tracks::by_id(&pool, ADELEINE_ID)
        .await
        .expect("read back")
        .expect("the new like is catalogued");
    assert!(adeleine.liked);
    assert_eq!(adeleine.source, TrackSource::Sync);
    assert_eq!(
        adeleine.file_path, None,
        "a new like waits for the sync to download it"
    );
}

#[tokio::test]
async fn wave_batch_keeps_catalogue_rows_and_stores_new_ones_as_manual() {
    let (dirs, pool) = fresh_pool().await;
    let server = MockServer::start().await;
    store(&pool, &fixture_track(ADELEINE_ID), TrackSource::Sync, true).await;

    let mut gone = fixture_track(MI_LOVE_ID);
    gone["available"] = json!(false);
    Mock::given(method("GET"))
        .and(path("/rotor/station/user:onyourwave/tracks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": {
                "sequence": [
                    { "type": "track", "track": fixture_track(ADELEINE_ID), "liked": true },
                    { "type": "track", "track": fixture_track(DRAMA_ID), "liked": false },
                    { "type": "track", "track": gone, "liked": false }
                ],
                "batchId": "b1"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let batch = runner(&pool, &server, &dirs)
        .wave_batch()
        .await
        .expect("wave_batch");

    let ids: Vec<i64> = batch.iter().map(|row| row.id).collect();
    assert_eq!(
        ids,
        vec![ADELEINE_ID, DRAMA_ID],
        "unavailable tracks are skipped"
    );
    assert_eq!(
        batch[0].source,
        TrackSource::Sync,
        "a known row comes back as stored"
    );
    let drama = tracks::by_id(&pool, DRAMA_ID)
        .await
        .expect("read back")
        .expect("the wave track is catalogued");
    assert_eq!(drama.source, TrackSource::Manual);
    assert!(!drama.liked);
    assert_eq!(drama.file_path, None);
}

#[tokio::test]
async fn stream_url_resolves_through_download_info() {
    let (dirs, pool) = fresh_pool().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tracks/{DRAMA_ID}:40526405/download-info")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": [{
                "codec": "aac",
                "bitrateInKbps": 192,
                "downloadInfoUrl": format!("{}/download-info.xml", server.uri()),
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/download-info.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><download-info><host>{}</host>\
             <path>/audio-blob</path><ts>000</ts><region>-1</region><s>000</s></download-info>",
            server.address()
        )))
        .mount(&server)
        .await;

    let url = runner(&pool, &server, &dirs)
        .stream_url(DRAMA_ID, 40_526_405)
        .await
        .expect("stream_url");

    assert!(
        url.starts_with(&format!("http://{}/get-mp3/", server.address())),
        "unexpected url {url}"
    );
}

#[tokio::test]
async fn cache_missing_covers_fetches_only_covers_not_cached_yet() {
    let (dirs, pool) = fresh_pool().await;
    let server = MockServer::start().await;
    let covers = dirs.path().join("covers");
    std::fs::create_dir_all(&covers).expect("covers dir");
    std::fs::write(covers.join("2.jpg"), b"old").expect("an already cached cover");

    let with_cover = |id: i64| {
        json!({
            "id": id.to_string(), "title": format!("t{id}"), "artists": [{"name": "a"}],
            "albums": [{"id": 1}], "coverUri": format!("{}/covers/{id}/%%", server.address())
        })
    };
    store(&pool, &with_cover(1), TrackSource::Sync, true).await;
    store(&pool, &with_cover(2), TrackSource::Sync, true).await;
    let no_cover = json!({"id": "3", "title": "t3", "artists": [], "albums": [{"id": 1}]});
    store(&pool, &no_cover, TrackSource::Sync, true).await;

    Mock::given(method("GET"))
        .and(path("/covers/1/200x200"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"jpg".to_vec()))
        .expect(1)
        .mount(&server)
        .await;

    let rows = tracks::liked(&pool).await.expect("liked rows");
    let cached = runner(&pool, &server, &dirs)
        .cache_missing_covers(&rows)
        .await;

    assert_eq!(cached, 1);
    assert_eq!(
        std::fs::read(covers.join("1.jpg")).expect("cover 1"),
        b"jpg"
    );
    assert_eq!(
        std::fs::read(covers.join("2.jpg")).expect("cover 2"),
        b"old"
    );
}
