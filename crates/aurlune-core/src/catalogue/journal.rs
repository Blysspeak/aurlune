//! play_events: start/finish/skip recording.
//!
//! `outcome` stays `NULL` while a track is playing (data-model.md
//! `play_events`: "NULL while playing") and is set once by whichever of
//! [`complete`] or [`skip`] closes the row `player.rs` (T024) will call
//! `complete` on `eof` ("previous marked `completed`") and `skip` on `next`
//! ("`next` marks `skipped`"), matching data-model.md's "State transitions".
//! The third CHECK-allowed outcome, `stopped`, has no writer here: no task
//! through T024 names it, so it is left for whichever later task needs it
//! (data-model.md's CHECK already allows the value; adding it here now would
//! be an untested, unused code path).

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use thiserror::Error;

/// Failure writing a `play_events` row.
#[derive(Debug, Error)]
pub enum JournalError {
    #[error("catalogue storage error: {0}")]
    Storage(#[source] sqlx::Error),
    #[error("play event {0} not found in catalogue")]
    NotFound(i64),
}

/// Opens a new `play_events` row for `track_id` and returns its id.
/// `source` is the actor starting playback (`cli` / `media-key` / `mpris` /
/// `mcp:<session>` / `auto`, data-model.md `play_events.source`).
pub async fn start(
    pool: &SqlitePool,
    track_id: i64,
    source: &str,
    started_at: DateTime<Utc>,
) -> Result<i64, JournalError> {
    let result =
        sqlx::query("INSERT INTO play_events (track_id, started_at, source) VALUES (?, ?, ?)")
            .bind(track_id)
            .bind(started_at.to_rfc3339())
            .bind(source)
            .execute(pool)
            .await
            .map_err(JournalError::Storage)?;

    Ok(result.last_insert_rowid())
}

/// Closes `event_id` with the given `outcome`, `ended_at` and `elapsed_ms`.
/// Shared by [`complete`] and [`skip`], which only differ in the outcome
/// string written.
async fn close(
    pool: &SqlitePool,
    event_id: i64,
    outcome: &'static str,
    ended_at: DateTime<Utc>,
    elapsed_ms: i64,
) -> Result<(), JournalError> {
    let result = sqlx::query(
        "UPDATE play_events SET ended_at = ?, outcome = ?, elapsed_ms = ? WHERE id = ?",
    )
    .bind(ended_at.to_rfc3339())
    .bind(outcome)
    .bind(elapsed_ms)
    .bind(event_id)
    .execute(pool)
    .await
    .map_err(JournalError::Storage)?;

    if result.rows_affected() == 0 {
        return Err(JournalError::NotFound(event_id));
    }
    Ok(())
}

/// Closes `event_id` with outcome `completed` (data-model.md: "Auto-advance
/// on `eof` = new play_event, previous marked `completed`").
pub async fn complete(
    pool: &SqlitePool,
    event_id: i64,
    ended_at: DateTime<Utc>,
    elapsed_ms: i64,
) -> Result<(), JournalError> {
    close(pool, event_id, "completed", ended_at, elapsed_ms).await
}

/// Closes `event_id` with outcome `skipped` (data-model.md: "`next` marks
/// `skipped`").
pub async fn skip(
    pool: &SqlitePool,
    event_id: i64,
    ended_at: DateTime<Utc>,
    elapsed_ms: i64,
) -> Result<(), JournalError> {
    close(pool, event_id, "skipped", ended_at, elapsed_ms).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::db;

    /// A freshly migrated temp catalogue DB. Kept alive alongside the pool
    /// (matches settings.rs's test helper).
    async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("create temp dir for journal tests");
        let db_path = dir.path().join("aurlune.db");
        let pool = db::open(&db_path).await.expect("open catalogue db");
        (dir, pool)
    }

    /// Inserts the minimal `tracks` row `play_events.track_id`'s foreign key
    /// requires (sqlx-sqlite enables `PRAGMA foreign_keys` by default).
    async fn insert_track(pool: &SqlitePool, id: i64) {
        sqlx::query(
            "INSERT INTO tracks (id, title, artists, lang_class, source, added_at) \
             VALUES (?, 'Test Track', '[]', 'other', 'sync', '2026-01-01T00:00:00Z')",
        )
        .bind(id)
        .execute(pool)
        .await
        .expect("insert stub track for journal test");
    }

    /// Raw shape of one `play_events` row, read directly for assertions
    /// (this module intentionally exposes no reader, see the module doc).
    struct RawEvent {
        track_id: i64,
        ended_at: Option<String>,
        outcome: Option<String>,
        elapsed_ms: Option<i64>,
        source: String,
    }

    async fn fetch(pool: &SqlitePool, id: i64) -> RawEvent {
        use sqlx::Row;

        let row = sqlx::query(
            "SELECT track_id, ended_at, outcome, elapsed_ms, source FROM play_events WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("fetch play_events row");

        RawEvent {
            track_id: row.try_get("track_id").expect("track_id column"),
            ended_at: row.try_get("ended_at").expect("ended_at column"),
            outcome: row.try_get("outcome").expect("outcome column"),
            elapsed_ms: row.try_get("elapsed_ms").expect("elapsed_ms column"),
            source: row.try_get("source").expect("source column"),
        }
    }

    #[tokio::test]
    async fn start_opens_a_row_with_no_outcome_yet() {
        let (_dir, pool) = fresh_pool().await;
        insert_track(&pool, 42).await;
        let started_at = Utc::now();

        let event_id = start(&pool, 42, "cli", started_at)
            .await
            .expect("start play event");

        let row = fetch(&pool, event_id).await;
        assert_eq!(row.track_id, 42);
        assert_eq!(row.source, "cli");
        assert_eq!(row.ended_at, None);
        assert_eq!(row.outcome, None);
        assert_eq!(row.elapsed_ms, None);
    }

    #[tokio::test]
    async fn complete_marks_the_row_completed() {
        let (_dir, pool) = fresh_pool().await;
        insert_track(&pool, 1).await;
        let event_id = start(&pool, 1, "auto", Utc::now())
            .await
            .expect("start play event");
        let ended_at = Utc::now();

        complete(&pool, event_id, ended_at, 180_000)
            .await
            .expect("complete play event");

        let row = fetch(&pool, event_id).await;
        assert_eq!(row.outcome.as_deref(), Some("completed"));
        assert_eq!(row.elapsed_ms, Some(180_000));
        assert!(row.ended_at.is_some());
    }

    #[tokio::test]
    async fn skip_marks_the_row_skipped_distinctly_from_completed() {
        let (_dir, pool) = fresh_pool().await;
        insert_track(&pool, 1).await;
        insert_track(&pool, 2).await;
        let completed_id = start(&pool, 1, "auto", Utc::now())
            .await
            .expect("start first play event");
        let skipped_id = start(&pool, 2, "cli", Utc::now())
            .await
            .expect("start second play event");

        complete(&pool, completed_id, Utc::now(), 200_000)
            .await
            .expect("complete first event");
        skip(&pool, skipped_id, Utc::now(), 5_000)
            .await
            .expect("skip second event");

        let completed_row = fetch(&pool, completed_id).await;
        let skipped_row = fetch(&pool, skipped_id).await;
        assert_eq!(completed_row.outcome.as_deref(), Some("completed"));
        assert_eq!(skipped_row.outcome.as_deref(), Some("skipped"));
        assert_ne!(completed_row.outcome, skipped_row.outcome);
    }

    #[tokio::test]
    async fn closing_an_unknown_event_id_errors_not_found() {
        let (_dir, pool) = fresh_pool().await;

        let err = complete(&pool, 999, Utc::now(), 1_000)
            .await
            .expect_err("999 was never started");
        assert!(matches!(err, JournalError::NotFound(999)));
    }
}
