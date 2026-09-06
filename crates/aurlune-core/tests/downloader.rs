//! Proof for T018: `sync::downloader` against a `wiremock` server -- happy
//! path (stream, atomic rename, cover cache, `mark_downloaded`), a stale
//! `.part` left from a crash is discarded rather than appended to, and an
//! over-budget plan refuses without writing anything.

use aurlune_core::catalogue::{db, settings, tracks};
use aurlune_core::protocol::TrackSource;
use aurlune_core::sync::downloader::{DownloadItem, DownloadOutcome, Downloader};
use chrono::Utc;
use serde_json::Value;
use sqlx::SqlitePool;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TRACKS_FIXTURE: &str = include_str!("fixtures/tracks_batch.json");

/// `tests/fixtures/README.md`'s "Adeleine" entry: artist "Champs", album
/// "Ride The Morning Glass".
const ADELEINE_ID: i64 = 108_088_677;

const AUDIO_BYTES: &[u8] = b"FAKE-AUDIO-BYTES-FOR-DOWNLOADER-TEST";
const COVER_BYTES: &[u8] = b"FAKE-COVER-JPEG-BYTES";

/// A freshly migrated temp catalogue DB, seeded with the Adeleine fixture
/// track (`source = Sync, liked = true`) so `mark_downloaded` has a row to
/// update.
async fn seeded_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("create temp dir for catalogue db");
    let db_path = dir.path().join("aurlune.db");
    let pool = db::open(&db_path).await.expect("open catalogue db");

    let root: Value = serde_json::from_str(TRACKS_FIXTURE).expect("parse tracks_batch.json");
    let items = root["result"].as_array().expect("fixture result is array");
    tracks::upsert(&pool, &items[0], TrackSource::Sync, true, Utc::now())
        .await
        .expect("seed Adeleine");

    (dir, pool)
}

/// A [`DownloadItem`] for the seeded Adeleine track, pointed at `server`'s
/// `/audio` and `/covers/%%` endpoints.
fn adeleine_item(server: &MockServer) -> DownloadItem {
    DownloadItem {
        track_id: ADELEINE_ID,
        artist: "Champs".to_string(),
        album: Some("Ride The Morning Glass".to_string()),
        track_number: Some(1),
        title: "Adeleine".to_string(),
        ext: "m4a".to_string(),
        direct_url: format!("{}/audio", server.uri()),
        codec: "aac".to_string(),
        bitrate_kbps: 192,
        cover_uri: Some(format!("{}/covers/%%", server.address())),
    }
}

/// A downloader over `pool`, writing into fresh `collection` / `covers`
/// tempdirs, with cover fetches redirected to plain HTTP (wiremock has no
/// TLS listener, see the module doc in `sync/downloader.rs`).
fn downloader_for(
    pool: &SqlitePool,
    collection_root: &std::path::Path,
    covers_dir: &std::path::Path,
) -> Downloader {
    Downloader::new(
        pool.clone(),
        collection_root.to_path_buf(),
        covers_dir.to_path_buf(),
    )
    .expect("build downloader")
}

#[tokio::test]
async fn happy_path_streams_renames_caches_cover_and_marks_downloaded() {
    let (_db_dir, pool) = seeded_pool().await;
    let collection_dir = tempfile::tempdir().expect("collection tempdir");
    let covers_dir = tempfile::tempdir().expect("covers tempdir");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/audio"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(AUDIO_BYTES))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/covers/200x200"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(COVER_BYTES))
        .expect(1)
        .mount(&server)
        .await;

    // `cover_uri` above has no scheme (mirrors the real Yandex coverUri
    // shape); route it to plain HTTP since wiremock has no TLS listener.
    let downloader =
        downloader_for(&pool, collection_dir.path(), covers_dir.path()).with_cover_scheme("http");

    let item = adeleine_item(&server);
    let now = Utc::now();
    let outcome = downloader
        .fetch_one(&item, now)
        .await
        .expect("happy path fetch_one must succeed");

    let (file_path, size_bytes) = match outcome {
        DownloadOutcome::Downloaded {
            track_id,
            file_path,
            size_bytes,
        } => {
            assert_eq!(track_id, ADELEINE_ID);
            (file_path, size_bytes)
        }
        other => panic!("expected Downloaded, got {other:?}"),
    };

    assert_eq!(size_bytes, AUDIO_BYTES.len() as u64);
    assert_eq!(
        file_path,
        std::path::PathBuf::from("Champs")
            .join("Ride The Morning Glass")
            .join("01 Adeleine.m4a")
    );

    let absolute = collection_dir.path().join(&file_path);
    let on_disk = tokio::fs::read(&absolute)
        .await
        .expect("downloaded file must exist");
    assert_eq!(
        on_disk, AUDIO_BYTES,
        "final file holds exactly the served bytes"
    );
    assert!(
        !part_path_for(&absolute).exists(),
        ".part must be gone after the atomic rename"
    );

    let cover_path = covers_dir.path().join(format!("{ADELEINE_ID}.jpg"));
    let cover_on_disk = tokio::fs::read(&cover_path)
        .await
        .expect("cover file must exist");
    assert_eq!(cover_on_disk, COVER_BYTES);

    let row = tracks::by_id(&pool, ADELEINE_ID)
        .await
        .expect("by_id")
        .expect("row must exist");
    assert_eq!(row.file_path.as_deref(), file_path.to_str());
    assert_eq!(row.codec.as_deref(), Some("aac"));
    assert_eq!(row.bitrate_kbps, Some(192));
    assert_eq!(row.size_bytes, Some(AUDIO_BYTES.len() as i64));
    assert!(row.downloaded_at.is_some());
}

#[tokio::test]
async fn stale_part_file_from_a_crash_is_discarded_not_appended_to() {
    let (_db_dir, pool) = seeded_pool().await;
    let collection_dir = tempfile::tempdir().expect("collection tempdir");
    let covers_dir = tempfile::tempdir().expect("covers tempdir");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/audio"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(AUDIO_BYTES))
        .mount(&server)
        .await;
    // No cover this time: prove the crash-leftover scenario in isolation.

    let mut item = adeleine_item(&server);
    item.cover_uri = None;

    let relative = std::path::PathBuf::from("Champs")
        .join("Ride The Morning Glass")
        .join("01 Adeleine.m4a");
    let absolute = collection_dir.path().join(&relative);
    tokio::fs::create_dir_all(absolute.parent().unwrap())
        .await
        .expect("create parent dirs ahead of the stale .part");
    let stale_part = part_path_for(&absolute);
    tokio::fs::write(
        &stale_part,
        b"GARBAGE-LEFT-BEHIND-BY-A-CRASH-XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
    )
    .await
    .expect("write stale .part");

    let downloader = downloader_for(&pool, collection_dir.path(), covers_dir.path());
    let outcome = downloader
        .fetch_one(&item, Utc::now())
        .await
        .expect("fetch_one must succeed despite the stale .part");

    match outcome {
        DownloadOutcome::Downloaded { size_bytes, .. } => {
            assert_eq!(size_bytes, AUDIO_BYTES.len() as u64);
        }
        other => panic!("expected Downloaded, got {other:?}"),
    }

    let on_disk = tokio::fs::read(&absolute)
        .await
        .expect("final file must exist");
    assert_eq!(
        on_disk, AUDIO_BYTES,
        "stale .part content must be discarded, not prepended to the fresh bytes"
    );
    assert!(!stale_part.exists(), ".part must not survive the rename");
}

#[tokio::test]
async fn over_budget_plan_refuses_and_writes_nothing() {
    let (_db_dir, pool) = seeded_pool().await;
    let collection_dir = tempfile::tempdir().expect("collection tempdir");
    let covers_dir = tempfile::tempdir().expect("covers tempdir");

    // Catalogue currently has 0 bytes used (Adeleine has no size_bytes
    // yet); a 5-byte budget leaves exactly 5 bytes free, far below the
    // audio body below.
    settings::set_budget_bytes(&pool, 5)
        .await
        .expect("set a tiny budget");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/audio"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(AUDIO_BYTES))
        .mount(&server)
        .await;

    let downloader = downloader_for(&pool, collection_dir.path(), covers_dir.path());
    let item = adeleine_item(&server);

    let outcome = downloader
        .fetch_one(&item, Utc::now())
        .await
        .expect("over-budget must be a normal Ok outcome, not an error");

    match outcome {
        DownloadOutcome::OverBudget { need, free } => {
            assert_eq!(free, 5, "free must equal budget_bytes minus 0 used");
            assert!(
                need > free,
                "need must exceed free for this to be over budget"
            );
        }
        other => panic!("expected OverBudget, got {other:?}"),
    }

    let relative = std::path::PathBuf::from("Champs")
        .join("Ride The Morning Glass")
        .join("01 Adeleine.m4a");
    let absolute = collection_dir.path().join(&relative);
    assert!(
        !absolute.exists(),
        "over-budget must not write the final file"
    );
    assert!(
        !part_path_for(&absolute).exists(),
        "over-budget must not write a .part file either"
    );

    let row = tracks::by_id(&pool, ADELEINE_ID)
        .await
        .expect("by_id")
        .expect("row must exist");
    assert!(row.file_path.is_none(), "mark_downloaded must never run");
}

/// Mirrors `sync::downloader`'s private `part_path_for`: `<path>.part`.
fn part_path_for(absolute: &std::path::Path) -> std::path::PathBuf {
    let mut with_suffix = absolute.as_os_str().to_owned();
    with_suffix.push(".part");
    std::path::PathBuf::from(with_suffix)
}
