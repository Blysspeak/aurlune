//! Proof for T019: `sync::runner::SyncRunner::run` end to end against
//! `wiremock`, over the same fixtures `sync/planner.rs` (T017) and
//! `sync/downloader.rs` (T018) use -- account -> likes -> batched
//! `/tracks` metadata -> download-info -> XML ticket -> direct download --
//! writing into a tempdir collection root. Asserts 3 files at the layout
//! paths after the first run, and `new_count == 0` on a second run over
//! the identical fixtures (SC-001: a stable sync is idempotent).

use std::path::PathBuf;

use aurlune_core::catalogue::{db, tracks};
use aurlune_core::protocol::LangClass;
use aurlune_core::sync::runner::{SyncOutcome, SyncRunner, Trigger};
use aurlune_core::yandex::client::YandexClient;
use serde_json::Value;
use sqlx::SqlitePool;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCOUNT_FIXTURE: &str = include_str!("fixtures/account_status.json");
const LIKES_FIXTURE: &str = include_str!("fixtures/likes_tracks.json");
const TRACKS_FIXTURE: &str = include_str!("fixtures/tracks_batch.json");

/// `likes_tracks.json`/`account_status.json`'s redacted account id
/// (`fixtures/README.md`).
const UID: i64 = 123_456_789;

const AUDIO_BYTES: &[u8] = b"FAKE-AUDIO-BYTES-FOR-SYNC-RUNNER-TEST";
const COVER_BYTES: &[u8] = b"FAKE-COVER-BYTES-FOR-SYNC-RUNNER-TEST";

/// Track ids from `tests/fixtures/README.md`'s "Track selection" table.
const ADELEINE_ID: i64 = 108_088_677;
const MI_LOVE_ID: i64 = 153_992_687;
const DRAMA_ID: i64 = 147_905_229;

/// A freshly migrated, empty temp catalogue DB.
async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("create temp dir for catalogue db");
    let db_path = dir.path().join("aurlune.db");
    let pool = db::open(&db_path).await.expect("open catalogue db");
    (dir, pool)
}

/// `tracks_batch.json`'s 3 fixture tracks (`fixtures/README.md`'s
/// Adeleine/MI LOVE/драма), with each top-level `coverUri` rewritten to
/// point at `server` instead of the real Yandex CDN host the fixture
/// carries verbatim -- this test must never let the daemon's cover fetch
/// reach the real network.
fn tracks_batch_body(server: &MockServer) -> Value {
    let mut root: Value = serde_json::from_str(TRACKS_FIXTURE).expect("parse tracks_batch.json");
    let items = root["result"]
        .as_array_mut()
        .expect("fixture result is an array");
    for item in items.iter_mut() {
        let id = item["id"]
            .as_str()
            .expect("fixture track id is a JSON string")
            .to_string();
        item["coverUri"] = Value::String(format!("{}/covers/{id}/%%", server.address()));
    }
    root
}

/// A synthetic `download-info` XML ticket (same shape as
/// `fixtures/download_info.xml`) whose `<host>` is `server`'s own address,
/// so `DownloadTicket::direct_url_with_scheme("http")` resolves to a URL
/// this same wiremock server can answer instead of a real Yandex CDN host.
fn download_info_xml(server: &MockServer) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><download-info><host>{}</host>\
         <path>/audio-blob</path><ts>000</ts><region>-1</region><s>000</s></download-info>",
        server.address()
    )
}

/// Mounts every route one sync run needs: account, likes, batched
/// metadata, download-info, its XML ticket, the resulting audio, and
/// cover art. `.expect(3)` on the per-track routes: they must fire
/// exactly once per fixture track on the first run and not at all on a
/// second run over an unchanged likes list.
async fn mount_all_routes(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/account/status"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ACCOUNT_FIXTURE, "application/json"))
        .expect(2)
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path(format!("/users/{UID}/likes/tracks")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(LIKES_FIXTURE, "application/json"))
        .expect(2)
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path("/tracks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tracks_batch_body(server)))
        .expect(1)
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(r"^/tracks/\d+:\d+/download-info$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "result": [{
                "codec": "aac",
                "bitrateInKbps": 192,
                "downloadInfoUrl": format!("{}/download-info.xml", server.uri()),
            }]
        })))
        .expect(3)
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path("/download-info.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(download_info_xml(server)))
        .expect(3)
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(r"^/get-mp3/"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(AUDIO_BYTES))
        .expect(3)
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(r"^/covers/"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(COVER_BYTES))
        .expect(3)
        .mount(server)
        .await;
}

#[tokio::test]
async fn full_run_downloads_three_fixture_tracks_then_a_second_run_finds_nothing_new() {
    let (_db_dir, pool) = fresh_pool().await;
    let collection_dir = tempfile::tempdir().expect("collection tempdir");
    let covers_dir = tempfile::tempdir().expect("covers tempdir");

    let server = MockServer::start().await;
    mount_all_routes(&server).await;

    let yandex =
        YandexClient::with_base_url("test-token", server.uri()).expect("build YandexClient");
    let runner = SyncRunner::new(
        pool.clone(),
        yandex,
        "test-token".to_string(),
        collection_dir.path().to_path_buf(),
        covers_dir.path().to_path_buf(),
    )
    .expect("build SyncRunner")
    .with_download_scheme("http")
    .with_cover_scheme("http");

    let first = runner
        .run(Trigger::Manual)
        .await
        .expect("first sync run must not hard-fail");
    assert_eq!(
        first.outcome,
        SyncOutcome::Ok,
        "first run must fully succeed: {first:?}"
    );
    assert_eq!(first.new_count, 3);
    assert_eq!(first.unliked_count, 0);
    assert_eq!(first.failed_count, 0);
    assert_eq!(first.bytes_added, (AUDIO_BYTES.len() * 3) as u64);
    assert!(first.error.is_none());
    assert!(first.finished_at >= first.started_at);

    // Acceptance criterion for the FR-013-on-sync bug: the sync path itself
    // (not a separate `lang.recompute` call, which this test never makes)
    // must classify each track as it is written. MI LOVE and драма each
    // carry an FR-013 signal (Cyrillic artist name + rusrap genre; Cyrillic
    // title, `fixtures/README.md`'s "Track selection" table) and must come
    // out `ru`; Adeleine has no such signal and must stay `other`.
    let adeleine = tracks::by_id(&pool, ADELEINE_ID)
        .await
        .expect("by_id Adeleine")
        .expect("Adeleine row present after sync");
    assert_eq!(adeleine.lang_class, LangClass::Other);
    let mi_love = tracks::by_id(&pool, MI_LOVE_ID)
        .await
        .expect("by_id MI LOVE")
        .expect("MI LOVE row present after sync");
    assert_eq!(mi_love.lang_class, LangClass::Ru);
    let drama = tracks::by_id(&pool, DRAMA_ID)
        .await
        .expect("by_id драма")
        .expect("драма row present after sync");
    assert_eq!(drama.lang_class, LangClass::Ru);

    // fixtures/README.md's trackPosition.index per track: Adeleine 6,
    // MI LOVE 8, драма 1.
    let expected_paths = [
        PathBuf::from("Champs")
            .join("Ride The Morning Glass")
            .join("06 Adeleine.m4a"),
        PathBuf::from("Эндшпиль, TumaniYO")
            .join("CHAMPION SOUND")
            .join("08 MI LOVE.m4a"),
        PathBuf::from("UNIK").join("драма").join("01 драма.m4a"),
    ];
    for relative in &expected_paths {
        let absolute = collection_dir.path().join(relative);
        let bytes = tokio::fs::read(&absolute)
            .await
            .unwrap_or_else(|error| panic!("expected downloaded file at {absolute:?}: {error}"));
        assert_eq!(
            bytes, AUDIO_BYTES,
            "{absolute:?} must hold the served audio bytes"
        );
    }

    let second = runner
        .run(Trigger::Manual)
        .await
        .expect("second sync run must not hard-fail");
    assert_eq!(second.outcome, SyncOutcome::Ok);
    assert_eq!(
        second.new_count, 0,
        "second run over the unchanged likes list must find nothing new"
    );
    assert_eq!(second.unliked_count, 0);
    assert_eq!(second.failed_count, 0);
    assert_eq!(second.bytes_added, 0);
}
