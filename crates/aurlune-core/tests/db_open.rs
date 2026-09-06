//! Proof for T005: opening a fresh catalogue database creates every table
//! from `migrations/0001_init.sql` and seeds exactly one `player_state` row.

use aurlune_core::catalogue::db;

const EXPECTED_TABLES: [&str; 7] = [
    "tracks",
    "queue",
    "player_state",
    "play_events",
    "feedback",
    "sync_runs",
    "settings",
];

#[tokio::test]
async fn open_creates_schema_and_seeds_player_state() {
    let dir = tempfile::tempdir().expect("create temp dir for catalogue db");
    let db_path = dir.path().join("aurlune.db");

    let pool = db::open(&db_path).await.expect("open catalogue db");

    for table in EXPECTED_TABLES {
        let found: Option<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?")
                .bind(table)
                .fetch_optional(&pool)
                .await
                .expect("query sqlite_master");

        assert_eq!(found.as_deref(), Some(table), "missing table {table}");
    }

    let player_state_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM player_state")
        .fetch_one(&pool)
        .await
        .expect("count player_state rows");
    assert_eq!(
        player_state_rows, 1,
        "expected exactly one player_state row"
    );
}

/// A fresh install's XDG data directory does not exist yet: `open` must
/// create every missing parent directory component, not just accept an
/// already-existing one.
#[tokio::test]
async fn open_creates_missing_nested_parent_directories() {
    let dir = tempfile::tempdir().expect("create temp dir for catalogue db");
    let db_path = dir.path().join("nested/deeper/aurlune.db");
    assert!(
        !db_path.parent().expect("db path has a parent").exists(),
        "precondition: the nested parent must not exist yet"
    );

    let _pool = db::open(&db_path).await.expect("open catalogue db");

    assert!(
        db_path.exists(),
        "expected the database file to exist at {db_path:?} after open"
    );
}

/// FR-014: migration 0003 flips `filter_non_russian` on for every database
/// that reaches it, including a brand new one whose 0001 seed row would
/// otherwise still carry that column's `DEFAULT 0`.
#[tokio::test]
async fn fresh_database_has_the_non_russian_filter_on_by_default() {
    let dir = tempfile::tempdir().expect("create temp dir for catalogue db");
    let db_path = dir.path().join("aurlune.db");
    let pool = db::open(&db_path).await.expect("open catalogue db");

    let filter_non_russian: i64 =
        sqlx::query_scalar("SELECT filter_non_russian FROM player_state WHERE id = 1")
            .fetch_one(&pool)
            .await
            .expect("query filter_non_russian");
    assert_eq!(
        filter_non_russian, 1,
        "FR-014: the filter must default to on"
    );
}
