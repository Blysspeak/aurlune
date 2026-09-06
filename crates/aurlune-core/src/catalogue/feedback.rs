//! Feedback add/list (track- or session-level up/down verdicts).

use chrono::{DateTime, Utc};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use thiserror::Error;

use crate::protocol::Verdict;

/// Failure reading or writing a `feedback` row.
#[derive(Debug, Error)]
pub enum FeedbackError {
    #[error("catalogue storage error: {0}")]
    Storage(#[source] sqlx::Error),
    #[error("feedback column `verdict` holds a value outside its declared CHECK set: {0:?}")]
    Corrupt(String),
}

/// One row of `feedback` (data-model.md `feedback`).
#[derive(Debug, Clone, PartialEq)]
pub struct FeedbackRow {
    pub id: i64,
    /// `None` for a session-level verdict (data-model.md: "NULL for a
    /// session-level verdict").
    pub track_id: Option<i64>,
    pub session_key: Option<String>,
    pub verdict: Verdict,
    pub note: Option<String>,
    pub asked_by: String,
    pub recorded_at: String,
}

fn verdict_to_sql(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Up => "up",
        Verdict::Down => "down",
    }
}

fn verdict_from_sql(raw: &str) -> Result<Verdict, FeedbackError> {
    match raw {
        "up" => Ok(Verdict::Up),
        "down" => Ok(Verdict::Down),
        other => Err(FeedbackError::Corrupt(other.to_string())),
    }
}

fn row_to_feedback(row: SqliteRow) -> Result<FeedbackRow, FeedbackError> {
    let verdict_raw: String = row.try_get("verdict").map_err(FeedbackError::Storage)?;
    Ok(FeedbackRow {
        id: row.try_get("id").map_err(FeedbackError::Storage)?,
        track_id: row.try_get("track_id").map_err(FeedbackError::Storage)?,
        session_key: row.try_get("session_key").map_err(FeedbackError::Storage)?,
        verdict: verdict_from_sql(&verdict_raw)?,
        note: row.try_get("note").map_err(FeedbackError::Storage)?,
        asked_by: row.try_get("asked_by").map_err(FeedbackError::Storage)?,
        recorded_at: row.try_get("recorded_at").map_err(FeedbackError::Storage)?,
    })
}

/// Records one verdict and returns the stored row. `track_id = None` records
/// a session-level verdict; `asked_by` is the actor recording it
/// (`mcp:<session>` / `cli`, control-protocol.md `feedback.add`).
pub async fn add(
    pool: &SqlitePool,
    track_id: Option<i64>,
    session_key: Option<&str>,
    verdict: Verdict,
    note: Option<&str>,
    asked_by: &str,
    recorded_at: DateTime<Utc>,
) -> Result<FeedbackRow, FeedbackError> {
    let result = sqlx::query(
        "INSERT INTO feedback (track_id, session_key, verdict, note, asked_by, recorded_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(track_id)
    .bind(session_key)
    .bind(verdict_to_sql(verdict))
    .bind(note)
    .bind(asked_by)
    .bind(recorded_at.to_rfc3339())
    .execute(pool)
    .await
    .map_err(FeedbackError::Storage)?;

    let id = result.last_insert_rowid();
    let row = sqlx::query("SELECT * FROM feedback WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(FeedbackError::Storage)?;
    row_to_feedback(row)
}

/// Lists feedback rows, most recent first. `track_id = Some(_)` restricts to
/// that track's verdicts; `None` returns every row, including session-level
/// ones (data-model.md: feedback "feeds the Taste profile").
pub async fn list(
    pool: &SqlitePool,
    track_id: Option<i64>,
) -> Result<Vec<FeedbackRow>, FeedbackError> {
    let rows = match track_id {
        Some(id) => {
            sqlx::query(
                "SELECT * FROM feedback WHERE track_id = ? ORDER BY recorded_at DESC, id DESC",
            )
            .bind(id)
            .fetch_all(pool)
            .await
        }
        None => {
            sqlx::query("SELECT * FROM feedback ORDER BY recorded_at DESC, id DESC")
                .fetch_all(pool)
                .await
        }
    }
    .map_err(FeedbackError::Storage)?;

    rows.into_iter().map(row_to_feedback).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::db;

    /// A freshly migrated temp catalogue DB. Kept alive alongside the pool
    /// (matches settings.rs's test helper).
    async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("create temp dir for feedback tests");
        let db_path = dir.path().join("aurlune.db");
        let pool = db::open(&db_path).await.expect("open catalogue db");
        (dir, pool)
    }

    /// Inserts the minimal `tracks` row `feedback.track_id`'s foreign key
    /// requires (sqlx-sqlite enables `PRAGMA foreign_keys` by default).
    async fn insert_track(pool: &SqlitePool, id: i64) {
        sqlx::query(
            "INSERT INTO tracks (id, title, artists, lang_class, source, added_at) \
             VALUES (?, 'Test Track', '[]', 'other', 'sync', '2026-01-01T00:00:00Z')",
        )
        .bind(id)
        .execute(pool)
        .await
        .expect("insert stub track for feedback test");
    }

    #[tokio::test]
    async fn add_round_trips_a_track_level_verdict() {
        let (_dir, pool) = fresh_pool().await;
        insert_track(&pool, 7).await;
        let now = Utc::now();

        let row = add(
            &pool,
            Some(7),
            None,
            Verdict::Up,
            Some("great pick"),
            "mcp:session-a",
            now,
        )
        .await
        .expect("add feedback");

        assert_eq!(row.track_id, Some(7));
        assert_eq!(row.session_key, None);
        assert_eq!(row.verdict, Verdict::Up);
        assert_eq!(row.note.as_deref(), Some("great pick"));
        assert_eq!(row.asked_by, "mcp:session-a");
    }

    #[tokio::test]
    async fn add_accepts_a_session_level_verdict_with_no_track() {
        let (_dir, pool) = fresh_pool().await;

        let row = add(
            &pool,
            None,
            Some("session-b"),
            Verdict::Down,
            None,
            "mcp:session-b",
            Utc::now(),
        )
        .await
        .expect("add session-level feedback");

        assert_eq!(row.track_id, None);
        assert_eq!(row.session_key.as_deref(), Some("session-b"));
        assert_eq!(row.verdict, Verdict::Down);
        assert_eq!(row.note, None);
    }

    #[tokio::test]
    async fn list_filters_by_track_id_and_orders_most_recent_first() {
        let (_dir, pool) = fresh_pool().await;
        insert_track(&pool, 1).await;
        insert_track(&pool, 2).await;
        let earlier = Utc::now();
        let later = earlier + chrono::Duration::seconds(60);

        add(&pool, Some(1), None, Verdict::Up, None, "cli", earlier)
            .await
            .expect("add first verdict for track 1");
        add(&pool, Some(1), None, Verdict::Down, None, "cli", later)
            .await
            .expect("add second verdict for track 1");
        add(&pool, Some(2), None, Verdict::Up, None, "cli", later)
            .await
            .expect("add verdict for a different track");

        let for_track_one = list(&pool, Some(1)).await.expect("list track 1 feedback");

        assert_eq!(for_track_one.len(), 2);
        assert!(for_track_one.iter().all(|row| row.track_id == Some(1)));
        assert_eq!(for_track_one[0].verdict, Verdict::Down);
        assert_eq!(for_track_one[1].verdict, Verdict::Up);
    }

    #[tokio::test]
    async fn list_without_a_track_id_returns_every_row() {
        let (_dir, pool) = fresh_pool().await;
        insert_track(&pool, 1).await;

        add(&pool, Some(1), None, Verdict::Up, None, "cli", Utc::now())
            .await
            .expect("add track-level verdict");
        add(
            &pool,
            None,
            Some("session-c"),
            Verdict::Down,
            None,
            "mcp:session-c",
            Utc::now(),
        )
        .await
        .expect("add session-level verdict");

        let all = list(&pool, None).await.expect("list all feedback");

        assert_eq!(all.len(), 2);
    }
}
