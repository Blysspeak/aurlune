//! Proof for T015: `yandex::likes` against a `wiremock` server serving the
//! recorded fixtures, asserting the `/tracks` batching contract (2 calls for
//! 51 ids: 50 then 1).
//!
//! Proof for T033 (below): `like`/`unlike` against a mock success response,
//! and the offline-to-pending path -- no route mounted (wiremock answers
//! 404, the same as any other unreachable/rejecting Yandex) queues a
//! `pending_likes` row instead of erroring -- plus `retry_pending` draining
//! that queue once the mock route is mounted, matching how `sync/runner.rs`
//! calls it after a sync run's likes fetch proves the machine is online
//! (spec FR-017). The live round trip against the real API lives in
//! `tests/live_smoke.rs`.

use aurlune_core::catalogue::db;
use aurlune_core::yandex::client::YandexClient;
use aurlune_core::yandex::likes::{self, RemoteOutcome};
use aurlune_core::yandex::models::ShortTrack;
use sqlx::{Row, SqlitePool};
use wiremock::matchers::{body_string, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCOUNT_STATUS_FIXTURE: &str = include_str!("fixtures/account_status.json");
const LIKES_TRACKS_FIXTURE: &str = include_str!("fixtures/likes_tracks.json");
const TRACKS_BATCH_FIXTURE: &str = include_str!("fixtures/tracks_batch.json");

/// `likes_tracks.json`/`account_status.json`'s redacted account id
/// (`fixtures/README.md`).
const UID: i64 = 123_456_789;

/// A [`ShortTrack`] with only `id`/`album_id` set, `timestamp: None` --
/// this test module never asserts on `timestamp`.
fn short_track(id: i64, album_id: i64) -> ShortTrack {
    ShortTrack {
        id,
        album_id,
        timestamp: None,
    }
}

async fn http_against(server: &MockServer) -> YandexClient {
    YandexClient::with_base_url("y0_test-token", server.uri()).expect("build YandexClient")
}

/// A freshly migrated, empty temp catalogue DB (both `0001_init.sql` and
/// `0002_pending_likes.sql` run via the embedded `sqlx::migrate!`).
async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("create temp dir for catalogue db");
    let db_path = dir.path().join("aurlune.db");
    let pool = db::open(&db_path).await.expect("open catalogue db");
    (dir, pool)
}

/// Inserts the minimal `tracks` row `pending_likes.track_id`'s foreign key
/// requires (sqlx-sqlite enables `PRAGMA foreign_keys` by default) --
/// matches `catalogue::feedback`/`journal`'s own test helper of the same
/// name and shape.
async fn insert_track(pool: &SqlitePool, id: i64) {
    sqlx::query(
        "INSERT INTO tracks (id, title, artists, lang_class, source, added_at) \
         VALUES (?, 'Test Track', '[]', 'other', 'sync', '2026-01-01T00:00:00Z')",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("insert stub track for likes test");
}

async fn pending_likes_count(pool: &SqlitePool) -> i64 {
    sqlx::query("SELECT COUNT(*) AS c FROM pending_likes")
        .fetch_one(pool)
        .await
        .expect("count pending_likes")
        .try_get("c")
        .expect("read pending_likes count")
}

#[tokio::test]
async fn account_uid_reads_the_fixture_uid() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/account/status"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(ACCOUNT_STATUS_FIXTURE, "application/json"),
        )
        .mount(&server)
        .await;

    let http = http_against(&server).await;
    let uid = likes::account_uid(&http)
        .await
        .expect("account_uid should parse the fixture");

    assert_eq!(uid, 123_456_789);
}

#[tokio::test]
async fn liked_short_reads_the_three_fixture_tracks() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/123456789/likes/tracks"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(LIKES_TRACKS_FIXTURE, "application/json"),
        )
        .mount(&server)
        .await;

    let http = http_against(&server).await;
    let tracks = likes::liked_short(&http, 123_456_789)
        .await
        .expect("liked_short should parse the fixture");

    assert_eq!(tracks.len(), 3);
    assert_eq!(tracks[0].id, 108_088_677);
    assert_eq!(tracks[0].album_id, 25_628_771);
    assert_eq!(tracks[2].id, 147_905_229);
    assert_eq!(tracks[2].album_id, 40_526_405);
}

#[tokio::test]
async fn tracks_full_batches_51_ids_into_two_calls() {
    let server = MockServer::start().await;
    let guard = Mock::given(method("GET"))
        .and(path("/tracks"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(TRACKS_BATCH_FIXTURE, "application/json"),
        )
        .mount_as_scoped(&server)
        .await;

    let ids: Vec<ShortTrack> = (1..=51).map(|n| short_track(n, n * 10)).collect();

    let http = http_against(&server).await;
    let tracks = likes::tracks_full(&http, &ids)
        .await
        .expect("tracks_full should succeed against the mock");

    // 2 batches were fetched (50 + 1); each call's response is the same
    // 3-track fixture, so 6 tracks came back in total.
    assert_eq!(tracks.len(), 6);

    let received = guard.received_requests().await;
    assert_eq!(received.len(), 2, "51 ids must fetch in exactly 2 calls");

    let ids_per_call: Vec<usize> = received
        .iter()
        .map(|request| {
            let (_, value) = request
                .url
                .query_pairs()
                .find(|(key, _)| key == "track-ids")
                .expect("each /tracks call must carry track-ids");
            value.split(',').count()
        })
        .collect();

    assert_eq!(ids_per_call, vec![50, 1], "batches must be 50 then 1");
}

#[tokio::test]
async fn like_succeeds_against_the_mock_and_reports_ok() {
    let server = MockServer::start().await;
    let (_dir, pool) = fresh_pool().await;
    insert_track(&pool, 108_088_677).await;

    Mock::given(method("POST"))
        .and(path(format!("/users/{UID}/likes/tracks/add-multiple")))
        .and(body_string("track-ids=108088677:25628771"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let http = http_against(&server).await;
    let outcome = likes::like(&http, &pool, UID, 108_088_677, 25_628_771)
        .await
        .expect("like should succeed against the mock");

    assert_eq!(outcome, RemoteOutcome::Ok);
    assert_eq!(
        pending_likes_count(&pool).await,
        0,
        "a successful like must not queue anything"
    );
}

#[tokio::test]
async fn unlike_succeeds_against_the_mock_and_reports_ok() {
    let server = MockServer::start().await;
    let (_dir, pool) = fresh_pool().await;
    insert_track(&pool, 108_088_677).await;

    Mock::given(method("POST"))
        .and(path(format!("/users/{UID}/likes/tracks/remove")))
        .and(body_string("track-ids=108088677:25628771"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let http = http_against(&server).await;
    let outcome = likes::unlike(&http, &pool, UID, 108_088_677, 25_628_771)
        .await
        .expect("unlike should succeed against the mock");

    assert_eq!(outcome, RemoteOutcome::Ok);
    assert_eq!(
        pending_likes_count(&pool).await,
        0,
        "a successful unlike must not queue anything"
    );
}

#[tokio::test]
async fn like_offline_queues_a_pending_row_and_reports_pending() {
    let server = MockServer::start().await;
    let (_dir, pool) = fresh_pool().await;
    insert_track(&pool, 108_088_677).await;

    // No route mounted for add-multiple: wiremock answers every
    // unmatched request with 404, exactly like any other non-2xx Yandex
    // gave up on (offline looks the same to `like` as "Yandex refused").
    let http = http_against(&server).await;
    let outcome = likes::like(&http, &pool, UID, 108_088_677, 25_628_771)
        .await
        .expect("like must degrade to Pending, not error, when Yandex is unreachable");

    assert_eq!(outcome, RemoteOutcome::Pending);

    let row = sqlx::query(
        "SELECT track_id, album_id, action, attempts FROM pending_likes WHERE track_id = ?",
    )
    .bind(108_088_677_i64)
    .fetch_one(&pool)
    .await
    .expect("exactly one pending_likes row for the failed like");

    let track_id: i64 = row.try_get("track_id").expect("track_id column");
    let album_id: i64 = row.try_get("album_id").expect("album_id column");
    let action: String = row.try_get("action").expect("action column");
    let attempts: i64 = row.try_get("attempts").expect("attempts column");

    assert_eq!(track_id, 108_088_677);
    assert_eq!(album_id, 25_628_771);
    assert_eq!(action, "like");
    assert_eq!(attempts, 0);
}

#[tokio::test]
async fn retry_pending_drains_the_queue_once_yandex_is_reachable_again() {
    let server = MockServer::start().await;
    let (_dir, pool) = fresh_pool().await;
    insert_track(&pool, 108_088_677).await;

    let http = http_against(&server).await;

    // First: like fails offline (no route mounted yet) and is queued.
    let queued = likes::like(&http, &pool, UID, 108_088_677, 25_628_771)
        .await
        .expect("like");
    assert_eq!(queued, RemoteOutcome::Pending);
    assert_eq!(pending_likes_count(&pool).await, 1);

    // Now Yandex is reachable again: mount the route the queued row needs
    // and retry, matching what `sync/runner.rs` does on the next sync.
    Mock::given(method("POST"))
        .and(path(format!("/users/{UID}/likes/tracks/add-multiple")))
        .and(body_string("track-ids=108088677:25628771"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let summary = likes::retry_pending(&http, &pool, UID)
        .await
        .expect("retry_pending should succeed once the route is mounted");

    assert_eq!(summary.retried, 1);
    assert_eq!(summary.still_pending, 0);
    assert_eq!(
        pending_likes_count(&pool).await,
        0,
        "the queue must be empty after a successful retry"
    );
}

#[tokio::test]
async fn retry_pending_leaves_a_still_failing_row_queued() {
    let server = MockServer::start().await;
    let (_dir, pool) = fresh_pool().await;
    insert_track(&pool, 108_088_677).await;

    let http = http_against(&server).await;
    let queued = likes::like(&http, &pool, UID, 108_088_677, 25_628_771)
        .await
        .expect("like");
    assert_eq!(queued, RemoteOutcome::Pending);

    // Still offline/still rejecting: no route mounted, so the retry must
    // fail again and leave the row queued with a bumped attempt count.
    let summary = likes::retry_pending(&http, &pool, UID)
        .await
        .expect("retry_pending itself must not error just because Yandex is still unreachable");

    assert_eq!(summary.retried, 0);
    assert_eq!(summary.still_pending, 1);

    let attempts: i64 = sqlx::query("SELECT attempts FROM pending_likes WHERE track_id = ?")
        .bind(108_088_677_i64)
        .fetch_one(&pool)
        .await
        .expect("the row must still be queued")
        .try_get("attempts")
        .expect("attempts column");
    assert_eq!(attempts, 1, "a repeated failure must bump attempts");
}
