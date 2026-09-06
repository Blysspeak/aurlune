//! SQLite pool open (WAL) and embedded `sqlx::migrate!` runner.

use std::path::{Path, PathBuf};

use sqlx::migrate::MigrateError;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

/// Migrations embedded from `migrations/` at compile time (path is relative
/// to this crate's `Cargo.toml`).
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Failure while opening the catalogue database or applying its migrations.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("failed to create catalogue database directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to open catalogue database: {0}")]
    Connect(#[source] sqlx::Error),
    #[error("failed to run catalogue migrations: {0}")]
    Migrate(#[source] MigrateError),
}

/// Opens the SQLite catalogue at `path`, creating its parent directory and
/// the file itself if they do not exist yet (a fresh install's XDG data
/// directory does not exist until something creates it -- the runtime
/// socket/lock directory is created by `aurluned`'s `control.rs::serve`,
/// the covers directory by the downloader, and this is the database's own
/// equivalent), enabling WAL journal mode, and applying every embedded
/// migration.
pub async fn open(path: impl AsRef<Path>) -> Result<SqlitePool, OpenError> {
    let path = path.as_ref();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| OpenError::CreateDir {
                path: parent.to_path_buf(),
                source,
            })?;
    }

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
