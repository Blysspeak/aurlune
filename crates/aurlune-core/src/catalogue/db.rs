//! SQLite pool open (WAL) and embedded `sqlx::migrate!` runner.

use std::path::Path;

use sqlx::migrate::MigrateError;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

/// Migrations embedded from `migrations/` at compile time (path is relative
/// to this crate's `Cargo.toml`).
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Failure while opening the catalogue database or applying its migrations.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("failed to open catalogue database: {0}")]
    Connect(#[source] sqlx::Error),
    #[error("failed to run catalogue migrations: {0}")]
    Migrate(#[source] MigrateError),
}

/// Opens the SQLite catalogue at `path`, creating the file if it does not
/// exist, enabling WAL journal mode, and applying every embedded migration.
pub async fn open(path: impl AsRef<Path>) -> Result<SqlitePool, OpenError> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);

    let pool = SqlitePoolOptions::new()
        .connect_with(options)
        .await
        .map_err(OpenError::Connect)?;

    MIGRATOR.run(&pool).await.map_err(OpenError::Migrate)?;

    Ok(pool)
}
