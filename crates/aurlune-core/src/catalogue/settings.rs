//! Typed key/value settings get/set with data-model.md defaults.
//!
//! Backed by the single `settings` table (`key TEXT PRIMARY KEY, value TEXT`,
//! see `migrations/0001_init.sql`). Each key below has its own typed
//! `get_*`/`set_*` pair so callers never touch the raw string encoding.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use sqlx::SqlitePool;
use thiserror::Error;

const KEY_COLLECTION_ROOT: &str = "collection_root";
const KEY_BUDGET_BYTES: &str = "budget_bytes";
const KEY_SYNC_HOUR_LOCAL: &str = "sync_hour_local";
const KEY_NOTIFICATIONS: &str = "notifications";
const KEY_AUTOSTART_IDLE_MINUTES: &str = "autostart_idle_minutes";
const KEY_QUALITY: &str = "quality";

/// Default disk budget: 25 GiB (data-model.md: `budget_bytes (25 GiB)`).
pub const DEFAULT_BUDGET_BYTES: u64 = 25 * 1024 * 1024 * 1024;
/// Default nightly sync hour, local time (data-model.md: `sync_hour_local (4)`).
pub const DEFAULT_SYNC_HOUR_LOCAL: u8 = 4;
/// Default desktop notifications flag (data-model.md: `notifications (1)`).
pub const DEFAULT_NOTIFICATIONS: bool = true;
/// Default autostart idle threshold in minutes (data-model.md: `autostart_idle_minutes (30)`).
pub const DEFAULT_AUTOSTART_IDLE_MINUTES: u32 = 30;
/// Default download quality label (data-model.md: `quality (aac192)`).
pub const DEFAULT_QUALITY: &str = "aac192";

/// Failure reading or writing a typed setting.
#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("settings storage error: {0}")]
    Storage(#[source] sqlx::Error),
    #[error("setting {key} holds a value that does not fit its type: {value:?}")]
    Corrupt { key: &'static str, value: String },
    #[error("collection root path is not valid UTF-8")]
    InvalidPath,
    #[error("sync_hour_local must be 0..=23, got {0}")]
    InvalidSyncHour(u8),
    #[error("HOME is not set")]
    NoHomeDir,
}

/// Default collection root when `collection_root` has never been set
/// (data-model.md's default used to be the bare, root-level `/Музыка`;
/// the owner wants the library under their home directory instead).
/// Prefers the XDG user music directory (`dirs::audio_dir`, which reads
/// `XDG_MUSIC_DIR` from `~/.config/user-dirs.dirs`) and falls back to
/// `$HOME/Музыка` (the old constant's own last path component) when no
/// XDG music directory is configured. Fails with [`SettingsError::NoHomeDir`]
/// only when neither is resolvable, i.e. `HOME` itself is unset.
pub fn default_collection_root() -> Result<PathBuf, SettingsError> {
    if let Some(audio_dir) = dirs::audio_dir() {
        return Ok(audio_dir);
    }
    dirs::home_dir()
        .map(|home| home.join("Музыка"))
        .ok_or(SettingsError::NoHomeDir)
}

async fn get_raw(pool: &SqlitePool, key: &str) -> Result<Option<String>, SettingsError> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(SettingsError::Storage)?;
    Ok(value)
}

async fn set_raw(pool: &SqlitePool, key: &str, value: &str) -> Result<(), SettingsError> {
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await
    .map_err(SettingsError::Storage)?;
    Ok(())
}

/// Parses a stored value into `T`, reporting the offending key and raw value
/// on failure instead of panicking on corrupt/hand-edited rows.
fn parse_stored<T: FromStr>(key: &'static str, value: String) -> Result<T, SettingsError> {
    value
        .parse::<T>()
        .map_err(|_| SettingsError::Corrupt { key, value })
}

fn parse_bool(key: &'static str, value: String) -> Result<bool, SettingsError> {
    match value.as_str() {
        "1" => Ok(true),
        "0" => Ok(false),
        _ => Err(SettingsError::Corrupt { key, value }),
    }
}

/// Reads `collection_root`, defaulting to [`default_collection_root`] when
/// the setting has never been written.
pub async fn get_collection_root(pool: &SqlitePool) -> Result<PathBuf, SettingsError> {
    match get_raw(pool, KEY_COLLECTION_ROOT).await? {
        Some(value) => Ok(PathBuf::from(value)),
        None => default_collection_root(),
    }
}

/// Sets `collection_root`. Fails if `root` is not valid UTF-8 (the settings
/// table stores text, and a lossy round-trip would silently corrupt the path).
pub async fn set_collection_root(pool: &SqlitePool, root: &Path) -> Result<(), SettingsError> {
    let value = root.to_str().ok_or(SettingsError::InvalidPath)?;
    set_raw(pool, KEY_COLLECTION_ROOT, value).await
}

/// Reads `budget_bytes`, defaulting to [`DEFAULT_BUDGET_BYTES`].
pub async fn get_budget_bytes(pool: &SqlitePool) -> Result<u64, SettingsError> {
    match get_raw(pool, KEY_BUDGET_BYTES).await? {
        Some(value) => parse_stored(KEY_BUDGET_BYTES, value),
        None => Ok(DEFAULT_BUDGET_BYTES),
    }
}

/// Sets `budget_bytes`.
pub async fn set_budget_bytes(pool: &SqlitePool, bytes: u64) -> Result<(), SettingsError> {
    set_raw(pool, KEY_BUDGET_BYTES, &bytes.to_string()).await
}

/// Reads `sync_hour_local` (0..=23), defaulting to [`DEFAULT_SYNC_HOUR_LOCAL`].
pub async fn get_sync_hour_local(pool: &SqlitePool) -> Result<u8, SettingsError> {
    let hour = match get_raw(pool, KEY_SYNC_HOUR_LOCAL).await? {
        Some(value) => parse_stored::<u8>(KEY_SYNC_HOUR_LOCAL, value)?,
        None => return Ok(DEFAULT_SYNC_HOUR_LOCAL),
    };
    if hour > 23 {
        return Err(SettingsError::Corrupt {
            key: KEY_SYNC_HOUR_LOCAL,
            value: hour.to_string(),
        });
    }
    Ok(hour)
}

/// Sets `sync_hour_local`. Fails if `hour` is outside `0..=23`.
pub async fn set_sync_hour_local(pool: &SqlitePool, hour: u8) -> Result<(), SettingsError> {
    if hour > 23 {
        return Err(SettingsError::InvalidSyncHour(hour));
    }
    set_raw(pool, KEY_SYNC_HOUR_LOCAL, &hour.to_string()).await
}

/// Reads `notifications`, defaulting to [`DEFAULT_NOTIFICATIONS`].
pub async fn get_notifications(pool: &SqlitePool) -> Result<bool, SettingsError> {
    match get_raw(pool, KEY_NOTIFICATIONS).await? {
        Some(value) => parse_bool(KEY_NOTIFICATIONS, value),
        None => Ok(DEFAULT_NOTIFICATIONS),
    }
}

/// Sets `notifications`.
pub async fn set_notifications(pool: &SqlitePool, enabled: bool) -> Result<(), SettingsError> {
    set_raw(pool, KEY_NOTIFICATIONS, if enabled { "1" } else { "0" }).await
}

/// Reads `autostart_idle_minutes`, defaulting to [`DEFAULT_AUTOSTART_IDLE_MINUTES`].
pub async fn get_autostart_idle_minutes(pool: &SqlitePool) -> Result<u32, SettingsError> {
    match get_raw(pool, KEY_AUTOSTART_IDLE_MINUTES).await? {
        Some(value) => parse_stored(KEY_AUTOSTART_IDLE_MINUTES, value),
        None => Ok(DEFAULT_AUTOSTART_IDLE_MINUTES),
    }
}

/// Sets `autostart_idle_minutes`.
pub async fn set_autostart_idle_minutes(
    pool: &SqlitePool,
    minutes: u32,
) -> Result<(), SettingsError> {
    set_raw(pool, KEY_AUTOSTART_IDLE_MINUTES, &minutes.to_string()).await
}

/// Reads `quality`, defaulting to [`DEFAULT_QUALITY`].
pub async fn get_quality(pool: &SqlitePool) -> Result<String, SettingsError> {
    match get_raw(pool, KEY_QUALITY).await? {
        Some(value) => Ok(value),
        None => Ok(DEFAULT_QUALITY.to_string()),
    }
}

/// Sets `quality`.
pub async fn set_quality(pool: &SqlitePool, quality: &str) -> Result<(), SettingsError> {
    set_raw(pool, KEY_QUALITY, quality).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::db;

    /// A freshly migrated temp catalogue DB. Keeps the `TempDir` alive
    /// alongside the pool so the backing files survive the test.
    async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("create temp dir for settings tests");
        let db_path = dir.path().join("aurlune.db");
        let pool = db::open(&db_path).await.expect("open catalogue db");
        (dir, pool)
    }

    #[tokio::test]
    async fn defaults_match_data_model_on_fresh_db() {
        let (_dir, pool) = fresh_pool().await;

        assert_eq!(
            get_collection_root(&pool)
                .await
                .expect("get collection_root"),
            default_collection_root().expect("default_collection_root")
        );
        assert_eq!(
            get_budget_bytes(&pool).await.expect("get budget_bytes"),
            DEFAULT_BUDGET_BYTES
        );
        assert_eq!(
            get_sync_hour_local(&pool)
                .await
                .expect("get sync_hour_local"),
            DEFAULT_SYNC_HOUR_LOCAL
        );
        assert_eq!(
            get_notifications(&pool).await.expect("get notifications"),
            DEFAULT_NOTIFICATIONS
        );
        assert_eq!(
            get_autostart_idle_minutes(&pool)
                .await
                .expect("get autostart_idle_minutes"),
            DEFAULT_AUTOSTART_IDLE_MINUTES
        );
        assert_eq!(
            get_quality(&pool).await.expect("get quality"),
            DEFAULT_QUALITY
        );
    }

    #[tokio::test]
    async fn collection_root_round_trips() {
        let (_dir, pool) = fresh_pool().await;
        let custom = PathBuf::from("/tmp/custom-music");

        set_collection_root(&pool, &custom)
            .await
            .expect("set collection_root");

        assert_eq!(
            get_collection_root(&pool)
                .await
                .expect("get collection_root"),
            custom
        );
    }

    #[test]
    fn default_collection_root_is_absolute_and_not_under_the_filesystem_root() {
        let root = default_collection_root().expect("default_collection_root");

        assert!(
            root.is_absolute(),
            "expected an absolute path, got {root:?}"
        );
        assert_ne!(
            root.parent(),
            Some(Path::new("/")),
            "expected the default to live under the home directory, not directly under /, got {root:?}"
        );
    }

    #[tokio::test]
    async fn budget_bytes_round_trips() {
        let (_dir, pool) = fresh_pool().await;
        let custom = 10 * 1024 * 1024 * 1024;

        set_budget_bytes(&pool, custom)
            .await
            .expect("set budget_bytes");

        assert_eq!(
            get_budget_bytes(&pool).await.expect("get budget_bytes"),
            custom
        );
    }

    #[tokio::test]
    async fn sync_hour_local_round_trips() {
        let (_dir, pool) = fresh_pool().await;

        set_sync_hour_local(&pool, 23)
            .await
            .expect("set sync_hour_local");

        assert_eq!(
            get_sync_hour_local(&pool)
                .await
                .expect("get sync_hour_local"),
            23
        );
    }

    #[tokio::test]
    async fn sync_hour_local_rejects_out_of_range() {
        let (_dir, pool) = fresh_pool().await;

        let err = set_sync_hour_local(&pool, 24)
            .await
            .expect_err("24 is not a valid hour");
        assert!(matches!(err, SettingsError::InvalidSyncHour(24)));
    }

    #[tokio::test]
    async fn notifications_round_trips() {
        let (_dir, pool) = fresh_pool().await;

        set_notifications(&pool, false)
            .await
            .expect("set notifications");
        assert!(!get_notifications(&pool).await.expect("get notifications"));

        set_notifications(&pool, true)
            .await
            .expect("set notifications");
        assert!(get_notifications(&pool).await.expect("get notifications"));
    }

    #[tokio::test]
    async fn autostart_idle_minutes_round_trips() {
        let (_dir, pool) = fresh_pool().await;

        set_autostart_idle_minutes(&pool, 45)
            .await
            .expect("set autostart_idle_minutes");

        assert_eq!(
            get_autostart_idle_minutes(&pool)
                .await
                .expect("get autostart_idle_minutes"),
            45
        );
    }

    #[tokio::test]
    async fn quality_round_trips() {
        let (_dir, pool) = fresh_pool().await;

        set_quality(&pool, "mp3320").await.expect("set quality");

        assert_eq!(get_quality(&pool).await.expect("get quality"), "mp3320");
    }
}
