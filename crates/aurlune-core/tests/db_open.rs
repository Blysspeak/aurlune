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
