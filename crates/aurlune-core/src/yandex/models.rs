//! Serde models for Yandex track/album/search JSON responses.
//!
//! Field coverage follows research.md R1 and the redacted fixtures in
//! `tests/fixtures/` (see `tests/yandex_models.rs`, the proof for this
//! module). Every struct is deliberately lenient: unknown JSON fields are
//! ignored (the default for a derived `Deserialize` with no
//! `deny_unknown_fields`), and fields the API may omit are `Option`.
//!
//! Yandex serialises the same logical id sometimes as a JSON string
//! (`likes/tracks`, batched `/tracks`) and sometimes as a bare JSON number
//! (`/search`); [`flexible_i64`] accepts either shape so callers never have
//! to care which endpoint produced the value.

use serde::{Deserialize, Deserializer};

/// Parse an id field that Yandex may serialise as a JSON string or a JSON
/// number into an `i64`.
fn flexible_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum IdShape {
        Number(i64),
        Text(String),
    }

    match IdShape::deserialize(deserializer)? {
        IdShape::Number(id) => Ok(id),
        IdShape::Text(text) => text.parse().map_err(serde::de::Error::custom),
    }
}

/// `GET /account/status` response envelope.
#[derive(Debug, Clone, Deserialize)]
pub struct AccountStatusResponse {
    pub result: AccountStatusResult,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AccountStatusResult {
    pub account: Account,
}

/// Only `uid` is consumed by any planned client code (research.md R1); the
/// rest are kept as `Option` for completeness, not because anything reads
/// them yet.
#[derive(Debug, Clone, Deserialize)]
pub struct Account {
    #[serde(deserialize_with = "flexible_i64")]
    pub uid: i64,
    pub region: Option<i64>,
    #[serde(rename = "regionCode")]
    pub region_code: Option<String>,
    #[serde(rename = "serviceAvailable")]
    pub service_available: Option<bool>,
}

/// `GET /users/{uid}/likes/tracks` response envelope.
#[derive(Debug, Clone, Deserialize)]
pub struct LikesResponse {
    pub result: LikesResult,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LikesResult {
    pub library: Library,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Library {
    #[serde(deserialize_with = "flexible_i64")]
    pub uid: i64,
    pub revision: Option<i64>,
    #[serde(rename = "playlistUuid")]
    pub playlist_uuid: Option<String>,
    pub tracks: Vec<ShortTrack>,
}

/// One row of the likes list: just enough to diff against the catalogue
/// (`sync/planner.rs`); the full metadata comes from a batched `/tracks`
/// call keyed by `id:album_id` pairs.
#[derive(Debug, Clone, Deserialize)]
pub struct ShortTrack {
    #[serde(deserialize_with = "flexible_i64")]
    pub id: i64,
    /// data-model.md: "0 if unknown" -- defaults to 0 when Yandex omits it
    /// rather than failing the whole batch.
    #[serde(rename = "albumId", default, deserialize_with = "flexible_i64")]
    pub album_id: i64,
    pub timestamp: Option<String>,
}

/// An artist as embedded in a track or album object.
#[derive(Debug, Clone, Deserialize)]
pub struct Artist {
    #[serde(deserialize_with = "flexible_i64")]
    pub id: i64,
    pub name: String,
}

/// An album as embedded in a full track's `albums[]`.
#[derive(Debug, Clone, Deserialize)]
pub struct Album {
    #[serde(deserialize_with = "flexible_i64")]
    pub id: i64,
    pub title: Option<String>,
    pub genre: Option<String>,
    pub year: Option<i32>,
    #[serde(rename = "coverUri")]
    pub cover_uri: Option<String>,
    /// `"explicit"` when present, per data-model.md's `explicit` column;
    /// absent entirely on a clean album (see fixtures/README.md's драма
    /// case).
    #[serde(rename = "contentWarning")]
    pub content_warning: Option<String>,
}

/// `lyricsInfo` on a full track: sync/text lyric availability, distinct
/// from the coarser top-level `lyricsAvailable` flag.
#[derive(Debug, Clone, Deserialize)]
pub struct LyricsInfo {
    #[serde(rename = "hasAvailableSyncLyrics")]
    pub has_available_sync_lyrics: Option<bool>,
    #[serde(rename = "hasAvailableTextLyrics")]
    pub has_available_text_lyrics: Option<bool>,
}

/// A full track object, as returned by both the batched `/tracks` lookup
/// and `/search`. The two endpoints serialise `id` differently (string vs
/// number, see the module doc) but are otherwise the same shape.
#[derive(Debug, Clone, Deserialize)]
pub struct FullTrack {
    #[serde(deserialize_with = "flexible_i64")]
    pub id: i64,
    pub title: String,
    #[serde(default)]
    pub artists: Vec<Artist>,
    #[serde(default)]
    pub albums: Vec<Album>,
    #[serde(rename = "durationMs")]
    pub duration_ms: Option<i64>,
    #[serde(rename = "coverUri")]
    pub cover_uri: Option<String>,
    #[serde(rename = "lyricsAvailable")]
    pub lyrics_available: Option<bool>,
    #[serde(rename = "lyricsInfo")]
    pub lyrics_info: Option<LyricsInfo>,
    /// `/search` puts `contentWarning` directly on the track as well as
    /// inside `albums[]` (batched `/tracks` only has the album-level one,
    /// see [`Album::content_warning`]).
    #[serde(rename = "contentWarning")]
    pub content_warning: Option<String>,
    pub available: Option<bool>,
}

/// `GET /tracks?track-ids=...` batched response envelope: a bare array of
/// full tracks, in request order.
#[derive(Debug, Clone, Deserialize)]
pub struct TracksBatchResponse {
    pub result: Vec<FullTrack>,
}

/// `GET /search?type=track` response envelope.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchResponse {
    pub result: SearchResult,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchResult {
    #[serde(rename = "type")]
    pub result_type: Option<String>,
    pub text: Option<String>,
    pub tracks: Option<SearchTracks>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchTracks {
    pub total: Option<i64>,
    #[serde(rename = "perPage")]
    pub per_page: Option<i64>,
    #[serde(default)]
    pub results: Vec<FullTrack>,
}

/// `GET /tracks/{id}:{albumId}/download-info` response envelope.
#[derive(Debug, Clone, Deserialize)]
pub struct DownloadInfoResponse {
    pub result: Vec<DownloadInfoEntry>,
}

/// One quality/codec option for a track; `download.rs` (T016) picks among
/// these and derives the direct URL from `download_info_url`.
#[derive(Debug, Clone, Deserialize)]
pub struct DownloadInfoEntry {
    pub codec: String,
    #[serde(rename = "bitrateInKbps")]
    pub bitrate_in_kbps: i64,
    #[serde(rename = "downloadInfoUrl")]
    pub download_info_url: String,
    pub gain: Option<bool>,
    pub preview: Option<bool>,
    pub direct: Option<bool>,
}
