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

use std::time::Duration;

use serde::Deserialize;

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
