//! Likes list fetch and like/unlike remote calls.
//!
//! T014 (`yandex::client` / `yandex::models`) is being written concurrently
//! by another executor; at the time this module was built both files were
//! still empty stand-ins (doc comment only). To stay independently
//! compilable and testable, this module defines its own minimal HTTP client
//! (`LikesHttp`) and DTOs (`ShortTrack`, `FullTrack`) instead of reaching
//! into `client.rs` / `models.rs`. **The integrator should fold these into
//! the shared `YandexClient` / model types once T014 lands and delete the
//! duplicates here** — see the T015 task report for the exact list.
//!
//! T033 adds [`like`]/[`unlike`] on top of the same self-contained
//! `LikesHttp` (still not folded — see `au search aurlune:phase3-integrator`
//! for the integrator's note deferring the fold to after phases 4-9), plus
//! the `pending_likes` retry queue (spec FR-017): a live like/unlike call
//! that fails (offline, or Yandex rejects it) is recorded in
//! `migrations/0002_pending_likes.sql` instead of being lost, and
//! [`retry_pending`] drains that table — called from `sync/runner.rs` once
//! a sync run's likes fetch proves the machine is online again.

use std::time::Duration;

use chrono::Utc;
use serde::Deserialize;
use sqlx::{Row, SqlitePool};

/// Yandex batches full-track metadata lookups at most this many ids per call
/// (research.md R1/R12).
const BATCH_SIZE: usize = 50;
/// Spacing between successive metadata batch calls (research.md R1/R12).
const BATCH_SPACING: Duration = Duration::from_millis(100);

const DESKTOP_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0 Safari/537.36";

#[derive(Debug, thiserror::Error)]
pub enum LikesError {
    #[error("request to Yandex failed: {0}")]
    Request(#[source] reqwest::Error),
    #[error("Yandex responded with status {0}")]
    Status(u16),
    #[error("failed to decode Yandex response: {0}")]
    Decode(#[source] reqwest::Error),
    #[error("pending-likes catalogue storage error: {0}")]
    Db(#[source] sqlx::Error),
}

/// Minimal stand-in for the shared Yandex HTTP client that T014 owns
/// (`OAuth` header, desktop user agent, injectable base URL for tests).
pub struct LikesHttp {
    http: reqwest::Client,
    base_url: String,
    token: String,
}

impl LikesHttp {
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url: base_url.into(),
            token: token.into(),
        }
    }

    async fn get_json<T>(&self, path_and_query: &str) -> Result<T, LikesError>
    where
        T: serde::de::DeserializeOwned,
    {
        let url = format!("{}{}", self.base_url, path_and_query);
        let response = self
            .http
            .get(url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("OAuth {}", self.token),
            )
            .header(reqwest::header::USER_AGENT, DESKTOP_USER_AGENT)
            .send()
            .await
            .map_err(LikesError::Request)?;
        let status = response.status();
        if !status.is_success() {
            return Err(LikesError::Status(status.as_u16()));
        }
        response.json::<T>().await.map_err(LikesError::Decode)
    }

    /// `POST path_and_query` with a form-urlencoded `body` (research.md
    /// R1's `track-ids=id:albumId` shape for like/unlike). Only the status
    /// matters to callers here — success or not — so unlike [`get_json`]
    /// there is no response body to decode.
    async fn post_form(&self, path_and_query: &str, body: &str) -> Result<(), LikesError> {
        let url = format!("{}{}", self.base_url, path_and_query);
        let response = self
            .http
            .post(url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("OAuth {}", self.token),
            )
            .header(reqwest::header::USER_AGENT, DESKTOP_USER_AGENT)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body.to_string())
            .send()
            .await
            .map_err(LikesError::Request)?;
        let status = response.status();
        if !status.is_success() {
            return Err(LikesError::Status(status.as_u16()));
        }
        Ok(())
    }
}

/// A liked track as returned by `/users/{uid}/likes/tracks`: id + album id
/// only (the `id:albumId` pair every other endpoint wants).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct ShortTrack {
    #[serde(deserialize_with = "id_from_str")]
    pub id: i64,
    #[serde(rename = "albumId", deserialize_with = "id_from_str")]
    pub album_id: i64,
}

/// Minimal projection of a `/tracks` full-track response, enough to prove
/// batching; the full field set (artists, album, genre, lyrics, ...) belongs
/// in T014's `models.rs`.
#[derive(Debug, Clone, Deserialize)]
pub struct FullTrack {
    #[serde(deserialize_with = "id_from_str")]
    pub id: i64,
    pub title: String,
}

/// Yandex ids arrive as JSON strings (`"108088677"`); accept a bare number
/// too so this survives if that ever changes.
fn id_from_str<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum IdRepr {
        Str(String),
        Num(i64),
    }
    match IdRepr::deserialize(deserializer)? {
        IdRepr::Str(s) => s.parse().map_err(serde::de::Error::custom),
        IdRepr::Num(n) => Ok(n),
    }
}

#[derive(Debug, Deserialize)]
struct AccountStatusResponse {
    result: AccountStatusResult,
}

#[derive(Debug, Deserialize)]
struct AccountStatusResult {
    account: AccountStatusAccount,
}

#[derive(Debug, Deserialize)]
struct AccountStatusAccount {
    uid: i64,
}

/// `GET /account/status` -> `result.account.uid`.
pub async fn account_uid(http: &LikesHttp) -> Result<i64, LikesError> {
    let response: AccountStatusResponse = http.get_json("/account/status").await?;
    Ok(response.result.account.uid)
}

#[derive(Debug, Deserialize)]
struct LikesTracksResponse {
    result: LikesTracksResult,
}

#[derive(Debug, Deserialize)]
struct LikesTracksResult {
    library: LikesLibrary,
}

#[derive(Debug, Deserialize)]
struct LikesLibrary {
    tracks: Vec<ShortTrack>,
}

/// `GET /users/{uid}/likes/tracks` -> `result.library.tracks[]`.
pub async fn liked_short(http: &LikesHttp, uid: i64) -> Result<Vec<ShortTrack>, LikesError> {
    let path = format!("/users/{uid}/likes/tracks");
    let response: LikesTracksResponse = http.get_json(&path).await?;
    Ok(response.result.library.tracks)
}

#[derive(Debug, Deserialize)]
struct FullTracksResponse {
    result: Vec<FullTrack>,
}

/// `GET /tracks?track-ids=id:albumId,...`, batched by `BATCH_SIZE` with
/// `BATCH_SPACING` between calls (research.md R1/R12: be polite to an
/// undocumented API; no rate limit is documented but mediasave's history
/// shows 429s under bursts).
pub async fn tracks_full(
    http: &LikesHttp,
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
        let path = format!("/tracks?track-ids={track_ids}");
        let response: FullTracksResponse = http.get_json(&path).await?;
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
    http: &LikesHttp,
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
    http: &LikesHttp,
    pool: &SqlitePool,
    uid: i64,
    track_id: i64,
    album_id: i64,
) -> Result<RemoteOutcome, LikesError> {
    set_remote(http, pool, uid, track_id, album_id, LikeAction::Unlike).await
}

async fn set_remote(
    http: &LikesHttp,
    pool: &SqlitePool,
    uid: i64,
    track_id: i64,
    album_id: i64,
    action: LikeAction,
) -> Result<RemoteOutcome, LikesError> {
    let path = format!("/users/{uid}/likes/tracks/{}", action.endpoint_segment());
    let body = format!("track-ids={track_id}:{album_id}");
    match http.post_form(&path, &body).await {
        Ok(()) => Ok(RemoteOutcome::Ok),
        Err(_request_error) => {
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
    http: &LikesHttp,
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
        match http.post_form(&path, &body).await {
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
