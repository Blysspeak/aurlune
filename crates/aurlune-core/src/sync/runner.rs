//! Orchestrates one sync run: planner, downloader, `sync_runs` bookkeeping.
//!
//! [`SyncRunner::run`] walks the full chain research.md/data-model.md
//! describe for a sync pass: account uid -> liked tracks -> diff against
//! the catalogue (`sync/planner.rs`, T017) -> batched full-track metadata
//! -> per-track download-info/quality-pick/ticket resolution
//! (`yandex::download`, T016) -> budgeted, atomic-rename download
//! (`sync/downloader.rs`, T018) -> a `sync_runs` row recording the outcome.
//! Progress is pushed to any subscriber via [`SyncRunner::subscribe`]
//! (`tokio::sync::broadcast`) so a future control-socket `subscribe`
//! command (T020) can stream it to clients without this module knowing
//! anything about sockets.
//!
//! Two writes per run, not one: [`SyncRunner::run`] `INSERT`s a
//! `sync_runs` row the moment it starts (just `started_at` + `trigger`)
//! and `UPDATE`s the same row once it finishes. `sync.status` (a future
//! command) reading "the last `sync_runs` row" mid-run then sees an
//! in-progress row instead of nothing, which matches data-model.md's
//! column set better than holding everything in memory until the end.
//!
//! Error handling policy: [`SyncRunner::run`] itself only ever returns
//! `Err` for a failure to *write* a `sync_runs` row or to build the
//! runner's own HTTP client/downloader (construction-time failures) --
//! never for anything that can legitimately happen on a real sync (no
//! network, a bad track, over budget). Those are captured as one of the
//! five `SyncOutcome` values plus an optional `error` message on the
//! returned [`SyncRun`], per data-model.md's `sync_runs.outcome` column
//! and this task's named outcomes (`ok`/`partial`/`failed`/
//! `skipped-offline`/`over-budget`) -- a nightly cron calling this must
//! never see a panic or a bubbled network error for "the owner's wifi was
//! off".
//!
//! `token` is carried alongside a [`YandexClient`] (rather than reusing a
//! token accessor on the client) because the `downloadInfoUrl` fetch is a
//! plain-text XML response, not JSON, so it cannot go through
//! [`YandexClient::get_json`]; `live_smoke.rs` (T022) hits the identical
//! problem and solves it the same way, with its own `raw_client` plus the
//! token held separately.

use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::SqlitePool;
use thiserror::Error;
use tokio::sync::broadcast;

use crate::catalogue::tracks::{self, TrackRow, TracksError};
use crate::protocol::TrackSource;
use crate::sync::downloader::{DownloadItem, DownloadOutcome, Downloader, DownloaderError};
use crate::sync::planner;
use crate::yandex::client::{ClientError, YandexClient};
use crate::yandex::download::{DownloadInfo, DownloadTicket, Quality, pick_quality};
use crate::yandex::likes;
use crate::yandex::models::{
    AccountStatusResponse, DownloadInfoResponse, FullTrack, LikesResponse, ShortTrack,
};
use crate::yandex::search;

mod live;

pub use live::LiveError;

/// Yandex batches full-track metadata lookups at most this many ids per
/// call (research.md R1/R12; matches `yandex::likes::tracks_full`'s own
/// `BATCH_SIZE` constant, kept local here since this method returns raw
/// `serde_json::Value` for `tracks::upsert`'s `raw_json` rather than
/// `likes::tracks_full`'s typed `Vec<FullTrack>` -- a different enough
/// shape that sharing one function was not worth coupling the two).
const METADATA_BATCH_SIZE: usize = 50;
/// Spacing between successive metadata batch calls (research.md R1/R12).
const METADATA_BATCH_SPACING: Duration = Duration::from_millis(100);

/// Bounded so a runaway producer (many sync runs with nobody listening)
/// cannot grow memory unbounded; a subscriber that falls this far behind
/// just sees `RecvError::Lagged` and can resync from `sync.status`.
const PROGRESS_CHANNEL_CAPACITY: usize = 64;

/// Why this run happened (data-model.md `sync_runs.trigger`: "nightly /
/// manual / mcp").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Nightly,
    Manual,
    Mcp,
}

fn trigger_to_sql(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Nightly => "nightly",
        Trigger::Manual => "manual",
        Trigger::Mcp => "mcp",
    }
}

/// How one sync run ended (data-model.md `sync_runs.outcome`, this task's
/// named list). See [`resolve_outcome_full`] for the precedence between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutcome {
    /// Every track that needed fetching downloaded, every unlike recorded.
    Ok,
    /// At least one track downloaded, but at least one other failed or
    /// hit the disk budget.
    Partial,
    /// Nothing downloaded and at least one hard failure occurred (likes
    /// fetch, metadata fetch, or every per-track attempt failed outright).
    Failed,
    /// The initial account/likes fetch could not even reach the network
    /// (research.md R9: "skipped and logged when offline").
    SkippedOffline,
    /// Nothing downloaded because every attempted track was refused by
    /// the disk budget check (`sync/downloader.rs`'s `OverBudget`), with
    /// no other failures.
    OverBudget,
}

fn outcome_to_sql(outcome: SyncOutcome) -> &'static str {
    match outcome {
        SyncOutcome::Ok => "ok",
        SyncOutcome::Partial => "partial",
        SyncOutcome::Failed => "failed",
        SyncOutcome::SkippedOffline => "skipped-offline",
        SyncOutcome::OverBudget => "over-budget",
    }
}

/// One row of `sync_runs` (data-model.md), as produced by [`SyncRunner::run`].
#[derive(Debug, Clone, PartialEq)]
pub struct SyncRun {
    pub id: i64,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub trigger: Trigger,
    pub outcome: SyncOutcome,
    pub new_count: u32,
    pub unliked_count: u32,
    pub failed_count: u32,
    pub bytes_added: u64,
    pub error: Option<String>,
}

/// Pushed to every [`SyncRunner::subscribe`]r as one run progresses.
#[derive(Debug, Clone)]
pub enum SyncProgress {
    Started {
        trigger: Trigger,
    },
    /// Emitted once the likes-vs-catalogue diff is known.
    Planned {
        to_fetch: usize,
        to_mark_unliked: usize,
    },
    TrackDownloaded {
        track_id: i64,
    },
    TrackOverBudget {
        track_id: i64,
    },
    TrackFailed {
        track_id: i64,
        reason: String,
    },
    Finished {
        outcome: SyncOutcome,
    },
}

/// Everything that can go wrong *constructing* a [`SyncRunner`] or
/// *writing* a `sync_runs` row. Deliberately does not include per-track or
/// per-network failures during a run -- see the module doc's error
/// handling policy.
#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("failed to build the sync runner's HTTP client: {0}")]
    Build(#[source] reqwest::Error),
    #[error("failed to initialise the downloader: {0}")]
    DownloaderInit(#[source] DownloaderError),
    #[error("catalogue error: {0}")]
    Tracks(#[from] TracksError),
    #[error("sync_runs storage error: {0}")]
    Storage(#[source] sqlx::Error),
}

/// Result of [`SyncRunner::download_track`]: an ad-hoc, single-track fetch
/// outside a full sync pass (control-protocol `download`, T039). Mirrors
/// [`crate::sync::downloader::DownloadOutcome`] shape-for-shape but folds
/// in the catalogue upsert step above it, since the caller
/// (`aurlune-daemon`'s `control.rs`) only ever wants the resulting
/// [`TrackRow`] plus the byte count, not the two-step raw-metadata /
/// raw-download pipeline [`SyncRunner::download_new_tracks`] walks
/// internally for a whole batch.
#[derive(Debug, Clone, PartialEq)]
pub enum DownloadTrackOutcome {
    Downloaded {
        track: Box<TrackRow>,
        size_bytes: u64,
    },
    OverBudget {
        need: u64,
        free: u64,
    },
}

/// Everything that can go wrong servicing one [`SyncRunner::download_track`]
/// call.
#[derive(Debug, Error)]
pub enum DownloadTrackError {
    #[error("yandex request failed: {0}")]
    Client(#[from] ClientError),
    #[error("yandex returned no metadata for track {0}")]
    MetadataNotFound(i64),
    #[error("catalogue error: {0}")]
    Tracks(#[from] TracksError),
    #[error("could not resolve a direct download url: {0}")]
    Resolve(String),
    #[error("download failed: {0}")]
    Downloader(#[from] DownloaderError),
}

/// Tally kept while a run is in progress; folded into the `sync_runs`
/// `UPDATE` and the returned [`SyncRun`] once the run finishes. A small
/// struct rather than four loose locals passed around, so the storage
/// helper below stays under clippy's argument-count lint.
#[derive(Debug, Clone, Copy, Default)]
struct RunTally {
    new_count: u32,
    unliked_count: u32,
    failed_count: u32,
    /// Refused by the disk budget check, not a failure (see
    /// [`resolve_outcome_full`]): tracked separately so a run that hit the
    /// budget on every attempt is distinguishable from a run with nothing
    /// to fetch at all -- both otherwise leave `new_count`/`failed_count`
    /// at zero.
    over_budget_count: u32,
    bytes_added: u64,
}

/// Drives one sync pass end to end. Construct once per daemon (or per
/// test), reuse across runs.
pub struct SyncRunner {
    yandex: YandexClient,
    /// The same OAuth token `yandex` was built from -- see the module doc
    /// on why the download-info XML fetch needs it again directly.
    token: String,
    pool: SqlitePool,
    downloader: Downloader,
    /// Plain client for the non-JSON `downloadInfoUrl` XML fetch; `yandex`
    /// only ever decodes JSON via `get_json`.
    xml_http: reqwest::Client,
    progress: broadcast::Sender<SyncProgress>,
    /// `"https"` in production; overridable to `"http"` in tests so the
    /// resolved direct download URL can target a plain-HTTP wiremock
    /// server (see [`crate::yandex::download::DownloadTicket::direct_url_with_scheme`]).
    download_scheme: &'static str,
}

impl SyncRunner {
    /// A runner talking to the real Yandex Music API via `yandex`,
    /// writing into `collection_root`/`covers_dir` and `pool`.
    pub fn new(
        pool: SqlitePool,
        yandex: YandexClient,
        token: String,
        collection_root: PathBuf,
        covers_dir: PathBuf,
    ) -> Result<Self, RunnerError> {
        let downloader = Downloader::new(pool.clone(), collection_root, covers_dir)
            .map_err(RunnerError::DownloaderInit)?;
        let xml_http = reqwest::Client::builder()
            .build()
            .map_err(RunnerError::Build)?;
        let (progress, _receiver) = broadcast::channel(PROGRESS_CHANNEL_CAPACITY);

        Ok(Self {
            yandex,
            token,
            pool,
            downloader,
            xml_http,
            progress,
            download_scheme: "https",
        })
    }

    /// A fresh receiver of every [`SyncProgress`] event from this point
    /// on (`tokio::sync::broadcast`, per this task's proof requirement).
    pub fn subscribe(&self) -> broadcast::Receiver<SyncProgress> {
        self.progress.subscribe()
    }

    /// Test-only seam: routes the resolved direct download URL at
    /// `scheme` instead of the production default `"https"`. Public
    /// rather than `#[cfg(test)]`-gated for the same reason
    /// `Downloader::with_cover_scheme` is: this task's proof lives in an
    /// external `tests/sync_runner.rs` integration test.
    pub fn with_download_scheme(mut self, scheme: &'static str) -> Self {
        self.download_scheme = scheme;
        self
    }

    /// Test-only seam, forwarded to the inner [`Downloader`]: see
    /// `Downloader::with_cover_scheme`'s doc for why cover art needs the
    /// identical treatment as the audio URL above.
    pub fn with_cover_scheme(mut self, scheme: &'static str) -> Self {
        self.downloader = self.downloader.with_cover_scheme(scheme);
        self
    }

    /// `GET /account/status` -> uid, fetched fresh. T034's control-socket
    /// `like`/`unlike` need one outside of a sync pass (where
    /// [`Self::fetch_liked`] already produced one for free); this is the
    /// same single call, exposed for that caller rather than duplicated.
    /// Kept as a direct `get_json` call (rather than forwarding to
    /// [`likes::account_uid`]) since that one returns `LikesError`, not
    /// [`ClientError`], and this method's `Result<i64, ClientError>`
    /// signature is relied on by callers -- see this task's note on
    /// keeping signature changes minimal.
    pub async fn account_uid(&self) -> Result<i64, ClientError> {
        let account: AccountStatusResponse = self.yandex.get_json("/account/status", &[]).await?;
        Ok(account.result.account.uid)
    }

    /// The same `YandexClient` `self.yandex` already holds. Exposed so
    /// T034's control-socket `like`/`unlike` can call `yandex::likes::like`/
    /// `unlike` directly against the daemon's own configured API, without
    /// `aurlune-daemon` needing to know a token or a base URL at all.
    /// `yandex::likes` used to need its own client type for this (see that
    /// module's doc: folded onto `YandexClient` for
    /// `cce2e90f-d295-47c3-9fc8-2c5fcaf07e9b`).
    pub fn yandex_client(&self) -> &YandexClient {
        &self.yandex
    }

    /// `GET /search?text=&type=track&page=0&page-size=<limit>`
    /// (research.md R1), delegated to [`crate::yandex::search::search_tracks`]
    /// -- the actual query-building/decoding lives there, this is a thin
    /// forward so T034's control-socket `search.yandex` can reach it
    /// through the same `SyncRunner` it already holds for everything else
    /// that talks to Yandex, the same shape as [`Self::account_uid`] and
    /// [`Self::likes_http`] above.
    pub async fn search(&self, text: &str, limit: u32) -> Result<Vec<FullTrack>, ClientError> {
        search::search_tracks(&self.yandex, text, limit).await
    }

    /// Fetches, catalogues and downloads exactly one track outside a sync
    /// pass, for control-protocol `download` (T039: "by id or query,
    /// `source='claude'`, never liked"). Walks the same
    /// metadata/download-info/XML-ticket/budgeted-fetch chain
    /// [`Self::run`] walks for a whole batch, but for a single
    /// `(track_id, album_id)` pair the caller already resolved (from an
    /// explicit id, or the first hit of its own `Self::search` call for a
    /// free-text query).
    ///
    /// `liked` is computed here, not taken as a parameter: a `track_id`
    /// already in the catalogue keeps its own current `liked` flag --
    /// `download` must never flip an already-liked, already-synced track
    /// back to unliked just because someone asked to (re)fetch its file by
    /// id. Only a genuinely new row starts `liked = false`
    /// (data-model.md: "Claude-added: downloaded from the start, liked=0
    /// until an explicit like"). `source` needs no equivalent guard:
    /// `tracks::upsert`'s own `ON CONFLICT` clause never rewrites `source`
    /// on an existing row, only on first insert, so passing
    /// `TrackSource::Claude` unconditionally is safe.
    pub async fn download_track(
        &self,
        track_id: i64,
        album_id: i64,
        source: TrackSource,
    ) -> Result<DownloadTrackOutcome, DownloadTrackError> {
        let short = ShortTrack {
            id: track_id,
            album_id,
            timestamp: None,
        };
        let raw_tracks = self
            .fetch_full_tracks_raw(std::slice::from_ref(&short))
            .await?;
        let raw = raw_tracks
            .into_iter()
            .next()
            .ok_or(DownloadTrackError::MetadataNotFound(track_id))?;

        let liked = tracks::by_id(&self.pool, track_id)
            .await?
            .map(|existing| existing.liked)
            .unwrap_or(false);

        let now = Utc::now();
        let row = tracks::upsert(&self.pool, &raw, source, liked, now).await?;
        let track_number = extract_track_number(&raw);
        let item = self
            .build_download_item(&short, &row, track_number)
            .await
            .map_err(DownloadTrackError::Resolve)?;

        match self.downloader.fetch_one(&item, now).await? {
            DownloadOutcome::Downloaded { size_bytes, .. } => {
                let updated = tracks::by_id(&self.pool, track_id)
                    .await?
                    .ok_or(DownloadTrackError::MetadataNotFound(track_id))?;
                Ok(DownloadTrackOutcome::Downloaded {
                    track: Box::new(updated),
                    size_bytes,
                })
            }
            DownloadOutcome::OverBudget { need, free } => {
                Ok(DownloadTrackOutcome::OverBudget { need, free })
            }
        }
    }

    /// Runs one full sync pass and records it as a `sync_runs` row. See
    /// the module doc for the two-write bookkeeping and the error
    /// handling policy.
    pub async fn run(&self, trigger: Trigger) -> Result<SyncRun, RunnerError> {
        let started_at = Utc::now();
        let _ = self.progress.send(SyncProgress::Started { trigger });
        let run_id = self.insert_started_row(trigger, started_at).await?;

        let (uid, liked) = match self.fetch_liked().await {
            Ok(result) => result,
            Err(error) => {
                let outcome = if is_offline(&error) {
                    SyncOutcome::SkippedOffline
                } else {
                    SyncOutcome::Failed
                };
                return self
                    .finish_with_error(run_id, started_at, trigger, outcome, error.to_string())
                    .await;
            }
        };

        // The likes fetch above only just proved the machine is online, so
        // this is the right moment to drain any like/unlike calls a
        // previous offline run had to queue (spec FR-017). Best-effort:
        // never turns a sync run itself into a failure.
        self.retry_pending_likes(uid).await;

        let catalogue = tracks::all(&self.pool).await.map_err(RunnerError::Tracks)?;
        let plan = planner::plan(&liked, &catalogue);
        let _ = self.progress.send(SyncProgress::Planned {
            to_fetch: plan.to_fetch.len(),
            to_mark_unliked: plan.to_mark_unliked.len(),
        });

        let mut tally = RunTally::default();

        for id in &plan.to_mark_unliked {
            match tracks::mark_unliked(&self.pool, *id, started_at).await {
                Ok(()) => tally.unliked_count += 1,
                Err(error) => {
                    tracing::warn!(track_id = *id, %error, "mark_unliked failed during sync");
                }
            }
        }

        let mut error_message: Option<String> = None;
        if !plan.to_fetch.is_empty() {
            match self.fetch_full_tracks_raw(&plan.to_fetch).await {
                Ok(raw_tracks) => {
                    self.download_new_tracks(&plan.to_fetch, &raw_tracks, started_at, &mut tally)
                        .await;
                }
                Err(error) => {
                    tally.failed_count += u32::try_from(plan.to_fetch.len()).unwrap_or(u32::MAX);
                    error_message = Some(format!("batch metadata fetch failed: {error}"));
                }
            }
        }

        let outcome = resolve_outcome_full(&tally);
        let finished_at = Utc::now();
        self.finish_row(
            run_id,
            finished_at,
            outcome,
            &tally,
            error_message.as_deref(),
        )
        .await?;
        let _ = self.progress.send(SyncProgress::Finished { outcome });

        Ok(SyncRun {
            id: run_id,
            started_at,
            finished_at,
            trigger,
            outcome,
            new_count: tally.new_count,
            unliked_count: tally.unliked_count,
            failed_count: tally.failed_count,
            bytes_added: tally.bytes_added,
            error: error_message,
        })
    }

    /// Writes the `sync_runs` `UPDATE` for a run that never got past
    /// fetching likes (offline or a hard API failure) and returns the
    /// resulting [`SyncRun`] -- everything downstream of the likes fetch
    /// never ran, so every count stays zero.
    async fn finish_with_error(
        &self,
        run_id: i64,
        started_at: DateTime<Utc>,
        trigger: Trigger,
        outcome: SyncOutcome,
        error: String,
    ) -> Result<SyncRun, RunnerError> {
        let finished_at = Utc::now();
        let tally = RunTally::default();
        self.finish_row(run_id, finished_at, outcome, &tally, Some(&error))
            .await?;
        let _ = self.progress.send(SyncProgress::Finished { outcome });

        Ok(SyncRun {
            id: run_id,
            started_at,
            finished_at,
            trigger,
            outcome,
            new_count: 0,
            unliked_count: 0,
            failed_count: 0,
            bytes_added: 0,
            error: Some(error),
        })
    }

    /// Upserts every fetched track's raw JSON into the catalogue, resolves
    /// its download URL and downloads it, folding results into `tally` and
    /// pushing per-track [`SyncProgress`] events.
    async fn download_new_tracks(
        &self,
        to_fetch: &[ShortTrack],
        raw_tracks: &[Value],
        now: DateTime<Utc>,
        tally: &mut RunTally,
    ) {
        let mut items = Vec::with_capacity(raw_tracks.len());

        for raw in raw_tracks {
            let Some(id) = raw
                .get("id")
                .and_then(Value::as_str)
                .and_then(|text| text.parse::<i64>().ok())
            else {
                tally.failed_count += 1;
                continue;
            };
            let Some(short) = to_fetch.iter().find(|track| track.id == id) else {
                tally.failed_count += 1;
                continue;
            };

            let row = match tracks::upsert(&self.pool, raw, TrackSource::Sync, true, now).await {
                Ok(row) => row,
                Err(error) => {
                    tally.failed_count += 1;
                    tracing::warn!(track_id = id, %error, "catalogue upsert failed during sync");
                    continue;
                }
            };

            let track_number = extract_track_number(raw);
            match self.build_download_item(short, &row, track_number).await {
                Ok(item) => items.push(item),
                Err(reason) => {
                    tally.failed_count += 1;
                    let _ = self.progress.send(SyncProgress::TrackFailed {
                        track_id: id,
                        reason,
                    });
                }
            }
        }

        let outcomes = self.downloader.fetch_all(&items, now).await;
        for (track_id, outcome) in outcomes {
            match outcome {
                Ok(DownloadOutcome::Downloaded { size_bytes, .. }) => {
                    tally.new_count += 1;
                    tally.bytes_added += size_bytes;
                    let _ = self
                        .progress
                        .send(SyncProgress::TrackDownloaded { track_id });
                }
                Ok(DownloadOutcome::OverBudget { .. }) => {
                    tally.over_budget_count += 1;
                    let _ = self
                        .progress
                        .send(SyncProgress::TrackOverBudget { track_id });
                }
                Err(error) => {
                    tally.failed_count += 1;
                    let reason = error.to_string();
                    tracing::warn!(track_id, %reason, "download failed during sync");
                    let _ = self
                        .progress
                        .send(SyncProgress::TrackFailed { track_id, reason });
                }
            }
        }
    }

    /// `GET /account/status` then `GET /users/{uid}/likes/tracks`, per
    /// research.md R1. Returns the uid alongside the likes list since
    /// [`Self::retry_pending_likes`] needs it too, and this is the one
    /// call in a run that already pays for fetching it.
    async fn fetch_liked(&self) -> Result<(i64, Vec<ShortTrack>), ClientError> {
        let account: AccountStatusResponse = self.yandex.get_json("/account/status", &[]).await?;
        let uid = account.result.account.uid;
        let likes_path = format!("/users/{uid}/likes/tracks");
        let likes: LikesResponse = self.yandex.get_json(&likes_path, &[]).await?;
        Ok((uid, likes.result.library.tracks))
    }

    /// Drains `pending_likes` against the live API (spec FR-017: "retried
    /// on the next sync when offline"), against `self.yandex` directly now
    /// that `yandex::likes` is folded onto `YandexClient` instead of
    /// carrying its own self-contained HTTP client.
    ///
    /// Best-effort and infallible from the caller's point of view: a
    /// `pending_likes` row that still cannot reach Yandex just stays
    /// queued for the run after this one, and any storage error here is
    /// logged rather than turned into a run failure — a stuck retry queue
    /// must never block the rest of a sync.
    async fn retry_pending_likes(&self, uid: i64) {
        match likes::retry_pending(&self.yandex, &self.pool, uid).await {
            Ok(summary) if summary.retried > 0 || summary.still_pending > 0 => {
                tracing::info!(
                    retried = summary.retried,
                    still_pending = summary.still_pending,
                    "drained pending_likes during sync"
                );
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "pending_likes retry failed during sync");
            }
        }
    }

    /// `GET /tracks?track-ids=id:albumId,...`, batched by
    /// [`METADATA_BATCH_SIZE`] with [`METADATA_BATCH_SPACING`] between
    /// calls, returned as raw JSON objects (not a typed model) so
    /// [`tracks::upsert`] gets the whole provider object for `raw_json`,
    /// matching `sync/planner.rs`'s and `tests/downloader.rs`'s own
    /// convention of feeding `tracks::upsert` a `serde_json::Value`
    /// straight from the fixture/response.
    async fn fetch_full_tracks_raw(&self, items: &[ShortTrack]) -> Result<Vec<Value>, ClientError> {
        let mut out = Vec::with_capacity(items.len());
        for (batch_index, batch) in items.chunks(METADATA_BATCH_SIZE).enumerate() {
            if batch_index > 0 {
                tokio::time::sleep(METADATA_BATCH_SPACING).await;
            }
            let track_ids = batch
                .iter()
                .map(|track| format!("{}:{}", track.id, track.album_id))
                .collect::<Vec<_>>()
                .join(",");
            let response: Value = self
                .yandex
                .get_json("/tracks", &[("track-ids", track_ids.as_str())])
                .await?;
            let batch_items = response
                .get("result")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            out.extend(batch_items);
        }
        Ok(out)
    }

    /// `GET /tracks/{id}:{albumId}/download-info`, quality pick, then the
    /// `downloadInfoUrl` XML fetch and ticket resolution -- everything
    /// `sync/downloader.rs`'s module doc says the caller must do before
    /// handing it a plain `direct_url`. Returns a human-readable reason on
    /// any failure instead of propagating an error type, since a failure
    /// here is a per-track [`SyncProgress::TrackFailed`], not a reason to
    /// abort the whole run.
    async fn resolve_download(
        &self,
        track_id: i64,
        album_id: i64,
    ) -> Result<(DownloadInfo, String), String> {
        let path = format!("/tracks/{track_id}:{album_id}/download-info");
        let response: DownloadInfoResponse = self
            .yandex
            .get_json(&path, &[])
            .await
            .map_err(|error| format!("download-info fetch failed: {error}"))?;

        let candidates: Vec<DownloadInfo> = response
            .result
            .into_iter()
            .map(|entry| DownloadInfo {
                codec: entry.codec,
                bitrate_in_kbps: u32::try_from(entry.bitrate_in_kbps).unwrap_or(0),
                download_info_url: entry.download_info_url,
            })
            .collect();
        let picked = pick_quality(&candidates, Quality::Aac192)
            .ok_or_else(|| "download-info returned no usable candidates".to_string())?
            .clone();

        let xml = self
            .xml_http
            .get(&picked.download_info_url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("OAuth {}", self.token),
            )
            .send()
            .await
            .map_err(|error| format!("download-info XML fetch failed: {error}"))?
            .text()
            .await
            .map_err(|error| format!("download-info XML body read failed: {error}"))?;
        let ticket = DownloadTicket::from_xml(&xml)
            .map_err(|error| format!("download-info XML parse failed: {error}"))?;
        let direct_url = ticket.direct_url_with_scheme(self.download_scheme);

        Ok((picked, direct_url))
    }

    /// Builds one [`DownloadItem`] for `short`/`row`, resolving its
    /// download URL along the way.
    async fn build_download_item(
        &self,
        short: &ShortTrack,
        row: &TrackRow,
        track_number: Option<u32>,
    ) -> Result<DownloadItem, String> {
        let (picked, direct_url) = self.resolve_download(short.id, short.album_id).await?;

        Ok(DownloadItem {
            track_id: row.id,
            artist: row.artists.join(", "),
            album: row.album.clone(),
            track_number,
            title: row.title.clone(),
            ext: ext_for_codec(&picked.codec).to_string(),
            direct_url,
            codec: picked.codec.clone(),
            bitrate_kbps: i64::from(picked.bitrate_in_kbps),
            cover_uri: row.cover_uri.clone(),
        })
    }

    /// `INSERT`s a `sync_runs` row with just `started_at`/`trigger` and
    /// returns its id, so an in-progress run is visible to a `sync.status`
    /// reader before it finishes (see the module doc).
    async fn insert_started_row(
        &self,
        trigger: Trigger,
        started_at: DateTime<Utc>,
    ) -> Result<i64, RunnerError> {
        let result = sqlx::query("INSERT INTO sync_runs (started_at, \"trigger\") VALUES (?, ?)")
            .bind(started_at.to_rfc3339())
            .bind(trigger_to_sql(trigger))
            .execute(&self.pool)
            .await
            .map_err(RunnerError::Storage)?;
        Ok(result.last_insert_rowid())
    }

    /// `UPDATE`s the `sync_runs` row `run_id` with its final outcome and
    /// tallies.
    async fn finish_row(
        &self,
        run_id: i64,
        finished_at: DateTime<Utc>,
        outcome: SyncOutcome,
        tally: &RunTally,
        error: Option<&str>,
    ) -> Result<(), RunnerError> {
        sqlx::query(
            "UPDATE sync_runs SET finished_at = ?, outcome = ?, new_count = ?, \
             unliked_count = ?, failed_count = ?, bytes_added = ?, error = ? WHERE id = ?",
        )
        .bind(finished_at.to_rfc3339())
        .bind(outcome_to_sql(outcome))
        .bind(i64::from(tally.new_count))
        .bind(i64::from(tally.unliked_count))
        .bind(i64::from(tally.failed_count))
        .bind(i64::try_from(tally.bytes_added).unwrap_or(i64::MAX))
        .bind(error)
        .bind(run_id)
        .execute(&self.pool)
        .await
        .map_err(RunnerError::Storage)?;
        Ok(())
    }
}

/// research.md R9: "skipped and logged when offline" -- a transport-level
/// failure (connect/timeout/DNS) means no network, as opposed to
/// [`ClientError::Status`]/[`ClientError::Decode`], which mean the network
/// works but the API rejected or malformed the response (a real failure,
/// not an offline machine).
fn is_offline(error: &ClientError) -> bool {
    matches!(error, ClientError::Transport { .. })
}

/// `"aac"` -> `.m4a`, everything else (`"mp3"`, the fallback tier) -> the
/// literal codec name as the extension, matching `fixtures/README.md`'s
/// "Save as `.m4a` for aac, `.mp3` for mp3 fallback."
fn ext_for_codec(codec: &str) -> &'static str {
    match codec {
        "aac" => "m4a",
        _ => "mp3",
    }
}

/// `albums[0].trackPosition.index` from one raw `/tracks` JSON object, the
/// field `yandex::models::Album` does not expose (T014 kept it out since
/// nothing consumed it before this task). Read directly off the raw JSON
/// rather than adding the field to the shared model purely for this one
/// caller.
fn extract_track_number(raw: &Value) -> Option<u32> {
    raw.get("albums")?
        .as_array()?
        .first()?
        .get("trackPosition")?
        .get("index")?
        .as_u64()
        .and_then(|index| u32::try_from(index).ok())
}

/// Full precedence between the five outcomes this task names
/// (`skipped-offline` is decided earlier, in [`SyncRunner::run`], before a
/// [`RunTally`] even exists), given the run's tally:
///
/// - `failed_count == 0 && over_budget_count == 0` -> [`SyncOutcome::Ok`]
///   (covers both "everything succeeded" and "nothing to fetch").
/// - `new_count == 0 && failed_count == 0 && over_budget_count > 0` ->
///   [`SyncOutcome::OverBudget`] (every attempt was budget-refused, none
///   failed outright).
/// - `new_count == 0 && failed_count > 0` -> [`SyncOutcome::Failed`]
///   (nothing succeeded and at least one hard failure occurred, whether or
///   not some other attempt was also budget-refused).
/// - anything else (some successes alongside some failures and/or
///   budget-refusals) -> [`SyncOutcome::Partial`].
fn resolve_outcome_full(tally: &RunTally) -> SyncOutcome {
    match (tally.new_count, tally.failed_count, tally.over_budget_count) {
        (_, 0, 0) => SyncOutcome::Ok,
        (0, 0, over) if over > 0 => SyncOutcome::OverBudget,
        (0, failed, _) if failed > 0 => SyncOutcome::Failed,
        _ => SyncOutcome::Partial,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext_for_codec_maps_aac_to_m4a_and_everything_else_to_mp3() {
        assert_eq!(ext_for_codec("aac"), "m4a");
        assert_eq!(ext_for_codec("mp3"), "mp3");
        assert_eq!(ext_for_codec("flac"), "mp3");
    }

    #[test]
    fn extract_track_number_reads_the_first_albums_trackposition_index() {
        let raw = serde_json::json!({
            "albums": [
                {"trackPosition": {"volume": 1, "index": 6}}
            ]
        });
        assert_eq!(extract_track_number(&raw), Some(6));
    }

    #[test]
    fn extract_track_number_is_none_when_absent() {
        let raw = serde_json::json!({"albums": []});
        assert_eq!(extract_track_number(&raw), None);
        assert_eq!(extract_track_number(&serde_json::json!({})), None);
    }

    #[test]
    fn resolve_outcome_full_matches_the_documented_precedence() {
        assert_eq!(
            resolve_outcome_full(&RunTally {
                new_count: 0,
                failed_count: 0,
                ..Default::default()
            }),
            SyncOutcome::Ok,
            "nothing attempted"
        );
        assert_eq!(
            resolve_outcome_full(&RunTally {
                new_count: 3,
                failed_count: 0,
                ..Default::default()
            }),
            SyncOutcome::Ok,
            "everything succeeded"
        );
        assert_eq!(
            resolve_outcome_full(&RunTally {
                new_count: 2,
                failed_count: 1,
                ..Default::default()
            }),
            SyncOutcome::Partial,
            "mixed success and failure"
        );
        assert_eq!(
            resolve_outcome_full(&RunTally {
                new_count: 0,
                failed_count: 2,
                ..Default::default()
            }),
            SyncOutcome::Failed,
            "nothing succeeded, hard failures"
        );
        assert_eq!(
            resolve_outcome_full(&RunTally {
                new_count: 0,
                failed_count: 0,
                over_budget_count: 3,
                ..Default::default()
            }),
            SyncOutcome::OverBudget,
            "every attempt refused by the disk budget, no hard failures"
        );
        assert_eq!(
            resolve_outcome_full(&RunTally {
                new_count: 1,
                failed_count: 0,
                over_budget_count: 1,
                ..Default::default()
            }),
            SyncOutcome::Partial,
            "some succeeded, some budget-refused"
        );
    }

    #[test]
    fn is_offline_is_true_only_for_a_transport_error() {
        let transport = ClientError::Transport {
            url: "http://example.invalid/ping".to_string(),
            source: build_reqwest_error(),
        };
        assert!(is_offline(&transport));
    }

    /// A `reqwest::Error` cannot be constructed directly outside the
    /// crate; the cheapest way to get a real one for this unit test is to
    /// actually attempt a request to an address nothing listens on.
    fn build_reqwest_error() -> reqwest::Error {
        // `reqwest::blocking` is not a dependency; instead reuse
        // `futures::executor::block_on`-free trick: build the error inline
        // via a tiny blocking runtime, since this is a `#[test]`, not
        // `#[tokio::test]`, and must stay fast and dependency-free.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build a tiny current-thread runtime for this one error");
        runtime.block_on(async {
            reqwest::Client::new()
                .get("http://127.0.0.1:1")
                .send()
                .await
                .expect_err("connecting to a closed port must fail")
        })
    }
}
