//! Proof for T009: upsert the 3 fixture tracks from
//! `tests/fixtures/tracks_batch.json` and exercise every `tracks.rs` query.

use std::collections::HashSet;

use aurlune_core::catalogue::{db, tracks};
use aurlune_core::protocol::{LangClass, TrackSource};
use chrono::Utc;
use serde_json::Value;
use sqlx::SqlitePool;
use tracks::{PoolFilter, TracksError};

const FIXTURE: &str = include_str!("fixtures/tracks_batch.json");

/// Track ids from `tests/fixtures/README.md`'s "Track selection" table.
const ADELEINE_ID: i64 = 108_088_677;
const MI_LOVE_ID: i64 = 153_992_687;
const DRAMA_ID: i64 = 147_905_229;
const MISSING_ID: i64 = 1;

async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("create temp dir for catalogue db");
    let db_path = dir.path().join("aurlune.db");
    let pool = db::open(&db_path).await.expect("open catalogue db");
    (dir, pool)
}

/// The 3 fixture track JSON objects, in file order: Adeleine, MI LOVE, драма.
fn fixture_tracks() -> Vec<Value> {
    let root: Value = serde_json::from_str(FIXTURE).expect("parse tracks_batch.json");
    root["result"]
        .as_array()
        .expect("fixture result is an array")
        .clone()
}

#[tokio::test]
async fn upsert_inserts_all_three_fixture_tracks_with_expected_fields() {
    let (_dir, pool) = fresh_pool().await;
    let items = fixture_tracks();
    let now = Utc::now();

    let adeleine = tracks::upsert(&pool, &items[0], TrackSource::Sync, true, now)
        .await
        .expect("upsert Adeleine");
    assert_eq!(adeleine.id, ADELEINE_ID);
    assert_eq!(adeleine.title, "Adeleine");
    assert_eq!(adeleine.artists, vec!["Champs".to_string()]);
    assert_eq!(adeleine.album.as_deref(), Some("Ride The Morning Glass"));
    assert_eq!(adeleine.genre.as_deref(), Some("alternative"));
    assert_eq!(adeleine.year, Some(2023));
    assert!(adeleine.explicit, "album has contentWarning: explicit");
    assert!(!adeleine.has_lyrics, "fixture lyricsAvailable is false");
    assert_eq!(
        adeleine.lang_class,
        LangClass::Other,
        "default before recompute"
    );
    assert_eq!(adeleine.lang_override, None);
    assert!(adeleine.liked);
    assert_eq!(adeleine.source, TrackSource::Sync);
    assert_eq!(adeleine.file_path, None, "not downloaded yet");

    let mi_love = tracks::upsert(&pool, &items[1], TrackSource::Sync, true, now)
        .await
        .expect("upsert MI LOVE");
    assert_eq!(mi_love.id, MI_LOVE_ID);
    assert_eq!(mi_love.title, "MI LOVE");
    assert_eq!(
        mi_love.artists,
        vec!["Эндшпиль".to_string(), "TumaniYO".to_string()]
    );
    assert_eq!(mi_love.album.as_deref(), Some("CHAMPION SOUND"));
    assert_eq!(mi_love.genre.as_deref(), Some("rusrap"));
    assert_eq!(mi_love.year, Some(2026));
    assert!(mi_love.explicit);
    assert!(mi_love.liked);
    assert_eq!(mi_love.source, TrackSource::Sync);

    // Claude-added: downloaded from the start, liked=0 until an explicit like
    // (data-model.md state transitions).
    let drama = tracks::upsert(&pool, &items[2], TrackSource::Claude, false, now)
        .await
        .expect("upsert драма");
    assert_eq!(drama.id, DRAMA_ID);
    assert_eq!(drama.title, "драма");
    assert_eq!(drama.artists, vec!["UNIK".to_string()]);
    assert_eq!(drama.album.as_deref(), Some("драма"));
    assert_eq!(drama.genre.as_deref(), Some("rap"));
    assert_eq!(drama.year, Some(2026));
    assert!(!drama.explicit, "no contentWarning field on this album");
    assert!(!drama.liked);
    assert_eq!(drama.source, TrackSource::Claude);
}

#[tokio::test]
async fn upsert_is_idempotent_and_refreshes_metadata_without_touching_added_at() {
    let (_dir, pool) = fresh_pool().await;
    let items = fixture_tracks();
    let first = tracks::upsert(&pool, &items[0], TrackSource::Sync, true, Utc::now())
        .await
        .expect("first upsert");

    // Re-run with a different `now` and a tweaked title, as a second sync
    // pass over the same remote object would.
    let mut retitled = items[0].clone();
    retitled["title"] = Value::String("Adeleine (Remaster)".to_string());
    let second = tracks::upsert(&pool, &retitled, TrackSource::Sync, true, Utc::now())
        .await
        .expect("second upsert");

    assert_eq!(second.id, first.id);
    assert_eq!(second.title, "Adeleine (Remaster)", "metadata refreshed");
    assert_eq!(second.added_at, first.added_at, "added_at is insert-only");
    assert_eq!(second.liked_at, first.liked_at, "liked_at is insert-only");
    assert_eq!(second.source, first.source, "source is insert-only");

    let by_query = tracks::by_id(&pool, first.id)
        .await
        .expect("by_id after re-upsert")
        .expect("row still present");
    assert_eq!(by_query.title, "Adeleine (Remaster)");
}

#[tokio::test]
async fn by_id_returns_none_for_unknown_track() {
    let (_dir, pool) = fresh_pool().await;
    let found = tracks::by_id(&pool, MISSING_ID).await.expect("by_id query");
    assert_eq!(found, None);
}

#[tokio::test]
async fn mark_downloaded_sets_file_fields_and_rejects_unknown_id() {
    let (_dir, pool) = fresh_pool().await;
    let items = fixture_tracks();
    tracks::upsert(&pool, &items[0], TrackSource::Sync, true, Utc::now())
        .await
        .expect("upsert Adeleine");

    let downloaded_at = Utc::now();
    tracks::mark_downloaded(
        &pool,
        ADELEINE_ID,
        "Champs/Ride The Morning Glass/06 Adeleine.m4a",
        "aac",
        192,
        4_500_000,
        downloaded_at,
    )
    .await
    .expect("mark_downloaded");

    let row = tracks::by_id(&pool, ADELEINE_ID)
        .await
        .expect("by_id")
        .expect("row present");
    assert_eq!(
        row.file_path.as_deref(),
        Some("Champs/Ride The Morning Glass/06 Adeleine.m4a")
    );
    assert_eq!(row.codec.as_deref(), Some("aac"));
    assert_eq!(row.bitrate_kbps, Some(192));
    assert_eq!(row.size_bytes, Some(4_500_000));
    assert!(row.downloaded_at.is_some());

    let err = tracks::mark_downloaded(
        &pool,
        MISSING_ID,
        "nowhere.m4a",
        "aac",
        192,
        1,
        downloaded_at,
    )
    .await
    .expect_err("unknown id must fail");
    assert!(matches!(err, TracksError::NotFound(MISSING_ID)));
}

#[tokio::test]
async fn mark_unliked_updates_sync_track_but_refuses_claude_source() {
    let (_dir, pool) = fresh_pool().await;
    let items = fixture_tracks();
    tracks::upsert(&pool, &items[1], TrackSource::Sync, true, Utc::now())
        .await
        .expect("upsert MI LOVE");
    tracks::upsert(&pool, &items[2], TrackSource::Claude, false, Utc::now())
        .await
        .expect("upsert драма as claude");

    let unliked_at = Utc::now();
    tracks::mark_unliked(&pool, MI_LOVE_ID, unliked_at)
        .await
        .expect("mark_unliked on a sync track");
    let row = tracks::by_id(&pool, MI_LOVE_ID)
        .await
        .expect("by_id")
        .expect("row present");
    assert!(!row.liked);
    assert!(row.unliked_at.is_some());

    let err = tracks::mark_unliked(&pool, DRAMA_ID, unliked_at)
        .await
        .expect_err("claude-sourced track must be protected");
    assert!(matches!(err, TracksError::ClaudeSourceProtected(DRAMA_ID)));

    let err = tracks::mark_unliked(&pool, MISSING_ID, unliked_at)
        .await
        .expect_err("unknown id must fail");
    assert!(matches!(err, TracksError::NotFound(MISSING_ID)));
}

#[tokio::test]
async fn set_lang_override_sets_clears_and_rejects_unknown_id() {
    let (_dir, pool) = fresh_pool().await;
    let items = fixture_tracks();
    tracks::upsert(&pool, &items[0], TrackSource::Sync, true, Utc::now())
        .await
        .expect("upsert Adeleine");

    tracks::set_lang_override(&pool, ADELEINE_ID, Some(LangClass::Ru))
        .await
        .expect("set override");
    let row = tracks::by_id(&pool, ADELEINE_ID)
        .await
        .expect("by_id")
        .expect("row present");
    assert_eq!(row.lang_override, Some(LangClass::Ru));
    assert_eq!(row.effective_lang(), LangClass::Ru);

    tracks::set_lang_override(&pool, ADELEINE_ID, None)
        .await
        .expect("clear override");
    let row = tracks::by_id(&pool, ADELEINE_ID)
        .await
        .expect("by_id")
        .expect("row present");
    assert_eq!(row.lang_override, None);
    assert_eq!(
        row.effective_lang(),
        LangClass::Other,
        "falls back to lang_class once override is cleared"
    );

    let err = tracks::set_lang_override(&pool, MISSING_ID, Some(LangClass::Ru))
        .await
        .expect_err("unknown id must fail");
    assert!(matches!(err, TracksError::NotFound(MISSING_ID)));
}

#[tokio::test]
async fn search_local_matches_case_insensitively_across_title_artists_album() {
    let (_dir, pool) = fresh_pool().await;
    let items = fixture_tracks();
    for item in &items {
        tracks::upsert(&pool, item, TrackSource::Sync, true, Utc::now())
            .await
            .expect("upsert fixture track");
    }

    let by_artist_lowercase = tracks::search_local(&pool, "champs", 10)
        .await
        .expect("search champs");
    assert_eq!(by_artist_lowercase.len(), 1);
    assert_eq!(by_artist_lowercase[0].id, ADELEINE_ID);

    // Stored artist is "Эндшпиль" (only the first letter capitalised); the
    // query is fully upper-case Cyrillic. SQLite's built-in LIKE/LOWER only
    // case-folds ASCII, so this specifically proves the Rust-side
    // `to_lowercase` path (see the doc comment on `search_local`).
    let by_artist_cyrillic = tracks::search_local(&pool, "ЭНДШПИЛЬ", 10)
        .await
        .expect("search cyrillic artist");
    assert_eq!(by_artist_cyrillic.len(), 1);
    assert_eq!(by_artist_cyrillic[0].id, MI_LOVE_ID);

    let by_title = tracks::search_local(&pool, "драма", 10)
        .await
        .expect("search title");
    assert_eq!(by_title.len(), 1);
    assert_eq!(by_title[0].id, DRAMA_ID);

    let none = tracks::search_local(&pool, "nonexistent-query", 10)
        .await
        .expect("search nonexistent");
    assert!(none.is_empty());

    let limited = tracks::search_local(&pool, "a", 1)
        .await
        .expect("search with limit");
    assert_eq!(limited.len(), 1, "limit caps the result count");
}

#[tokio::test]
async fn pool_excludes_undownloaded_and_unliked_sync_tracks_but_keeps_claude() {
    let (_dir, pool) = fresh_pool().await;
    let items = fixture_tracks();
    tracks::upsert(&pool, &items[0], TrackSource::Sync, true, Utc::now())
        .await
        .expect("upsert Adeleine");
    tracks::upsert(&pool, &items[1], TrackSource::Sync, true, Utc::now())
        .await
        .expect("upsert MI LOVE");
    tracks::upsert(&pool, &items[2], TrackSource::Claude, false, Utc::now())
        .await
        .expect("upsert драма");

    // Invariant: a track with file_path NULL never enters the shuffle pool.
    let before_download = tracks::pool(&pool, PoolFilter::default())
        .await
        .expect("pool before any download");
    assert!(before_download.is_empty());

    let now = Utc::now();
    for (id, path) in [
        (ADELEINE_ID, "a.m4a"),
        (MI_LOVE_ID, "b.m4a"),
        (DRAMA_ID, "c.m4a"),
    ] {
        tracks::mark_downloaded(&pool, id, path, "aac", 192, 1_000_000, now)
            .await
            .expect("mark_downloaded");
    }

    // MI LOVE (sync) gets explicitly unliked and must drop out of the pool;
    // драма (claude, liked=false from the start) must stay in.
    tracks::mark_unliked(&pool, MI_LOVE_ID, now)
        .await
        .expect("mark_unliked MI LOVE");

    tracks::set_lang_override(&pool, ADELEINE_ID, Some(LangClass::Ru))
        .await
        .expect("override Adeleine to ru");

    let default_pool = tracks::pool(&pool, PoolFilter::default())
        .await
        .expect("pool default filter");
    let default_ids: HashSet<i64> = default_pool.iter().map(|t| t.id).collect();
    assert_eq!(
        default_ids,
        HashSet::from([ADELEINE_ID, DRAMA_ID]),
        "unliked sync track excluded, claude track kept despite liked=false"
    );

    let ru_pool = tracks::pool(
        &pool,
        PoolFilter {
            lang: Some(LangClass::Ru),
        },
    )
    .await
    .expect("pool lang=ru");
    assert_eq!(
        ru_pool.iter().map(|t| t.id).collect::<HashSet<_>>(),
        HashSet::from([ADELEINE_ID])
    );

    let other_pool = tracks::pool(
        &pool,
        PoolFilter {
            lang: Some(LangClass::Other),
        },
    )
    .await
    .expect("pool lang=other");
    assert_eq!(
        other_pool.iter().map(|t| t.id).collect::<HashSet<_>>(),
        HashSet::from([DRAMA_ID])
    );
}
