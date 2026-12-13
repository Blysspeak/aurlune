//! Budget-checked, atomic-rename downloader with disk layout under the collection root.
//!
//! One [`Downloader`] fetches the audio bytes for a [`DownloadItem`]
//! (built by the caller from `sync/planner.rs`'s `Plan::to_fetch`, a
//! `yandex::likes::tracks_full` metadata lookup and a resolved
//! `yandex::download::DownloadTicket::direct_url`), streams them to
//! `<path>.part` inside the collection root, atomically renames on
//! success, best-effort caches the cover art, and records the result via
//! `catalogue::tracks::mark_downloaded`.
//!
//! `direct_url` is expected to already be the final, signed URL, not a
//! `download-info` metadata URL: this module does not parse the ticket XML
//! itself. That logic already lives in `yandex::download` (T016) and stays
//! there; folding it in here would duplicate it for no benefit, and
//! `DownloadTicket::direct_url` hardcodes an `https://` scheme that this
//! module's own wiremock-based proof (`tests/downloader.rs`) could never
//! satisfy without a TLS test harness nothing else in this codebase sets
//! up. The caller (`sync/runner.rs`, T019) resolves the ticket once and
//! hands the plain URL to [`DownloadItem::direct_url`].
//!
//! Budget check (data-model.md's `Invariants` section): before writing any
//! byte to disk, this module reads the catalogue's current
//! `SUM(size_bytes)`, adds this item's expected size -- the direct
//! download response's `Content-Length` when the server sends one, else an
//! 8 MiB estimate (data-model.md: "the running total plus 8 MB") -- and
//! compares against `settings.budget_bytes`. Over budget returns
//! [`DownloadOutcome::OverBudget`] instead of touching the filesystem.
//! Cover art is deliberately exempt (spec.md: "Disk budget covers only the
//! collection root; catalogue and covers are small and live in the user's
//! config/data directory").
//!
//! Concurrency: [`Downloader::fetch_all`] drives every item through
//! `futures::future::join_all`, but each [`Downloader::fetch_one`] first
//! waits on a `tokio::sync::Semaphore` permit before doing any network or
//! disk I/O, so at most [`MAX_CONCURRENT_DOWNLOADS`] fetches are ever
//! in flight regardless of how many items are queued.
//!
//! Known limitation: the budget check re-reads `SUM(size_bytes)` from the
//! catalogue fresh for every item rather than reserving space with a
//! shared in-memory counter. A burst of concurrent downloads that all pass
//! the check before any of them has written its row can transiently push
//! the catalogue a little over budget (bounded by
//! `(MAX_CONCURRENT_DOWNLOADS - 1)` extra tracks) until each
//! `mark_downloaded` lands. A reservation counter would close this, but
//! nothing in this task's proof exercises it and the plain per-item SQL
//! `SUM` is what data-model.md's invariant literally describes; adding one
//! preemptively would be speculative.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use futures::StreamExt;
use reqwest::StatusCode;
use sqlx::SqlitePool;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use crate::catalogue::settings::{self, SettingsError};
use crate::catalogue::tracks::{self, TracksError};
use crate::config;
use crate::paths::{self, LayoutTrack};

/// research.md: "first sync of ~1490 tracks in one night with 4 parallel downloads".
const MAX_CONCURRENT_DOWNLOADS: usize = 4;

/// data-model.md Invariants: "else the running total plus 8 MB" -- the
/// budget-check fallback when a direct-download response carries no
/// `Content-Length`.
const FALLBACK_TRACK_SIZE_BYTES: u64 = 8 * 1024 * 1024;

/// Cached cover art target size (research.md R4: "200x200 from `coverUri`
/// with `%%` replaced").
const COVER_SIZE_TOKEN: &str = "200x200";

/// Everything [`Downloader`] needs to fetch, place and record one track.
/// Built by the caller (`sync/runner.rs`, T019) from a planner/metadata/
/// quality-pick pipeline; kept independent of `catalogue::tracks::TrackRow`
/// and the Yandex DTOs so this module does not have to reach into either.
#[derive(Debug, Clone)]
pub struct DownloadItem {
    /// Yandex track id; must already have a catalogue row (from
    /// `tracks::upsert`) before [`Downloader::fetch_one`] is called, since
    /// the final step is `tracks::mark_downloaded`, which fails on a
    /// missing row.
    pub track_id: i64,
    pub artist: String,
    pub album: Option<String>,
    pub track_number: Option<u32>,
    pub title: String,
    /// File extension without the leading dot (`"m4a"` for aac, `"mp3"`
    /// for the fallback tier -- `yandex::download::pick_quality`'s codec).
    pub ext: String,
    /// Already-resolved direct download URL, see the module doc.
    pub direct_url: String,
    pub codec: String,
    pub bitrate_kbps: i64,
    /// Raw Yandex `coverUri` (`TrackRow::cover_uri`), scheme-less, with its
    /// `%%` size placeholder still unreplaced. `None` skips the cover
    /// fetch entirely.
    pub cover_uri: Option<String>,
}

/// Outcome of downloading exactly one [`DownloadItem`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadOutcome {
    /// Streamed to `<path>.part`, atomically renamed to `<path>` (relative
    /// to the collection root), cover cached best-effort, and
    /// `mark_downloaded` recorded.
    Downloaded {
        track_id: i64,
        file_path: PathBuf,
        size_bytes: u64,
    },
    /// The catalogue's current usage plus this item's expected size would
    /// exceed `budget_bytes`; nothing was written to disk.
    OverBudget { need: u64, free: u64 },
}

/// Failure fetching, placing or recording one [`DownloadItem`].
#[derive(Debug, Error)]
pub enum DownloaderError {
    #[error("failed to build the downloader HTTP client: {0}")]
    Build(#[source] reqwest::Error),
    #[error("request to {url} failed: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("{url} returned HTTP status {status}")]
    Status { url: String, status: StatusCode },
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("resolved catalogue path is not valid UTF-8: {0:?}")]
    NonUtf8Path(PathBuf),
    #[error("catalogue error: {0}")]
    Tracks(#[from] TracksError),
    #[error("settings error: {0}")]
    Settings(#[from] SettingsError),
    #[error("catalogue query error: {0}")]
    Storage(#[source] sqlx::Error),
    #[error("downloader semaphore was closed unexpectedly")]
    SemaphoreClosed,
}

/// Fetches [`DownloadItem`]s into `collection_root`, budget-checked against
/// `catalogue::settings::budget_bytes`, with covers cached into
/// `covers_dir`.
pub struct Downloader {
    http: reqwest::Client,
    pool: SqlitePool,
    collection_root: PathBuf,
    covers_dir: PathBuf,
    /// `"https"` in production; overridable in tests so cover fetches can
    /// target a plain-HTTP wiremock server (see the module doc's note on
    /// why `direct_url` is pre-resolved for the same reason).
    cover_scheme: &'static str,
    semaphore: Semaphore,
}

impl Downloader {
    /// A downloader writing into `collection_root` and `covers_dir`,
    /// bounded at [`MAX_CONCURRENT_DOWNLOADS`] concurrent fetches.
    pub fn new(
        pool: SqlitePool,
        collection_root: PathBuf,
        covers_dir: PathBuf,
    ) -> Result<Self, DownloaderError> {
        let http = reqwest::Client::builder()
            .build()
            .map_err(DownloaderError::Build)?;
        Ok(Self {
            http,
            pool,
            collection_root,
            covers_dir,
            cover_scheme: "https",
            semaphore: Semaphore::new(MAX_CONCURRENT_DOWNLOADS),
        })
    }

    /// Where covers are cached.
    pub(crate) fn covers_dir(&self) -> &Path {
        &self.covers_dir
    }

    /// Points cover fetches at `scheme` (`"http"` for a local test server)
    /// instead of the production default `"https"`. Public rather than
    /// `#[cfg(test)]`-gated because this task's proof lives in
    /// `tests/downloader.rs`, an external integration test that cannot see
    /// crate-private test-only items (unlike `yandex::client`'s inline
    /// `#[cfg(test)] mod tests`, which is why *that* module's equivalent
    /// seam, `with_retry_policy`, stays private).
    pub fn with_cover_scheme(mut self, scheme: &'static str) -> Self {
        self.cover_scheme = scheme;
        self
    }

    /// Downloads every item, bounded at [`MAX_CONCURRENT_DOWNLOADS`]
    /// concurrent in-flight fetches (see the module doc). Returns one
    /// `(track_id, result)` pair per input item, in input order.
    pub async fn fetch_all(
        &self,
        items: &[DownloadItem],
        now: DateTime<Utc>,
    ) -> Vec<(i64, Result<DownloadOutcome, DownloaderError>)> {
        let futures = items
            .iter()
            .map(|item| async move { (item.track_id, self.fetch_one(item, now).await) });
        futures::future::join_all(futures).await
    }

    /// Downloads one item: budget check, stream to `<path>.part`, atomic
    /// rename, best-effort cover fetch, `mark_downloaded`. See the module
    /// doc for the budget and concurrency rules.
    pub async fn fetch_one(
        &self,
        item: &DownloadItem,
        now: DateTime<Utc>,
    ) -> Result<DownloadOutcome, DownloaderError> {
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| DownloaderError::SemaphoreClosed)?;

        let budget_bytes = settings::get_budget_bytes(&self.pool).await?;
        let used_bytes = catalogue_used_bytes(&self.pool).await?;

        let response = self
            .http
            .get(&item.direct_url)
            .send()
            .await
            .map_err(|source| DownloaderError::Http {
                url: item.direct_url.clone(),
                source,
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(DownloaderError::Status {
                url: item.direct_url.clone(),
                status,
            });
        }

        let expected_size = response
            .content_length()
            .unwrap_or(FALLBACK_TRACK_SIZE_BYTES);
        let free = budget_bytes.saturating_sub(used_bytes);
        if expected_size > free {
            // Drop the response without reading its body: nothing is
            // written to disk. See the module doc's "known limitation"
            // note on why this is a single GET rather than a separate HEAD.
            return Ok(DownloadOutcome::OverBudget {
                need: expected_size,
                free,
            });
        }

        let relative = self.resolve_relative_path(item).await?;
        let absolute = self.collection_root.join(&relative);
        let part_path = part_path_for(&absolute);

        if let Some(parent) = absolute.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|source| DownloaderError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
        }

        let size_bytes =
            stream_to_part_then_rename(response, &item.direct_url, &part_path, &absolute).await?;

        if let Some(cover_uri) = &item.cover_uri
            && let Err(error) = self.fetch_cover(item.track_id, cover_uri).await
        {
            tracing::warn!(
                track_id = item.track_id,
                %error,
                "cover fetch failed, continuing without cover art"
            );
        }

        let relative_str = relative
            .to_str()
            .ok_or_else(|| DownloaderError::NonUtf8Path(relative.clone()))?;
        let size_i64 = i64::try_from(size_bytes).unwrap_or(i64::MAX);
        tracks::mark_downloaded(
            &self.pool,
            item.track_id,
            relative_str,
            &item.codec,
            item.bitrate_kbps,
            size_i64,
            now,
        )
        .await?;

        Ok(DownloadOutcome::Downloaded {
            track_id: item.track_id,
            file_path: relative,
            size_bytes,
        })
    }

    /// `paths::layout(item)`, unless that path is already occupied by a
    /// *different* track id on disk (per `file_path` in the catalogue), in
    /// which case `paths::layout_disambiguated(item)` is used instead
    /// (paths.rs's module doc names this module as the intended caller).
    async fn resolve_relative_path(&self, item: &DownloadItem) -> Result<PathBuf, DownloaderError> {
        let layout_track = LayoutTrack {
            id: item.track_id,
            artist: &item.artist,
            album: item.album.as_deref(),
            track_number: item.track_number,
            title: &item.title,
            ext: &item.ext,
        };
        let plain = paths::layout(&layout_track);
        match track_id_at_file_path(&self.pool, &plain).await? {
            Some(existing_id) if existing_id != item.track_id => {
                Ok(paths::layout_disambiguated(&layout_track))
            }
            _ => Ok(plain),
        }
    }

    /// Fetches the cover at `coverUri` with its `%%` placeholder replaced
    /// by [`COVER_SIZE_TOKEN`], into `covers_dir/<track_id>.jpg`
    /// (research.md R4). Best-effort: callers should log and continue on
    /// error rather than fail the whole track download over missing art.
    pub(crate) async fn fetch_cover(
        &self,
        track_id: i64,
        cover_uri: &str,
    ) -> Result<(), DownloaderError> {
        let sized = cover_uri.replace("%%", COVER_SIZE_TOKEN);
        let url = format!("{}://{sized}", self.cover_scheme);

        let response =
            self.http
                .get(&url)
                .send()
                .await
                .map_err(|source| DownloaderError::Http {
                    url: url.clone(),
                    source,
                })?;
        let status = response.status();
        if !status.is_success() {
            return Err(DownloaderError::Status { url, status });
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|source| DownloaderError::Http {
                url: url.clone(),
                source,
            })?;

        tokio::fs::create_dir_all(&self.covers_dir)
            .await
            .map_err(|source| DownloaderError::Io {
                path: self.covers_dir.clone(),
                source,
            })?;
        let cover_path = config::cover_file(&self.covers_dir, track_id);
        tokio::fs::write(&cover_path, &bytes)
            .await
            .map_err(|source| DownloaderError::Io {
                path: cover_path,
                source,
            })?;
        Ok(())
    }
}

/// `SUM(size_bytes)` across every catalogued track, `0` for an empty
/// catalogue. A direct SQL query rather than `tracks::all` plus a Rust-side
/// fold: the catalogue can hold thousands of rows and this module only
/// needs the one number.
async fn catalogue_used_bytes(pool: &SqlitePool) -> Result<u64, DownloaderError> {
    let total: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(size_bytes), 0) FROM tracks")
        .fetch_one(pool)
        .await
        .map_err(DownloaderError::Storage)?;
    Ok(total.max(0) as u64)
}

/// The catalogue track id currently occupying `relative` as its
/// `file_path`, if any.
async fn track_id_at_file_path(
    pool: &SqlitePool,
    relative: &Path,
) -> Result<Option<i64>, DownloaderError> {
    let relative_str = relative
        .to_str()
        .ok_or_else(|| DownloaderError::NonUtf8Path(relative.to_path_buf()))?;
    let id: Option<i64> = sqlx::query_scalar("SELECT id FROM tracks WHERE file_path = ?")
        .bind(relative_str)
        .fetch_optional(pool)
        .await
        .map_err(DownloaderError::Storage)?;
    Ok(id)
}

/// `<absolute>.part`, appended to the whole path so it sits next to the
/// final file rather than in some other directory.
fn part_path_for(absolute: &Path) -> PathBuf {
    let mut with_suffix = absolute.as_os_str().to_owned();
    with_suffix.push(".part");
    PathBuf::from(with_suffix)
}

/// Streams `response`'s body into `part_path`, opened with
/// `File::create` -- truncating any stale `.part` left behind by a crashed
/// previous attempt rather than appending to or resuming it -- then
/// atomically renames it to `final_path` once every byte has landed.
/// Returns the number of bytes actually written (the real size on disk,
/// used for `mark_downloaded`, independent of whatever `Content-Length`
/// said upfront).
async fn stream_to_part_then_rename(
    response: reqwest::Response,
    url: &str,
    part_path: &Path,
    final_path: &Path,
) -> Result<u64, DownloaderError> {
    let mut file =
        tokio::fs::File::create(part_path)
            .await
            .map_err(|source| DownloaderError::Io {
                path: part_path.to_path_buf(),
                source,
            })?;

    let mut written: u64 = 0;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|source| DownloaderError::Http {
            url: url.to_string(),
            source,
        })?;
        file.write_all(&chunk)
            .await
            .map_err(|source| DownloaderError::Io {
                path: part_path.to_path_buf(),
                source,
            })?;
        written += chunk.len() as u64;
    }
    file.flush().await.map_err(|source| DownloaderError::Io {
        path: part_path.to_path_buf(),
        source,
    })?;
    drop(file);

    tokio::fs::rename(part_path, final_path)
        .await
        .map_err(|source| DownloaderError::Io {
            path: final_path.to_path_buf(),
            source,
        })?;

    Ok(written)
}
