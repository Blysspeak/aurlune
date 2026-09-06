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
///
/// `Deserialize` is hand-written rather than derived (see
/// [`FullTrackFields`] below): a real `/search` response has been observed
/// to repeat the `albums` key twice inside one track object (T033's live
/// smoke run against the real API, `au search "duplicate field albums"`),
/// and serde-derive's generated visitor rejects any repeated field with
/// `"duplicate field albums"` because it streams the map directly off the
/// wire deserializer. Routing through [`serde_json::Value`] first sidesteps
/// that: building the `Value`'s map is a plain `insert`, so a repeated key
/// collapses to its last occurrence (matching every other JSON
/// implementation's undefined-but-conventional behaviour) before
/// `FullTrackFields`'s derived impl ever sees the map.
#[derive(Debug, Clone)]
pub struct FullTrack {
    pub id: i64,
    pub title: String,
    pub artists: Vec<Artist>,
    pub albums: Vec<Album>,
    pub duration_ms: Option<i64>,
    pub cover_uri: Option<String>,
    pub lyrics_available: Option<bool>,
    pub lyrics_info: Option<LyricsInfo>,
    /// `/search` puts `contentWarning` directly on the track as well as
    /// inside `albums[]` (batched `/tracks` only has the album-level one,
    /// see [`Album::content_warning`]).
    pub content_warning: Option<String>,
    pub available: Option<bool>,
}

/// The actual wire shape of [`FullTrack`], derived so serde does the field
/// mapping; only reached via an already-deduplicated [`serde_json::Value`]
/// (see [`FullTrack`]'s `Deserialize` impl below), never directly off the
/// wire deserializer.
#[derive(Debug, Clone, Deserialize)]
struct FullTrackFields {
    #[serde(deserialize_with = "flexible_i64")]
    id: i64,
    title: String,
    #[serde(default)]
    artists: Vec<Artist>,
    #[serde(default)]
    albums: Vec<Album>,
    #[serde(rename = "durationMs")]
    duration_ms: Option<i64>,
    #[serde(rename = "coverUri")]
    cover_uri: Option<String>,
    #[serde(rename = "lyricsAvailable")]
    lyrics_available: Option<bool>,
    #[serde(rename = "lyricsInfo")]
    lyrics_info: Option<LyricsInfo>,
    #[serde(rename = "contentWarning")]
    content_warning: Option<String>,
    available: Option<bool>,
}

impl<'de> Deserialize<'de> for FullTrack {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let fields = FullTrackFields::deserialize(value).map_err(serde::de::Error::custom)?;
        Ok(FullTrack {
            id: fields.id,
            title: fields.title,
            artists: fields.artists,
            albums: fields.albums,
            duration_ms: fields.duration_ms,
            cover_uri: fields.cover_uri,
            lyrics_available: fields.lyrics_available,
            lyrics_info: fields.lyrics_info,
            content_warning: fields.content_warning,
            available: fields.available,
        })
    }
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
