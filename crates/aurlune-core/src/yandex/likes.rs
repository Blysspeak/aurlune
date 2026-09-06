//! Likes list fetch and like/unlike remote calls.
//!
//! Folded onto the canonical [`crate::yandex::client::YandexClient`] and
//! [`crate::yandex::models`] (integrator note `aurlune:phase3-integrator:T014-T022`
//! plus task `cce2e90f-d295-47c3-9fc8-2c5fcaf07e9b`): this module used to
//! carry its own private HTTP client (`LikesHttp`) and DTOs (`ShortTrack`,
//! `FullTrack`) because it was written while `client.rs`/`models.rs` were
//! still empty stand-ins. Both are gone now -- every function here takes
//! `&YandexClient` and returns/accepts `yandex::models` types. `YandexClient`
//! gained [`crate::yandex::client::YandexClient::post_form`] for this fold,
//! since `like`/`unlike` need a form-urlencoded `POST` that `get_json`
//! doesn't cover.
//!
//! [`like`]/[`unlike`] also own the `pending_likes` retry queue (spec
//! FR-017): a live like/unlike call that fails (offline, or Yandex rejects
//! it) is recorded in `migrations/0002_pending_likes.sql` instead of being
//! lost, and [`retry_pending`] drains that table -- called from
//! `sync/runner.rs` once a sync run's likes fetch proves the machine is
//! online again.

use chrono::Utc;
use sqlx::{Row, SqlitePool};

use crate::yandex::client::{ClientError, YandexClient};
use crate::yandex::models::{
    AccountStatusResponse, FullTrack, LikesResponse, ShortTrack, TracksBatchResponse,
};

/// Yandex batches full-track metadata lookups at most this many ids per
/// call (research.md R1/R12).
const BATCH_SIZE: usize = 50;
/// Spacing between successive metadata batch calls (research.md R1/R12).
const BATCH_SPACING: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
pub enum LikesError {
    #[error("Yandex Music API request failed: {0}")]
    Client(#[from] ClientError),
    #[error("pending-likes catalogue storage error: {0}")]
    Db(#[source] sqlx::Error),
}

/// `GET /account/status` -> `result.account.uid`.
pub async fn account_uid(http: &YandexClient) -> Result<i64, LikesError> {
    let response: AccountStatusResponse = http.get_json("/account/status", &[]).await?;
    Ok(response.result.account.uid)
}

/// `GET /users/{uid}/likes/tracks` -> `result.library.tracks[]`.
pub async fn liked_short(http: &YandexClient, uid: i64) -> Result<Vec<ShortTrack>, LikesError> {
    let path = format!("/users/{uid}/likes/tracks");
    let response: LikesResponse = http.get_json(&path, &[]).await?;
    Ok(response.result.library.tracks)
}

/// `GET /tracks?track-ids=id:albumId,...`, batched by `BATCH_SIZE` with
/// `BATCH_SPACING` between calls (research.md R1/R12: be polite to an
/// undocumented API; no rate limit is documented but mediasave's history
/// shows 429s under bursts).
pub async fn tracks_full(
    http: &YandexClient,
    ids: &[ShortTrack],
) -> Result<Vec<FullTrack>, LikesError> {
    let mut out = Vec::with_capacity(ids.len());
    for (batch_index, batch) in ids.chunks(BATCH_SIZE).enumerate() {
        if batch_index > 0 {
            tokio::time::sleep(BATCH_SPACING).await;
        }
        let track_ids = batch
            .iter()
            .map(|t| format!("{}:{}", t.id, t.album_id))
            .collect::<Vec<_>>()
            .join(",");
        let response: TracksBatchResponse = http
            .get_json("/tracks", &[("track-ids", track_ids.as_str())])
            .await?;
        out.extend(response.result);
    }
    Ok(out)
}

/// Which remote mutation a queued `pending_likes` row should retry (spec
/// FR-017); also picks the `/users/{uid}/likes/tracks/{..}` path segment
/// (research.md R1: `add-multiple` for like, `remove` for unlike) and the
/// `pending_likes.action` text value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LikeAction {
    Like,
    Unlike,
}

impl LikeAction {
    fn endpoint_segment(self) -> &'static str {
        match self {
            LikeAction::Like => "add-multiple",
            LikeAction::Unlike => "remove",
        }
    }

    fn sql_value(self) -> &'static str {
        match self {
            LikeAction::Like => "like",
            LikeAction::Unlike => "unlike",
        }
    }

    fn from_sql(value: &str) -> Option<Self> {
        match value {
            "like" => Some(LikeAction::Like),
            "unlike" => Some(LikeAction::Unlike),
            _ => None,
        }
    }
}

/// `remote` field of the control-protocol `like`/`unlike` response
/// (contracts/control-protocol.md: `{track_id, liked, remote: "ok" or
/// "pending"}`) — the live call reached Yandex, or it failed and was
/// queued in `pending_likes` for the next sync (spec FR-017).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteOutcome {
    Ok,
    Pending,
}

/// `POST /users/{uid}/likes/tracks/add-multiple`, form body
/// `track-ids=id:albumId` (research.md R1). On failure (offline or a
/// non-2xx from Yandex) the attempt is recorded in `pending_likes` and
/// `Ok(RemoteOutcome::Pending)` is returned instead of an error: FR-017
/// requires the local like to stand regardless of whether Yandex could be
/// reached, only reporting the remote state as pending.
pub async fn like(
    http: &YandexClient,
    pool: &SqlitePool,
    uid: i64,
    track_id: i64,
    album_id: i64,
) -> Result<RemoteOutcome, LikesError> {
    set_remote(http, pool, uid, track_id, album_id, LikeAction::Like).await
}

/// `POST /users/{uid}/likes/tracks/remove`, same body shape and queueing
/// rule as [`like`].
pub async fn unlike(
    http: &YandexClient,
    pool: &SqlitePool,
    uid: i64,
    track_id: i64,
    album_id: i64,
) -> Result<RemoteOutcome, LikesError> {
    set_remote(http, pool, uid, track_id, album_id, LikeAction::Unlike).await
}

async fn set_remote(
    http: &YandexClient,
    pool: &SqlitePool,
    uid: i64,
    track_id: i64,
    album_id: i64,
    action: LikeAction,
) -> Result<RemoteOutcome, LikesError> {
    let path = format!("/users/{uid}/likes/tracks/{}", action.endpoint_segment());
    let body = format!("track-ids={track_id}:{album_id}");
    match http.post_form(&path, body).await {
        Ok(()) => Ok(RemoteOutcome::Ok),
        Err(_client_error) => {
            enqueue_pending(pool, track_id, album_id, action).await?;
            Ok(RemoteOutcome::Pending)
        }
    }
}

/// Records one failed like/unlike attempt in `pending_likes` for
/// [`retry_pending`] to pick up later.
async fn enqueue_pending(
    pool: &SqlitePool,
    track_id: i64,
    album_id: i64,
    action: LikeAction,
) -> Result<(), LikesError> {
    sqlx::query(
        "INSERT INTO pending_likes (track_id, album_id, action, created_at, attempts) \
         VALUES (?, ?, ?, ?, 0)",
    )
    .bind(track_id)
    .bind(album_id)
    .bind(action.sql_value())
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .map_err(LikesError::Db)?;
    Ok(())
}

/// Outcome of one [`retry_pending`] pass: how many queued actions finally
/// reached Yandex (and were removed from `pending_likes`) versus how many
/// are still stuck and remain queued for the next sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RetrySummary {
    pub retried: u32,
    pub still_pending: u32,
}

/// Drains `pending_likes` against the live API, oldest first. Called once
/// per sync run from `sync/runner.rs`, right after a successful likes
/// fetch has already proven the machine is online — spec FR-017: "retried
/// on the next sync when offline".
pub async fn retry_pending(
    http: &YandexClient,
    pool: &SqlitePool,
    uid: i64,
) -> Result<RetrySummary, LikesError> {
    let rows = sqlx::query("SELECT id, track_id, album_id, action FROM pending_likes ORDER BY id")
        .fetch_all(pool)
        .await
        .map_err(LikesError::Db)?;

    let mut summary = RetrySummary::default();
    for row in rows {
        let id: i64 = row.try_get("id").map_err(LikesError::Db)?;
        let track_id: i64 = row.try_get("track_id").map_err(LikesError::Db)?;
        let album_id: i64 = row.try_get("album_id").map_err(LikesError::Db)?;
        let action_raw: String = row.try_get("action").map_err(LikesError::Db)?;

        let Some(action) = LikeAction::from_sql(&action_raw) else {
            // Corrupt row (hand-edited DB / future schema drift): count it
            // as still-pending rather than looping on it forever or
            // failing the whole drain.
            summary.still_pending += 1;
            continue;
        };

        let path = format!("/users/{uid}/likes/tracks/{}", action.endpoint_segment());
        let body = format!("track-ids={track_id}:{album_id}");
        match http.post_form(&path, body).await {
            Ok(()) => {
                sqlx::query("DELETE FROM pending_likes WHERE id = ?")
                    .bind(id)
                    .execute(pool)
                    .await
                    .map_err(LikesError::Db)?;
                summary.retried += 1;
            }
            Err(error) => {
                sqlx::query(
                    "UPDATE pending_likes SET attempts = attempts + 1, last_error = ? WHERE id = ?",
                )
                .bind(error.to_string())
                .bind(id)
                .execute(pool)
                .await
                .map_err(LikesError::Db)?;
                summary.still_pending += 1;
            }
        }
    }

    Ok(summary)
}
