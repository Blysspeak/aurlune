//! Track upsert, mark_downloaded/mark_unliked, lang override, lookup and local search/pool queries.
//!
//! `src/yandex/models.rs` is still an empty stub (T014 has not landed), so
//! [`upsert`] deserialises the Yandex `/tracks?track-ids=...` batch shape
//! (research.md R1) into a small local [`YandexTrackJson`] rather than a
//! shared model. When T014 introduces the real `yandex::models` types this
//! local struct should be deleted and callers should build the same
//! `serde_json::Value` from the shared model (or `upsert` should be
//! retargeted at the typed struct directly) — whichever keeps `raw_json`
//! (the *whole* provider object, not just the fields we parse) intact.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use thiserror::Error;

use crate::protocol::{LangClass, TrackSource};

/// Failure reading, writing or decoding a catalogue track.
#[derive(Debug, Error)]
pub enum TracksError {
    #[error("catalogue storage error: {0}")]
    Storage(#[source] sqlx::Error),
    #[error("failed to deserialise Yandex track JSON: {0}")]
    Deserialize(#[source] serde_json::Error),
    #[error("Yandex track id {0:?} is not a valid integer")]
    InvalidTrackId(String),
    #[error("track {0} not found in catalogue")]
    NotFound(i64),
    #[error(
        "track {0} has source='claude' and cannot be marked unliked (data-model.md invariant: \
         source='claude' tracks are never touched by unlike-marking)"
    )]
    ClaudeSourceProtected(i64),
    #[error("catalogue column {column} holds a value outside its declared CHECK set: {value:?}")]
    Corrupt { column: &'static str, value: String },
}

/// Minimal shape of one entry from the Yandex `/tracks?track-ids=...` batch
/// response (research.md R1), just the fields `upsert` needs. Note `id` is
/// a JSON string in the real API (`tests/fixtures/tracks_batch.json`), not
/// a number.
#[derive(Debug, Clone, Deserialize)]
struct YandexTrackJson {
    id: String,
    title: String,
    #[serde(default)]
    artists: Vec<YandexArtistJson>,
    #[serde(default)]
    albums: Vec<YandexAlbumJson>,
    #[serde(rename = "durationMs", default)]
    duration_ms: Option<i64>,
    #[serde(rename = "coverUri", default)]
    cover_uri: Option<String>,
    #[serde(rename = "lyricsAvailable", default)]
    lyrics_available: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct YandexArtistJson {
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct YandexAlbumJson {
    id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    genre: Option<String>,
    #[serde(default)]
    year: Option<i32>,
    #[serde(rename = "contentWarning", default)]
    content_warning: Option<String>,
}

/// One row of the `tracks` table (data-model.md `tracks`), as read back by
/// [`by_id`], [`search_local`] and [`pool`]. Distinct from the wire DTO
/// [`crate::protocol::Track`]: this is a plain catalogue row, not the
/// projection sent to clients.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackRow {
    pub id: i64,
    pub album_id: i64,
    pub title: String,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub year: Option<i32>,
    pub duration_ms: Option<i64>,
    pub explicit: bool,
    pub has_lyrics: bool,
    pub lyrics_lang: Option<String>,
    pub cover_uri: Option<String>,
    pub lang_class: LangClass,
    pub lang_override: Option<LangClass>,
    pub liked: bool,
    pub liked_at: Option<String>,
    pub unliked_at: Option<String>,
    pub source: TrackSource,
    pub added_at: String,
    pub file_path: Option<String>,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<i64>,
    pub size_bytes: Option<i64>,
    pub downloaded_at: Option<String>,
}

impl TrackRow {
    /// `COALESCE(lang_override, lang_class)` (data-model.md `Derived`).
    pub fn effective_lang(&self) -> LangClass {
        self.lang_override.unwrap_or(self.lang_class)
    }
}

fn lang_to_sql(lang: LangClass) -> &'static str {
    match lang {
        LangClass::Ru => "ru",
        LangClass::Other => "other",
    }
}

fn lang_from_sql(raw: &str) -> Result<LangClass, TracksError> {
    match raw {
        "ru" => Ok(LangClass::Ru),
        "other" => Ok(LangClass::Other),
        _ => Err(TracksError::Corrupt {
            column: "lang_class/lang_override",
            value: raw.to_string(),
        }),
    }
}

fn source_to_sql(source: TrackSource) -> &'static str {
    match source {
        TrackSource::Sync => "sync",
        TrackSource::Claude => "claude",
        TrackSource::Manual => "manual",
    }
}

fn source_from_sql(raw: &str) -> Result<TrackSource, TracksError> {
    match raw {
        "sync" => Ok(TrackSource::Sync),
        "claude" => Ok(TrackSource::Claude),
        "manual" => Ok(TrackSource::Manual),
        _ => Err(TracksError::Corrupt {
            column: "source",
            value: raw.to_string(),
        }),
    }
}

/// Maps one `SELECT * FROM tracks` row to a [`TrackRow`], reporting the
/// offending column on a value outside its CHECK set instead of panicking
/// (hand-edited DB / future schema drift).
fn row_to_track(row: SqliteRow) -> Result<TrackRow, TracksError> {
    let artists_raw: String = row.try_get("artists").map_err(TracksError::Storage)?;
    let artists: Vec<String> =
        serde_json::from_str(&artists_raw).map_err(|_| TracksError::Corrupt {
            column: "artists",
            value: artists_raw.clone(),
        })?;

    let lang_class_raw: String = row.try_get("lang_class").map_err(TracksError::Storage)?;
    let lang_class = lang_from_sql(&lang_class_raw)?;

    let lang_override_raw: Option<String> =
        row.try_get("lang_override").map_err(TracksError::Storage)?;
    let lang_override = lang_override_raw.map(|v| lang_from_sql(&v)).transpose()?;

    let source_raw: String = row.try_get("source").map_err(TracksError::Storage)?;
    let source = source_from_sql(&source_raw)?;

    Ok(TrackRow {
        id: row.try_get("id").map_err(TracksError::Storage)?,
        album_id: row.try_get("album_id").map_err(TracksError::Storage)?,
        title: row.try_get("title").map_err(TracksError::Storage)?,
        artists,
        album: row.try_get("album").map_err(TracksError::Storage)?,
        genre: row.try_get("genre").map_err(TracksError::Storage)?,
        year: row.try_get("year").map_err(TracksError::Storage)?,
        duration_ms: row.try_get("duration_ms").map_err(TracksError::Storage)?,
        explicit: row.try_get("explicit").map_err(TracksError::Storage)?,
        has_lyrics: row.try_get("has_lyrics").map_err(TracksError::Storage)?,
        lyrics_lang: row.try_get("lyrics_lang").map_err(TracksError::Storage)?,
        cover_uri: row.try_get("cover_uri").map_err(TracksError::Storage)?,
        lang_class,
        lang_override,
        liked: row.try_get("liked").map_err(TracksError::Storage)?,
        liked_at: row.try_get("liked_at").map_err(TracksError::Storage)?,
        unliked_at: row.try_get("unliked_at").map_err(TracksError::Storage)?,
        source,
        added_at: row.try_get("added_at").map_err(TracksError::Storage)?,
        file_path: row.try_get("file_path").map_err(TracksError::Storage)?,
        codec: row.try_get("codec").map_err(TracksError::Storage)?,
        bitrate_kbps: row.try_get("bitrate_kbps").map_err(TracksError::Storage)?,
        size_bytes: row.try_get("size_bytes").map_err(TracksError::Storage)?,
        downloaded_at: row.try_get("downloaded_at").map_err(TracksError::Storage)?,
    })
}

/// Upserts one Yandex track JSON object (one entry of the batch endpoint's
/// `result` array) into the catalogue and returns the resulting row.
///
/// `source`/`liked` describe *why* this call is happening (a likes sync
/// sees `source=Sync, liked=true`; a Claude-triggered download sees
/// `source=Claude, liked=false` per data-model.md "Claude-added: downloaded
/// from the start, liked=0 until an explicit like"). On conflict (existing
/// `id`), remote metadata fields are refreshed and `liked`/`unliked_at`
/// follow the new `liked` value, but catalogue-owned bookkeeping —
/// `added_at`, `liked_at`, `source`, `lang_override`, download fields — is
/// left untouched: those belong to `mark_downloaded`, `mark_unliked` and
/// `set_lang_override`, not to a metadata refresh.
///
/// `lang_class` is derived on every call (insert *and* conflict) via
/// [`crate::lang::classify`] over the fields this JSON object carries
/// (`lyrics_lang` is not among them, see below, so it is always passed as
/// `None` here); a manual [`set_lang_override`] is never written by this
/// function and still wins through [`TrackRow::effective_lang`] regardless
/// of what `lang_class` re-derives to. `lang::recompute_all` remains useful
/// to correct rows classified before this function derived on write, or
/// after `lang.rs`'s own signals change. `lyrics_lang` is always stored
/// `NULL`: none of the current fixtures expose a lyrics language field, so
/// there is nothing to test against; T014/T015 should wire it once the
/// real endpoint response is known.
pub async fn upsert(
    pool: &SqlitePool,
    raw_track: &Value,
    source: TrackSource,
    liked: bool,
    now: DateTime<Utc>,
) -> Result<TrackRow, TracksError> {
    let parsed: YandexTrackJson =
        serde_json::from_value(raw_track.clone()).map_err(TracksError::Deserialize)?;
    let id: i64 = parsed
        .id
        .parse()
        .map_err(|_| TracksError::InvalidTrackId(parsed.id.clone()))?;

    let album = parsed.albums.first();
    let album_id = album.map(|a| a.id).unwrap_or(0);
    let album_title = album.and_then(|a| a.title.clone());
    let genre = album.and_then(|a| a.genre.clone());
    let year = album.and_then(|a| a.year);
    let explicit = parsed
        .albums
        .iter()
        .any(|a| a.content_warning.as_deref() == Some("explicit"));
    let artists: Vec<String> = parsed.artists.iter().map(|a| a.name.clone()).collect();
    let artists_json = serde_json::to_string(&artists).map_err(TracksError::Deserialize)?;
    let raw_json_text = raw_track.to_string();
    let now_text = now.to_rfc3339();
    let liked_at: Option<String> = liked.then(|| now_text.clone());
    let lang_class = crate::lang::classify(
        &parsed.title,
        &artists,
        album_title.as_deref(),
        genre.as_deref(),
        None,
    );

    sqlx::query(
        "INSERT INTO tracks ( \
            id, album_id, title, artists, album, genre, year, duration_ms, \
            explicit, has_lyrics, lyrics_lang, cover_uri, lang_class, liked, \
            liked_at, source, added_at, raw_json \
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET \
            album_id = excluded.album_id, \
            title = excluded.title, \
            artists = excluded.artists, \
            album = excluded.album, \
            genre = excluded.genre, \
            year = excluded.year, \
            duration_ms = excluded.duration_ms, \
            explicit = excluded.explicit, \
            has_lyrics = excluded.has_lyrics, \
            lyrics_lang = excluded.lyrics_lang, \
            cover_uri = excluded.cover_uri, \
            lang_class = excluded.lang_class, \
            liked = excluded.liked, \
            unliked_at = CASE WHEN excluded.liked THEN NULL ELSE tracks.unliked_at END, \
            raw_json = excluded.raw_json",
    )
    .bind(id)
    .bind(album_id)
    .bind(parsed.title)
    .bind(artists_json)
    .bind(album_title)
    .bind(genre)
    .bind(year)
    .bind(parsed.duration_ms)
    .bind(explicit)
    .bind(parsed.lyrics_available)
    .bind(None::<String>)
    .bind(parsed.cover_uri)
    .bind(lang_to_sql(lang_class))
    .bind(liked)
    .bind(liked_at)
    .bind(source_to_sql(source))
    .bind(now_text)
    .bind(raw_json_text)
    .execute(pool)
    .await
    .map_err(TracksError::Storage)?;

    by_id(pool, id).await?.ok_or(TracksError::NotFound(id))
}

/// Looks up one track by id.
pub async fn by_id(pool: &SqlitePool, id: i64) -> Result<Option<TrackRow>, TracksError> {
    let row = sqlx::query("SELECT * FROM tracks WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(TracksError::Storage)?;
    row.map(row_to_track).transpose()
}

/// Records a completed download: file layout, codec/bitrate as actually
/// fetched, size on disk, and the timestamp. Fails with [`TracksError::NotFound`]
/// if `id` is not in the catalogue.
pub async fn mark_downloaded(
    pool: &SqlitePool,
    id: i64,
    file_path: &str,
    codec: &str,
    bitrate_kbps: i64,
    size_bytes: i64,
    downloaded_at: DateTime<Utc>,
) -> Result<(), TracksError> {
    let result = sqlx::query(
        "UPDATE tracks SET file_path = ?, codec = ?, bitrate_kbps = ?, size_bytes = ?, \
         downloaded_at = ? WHERE id = ?",
    )
    .bind(file_path)
    .bind(codec)
    .bind(bitrate_kbps)
    .bind(size_bytes)
    .bind(downloaded_at.to_rfc3339())
    .bind(id)
    .execute(pool)
    .await
    .map_err(TracksError::Storage)?;

    if result.rows_affected() == 0 {
        return Err(TracksError::NotFound(id));
    }
    Ok(())
}

/// Marks a track as no longer liked (a sync no longer sees it in likes):
/// `liked = 0`, `unliked_at = now`, file kept. Refuses `source='claude'`
/// rows (data-model.md invariant: "`source='claude'` tracks are never
/// touched by unlike-marking") with [`TracksError::ClaudeSourceProtected`].
pub async fn mark_unliked(
    pool: &SqlitePool,
    id: i64,
    unliked_at: DateTime<Utc>,
) -> Result<(), TracksError> {
    let existing = by_id(pool, id).await?.ok_or(TracksError::NotFound(id))?;
    if existing.source == TrackSource::Claude {
        return Err(TracksError::ClaudeSourceProtected(id));
    }

    sqlx::query("UPDATE tracks SET liked = 0, unliked_at = ? WHERE id = ?")
        .bind(unliked_at.to_rfc3339())
        .bind(id)
        .execute(pool)
        .await
        .map_err(TracksError::Storage)?;
    Ok(())
}

/// Every catalogued track, unfiltered. Used by `lang::recompute_all` (T011)
/// to re-run FR-013 classification over the whole catalogue; callers wanting
/// a subset should prefer [`pool`] or [`search_local`] instead.
pub async fn all(pool: &SqlitePool) -> Result<Vec<TrackRow>, TracksError> {
    let rows = sqlx::query("SELECT * FROM tracks")
        .fetch_all(pool)
        .await
        .map_err(TracksError::Storage)?;
    rows.into_iter().map(row_to_track).collect()
}

/// Every liked track, most recently liked first. The offline stand-in for
/// the Yandex-ordered list `SyncRunner::liked_tracks` returns: `liked_at`
/// is when the catalogue first saw the like, so a whole first sync shares
/// one timestamp and falls back to id order.
pub async fn liked(pool: &SqlitePool) -> Result<Vec<TrackRow>, TracksError> {
    let rows = sqlx::query("SELECT * FROM tracks WHERE liked = 1 ORDER BY liked_at DESC, id DESC")
        .fetch_all(pool)
        .await
        .map_err(TracksError::Storage)?;
    rows.into_iter().map(row_to_track).collect()
}

/// Sets the automatic `lang_class` (FR-013 classifier output), as opposed to
/// [`set_lang_override`]'s manual override column. Called by
/// `lang::recompute_all`; other callers should rarely need this directly.
pub async fn set_lang_class(
    pool: &SqlitePool,
    id: i64,
    lang_class: LangClass,
) -> Result<(), TracksError> {
    let result = sqlx::query("UPDATE tracks SET lang_class = ? WHERE id = ?")
        .bind(lang_to_sql(lang_class))
        .bind(id)
        .execute(pool)
        .await
        .map_err(TracksError::Storage)?;

    if result.rows_affected() == 0 {
        return Err(TracksError::NotFound(id));
    }
    Ok(())
}

/// Sets (or, with `lang = None`, clears) the manual `lang_override`
/// (control-protocol `lang.override`: "`lang: null` clears a manual
/// override").
pub async fn set_lang_override(
    pool: &SqlitePool,
    id: i64,
    lang: Option<LangClass>,
) -> Result<(), TracksError> {
    let value = lang.map(lang_to_sql);
    let result = sqlx::query("UPDATE tracks SET lang_override = ? WHERE id = ?")
        .bind(value)
        .bind(id)
        .execute(pool)
        .await
        .map_err(TracksError::Storage)?;

    if result.rows_affected() == 0 {
        return Err(TracksError::NotFound(id));
    }
    Ok(())
}

/// Local case-insensitive substring search over title/artists/album.
///
/// Deliberately not a SQL `LIKE`: SQLite's built-in `LIKE`/`LOWER` only
/// case-fold ASCII, which would silently miss Cyrillic titles (the bulk of
/// this catalogue, per FR-013) whenever the query and the stored value
/// differ in case — e.g. searching `эндшпиль` would not find the stored
/// artist `Эндшпиль`. Rust's `str::to_lowercase` folds Unicode correctly, so
/// this fetches the (small, ~2k row per plan.md's Scale/Scope) table once
/// and filters in Rust, which is both correct and comfortably inside the
/// "< 1 s over ~2k tracks" performance goal.
pub async fn search_local(
    pool: &SqlitePool,
    query: &str,
    limit: u32,
) -> Result<Vec<TrackRow>, TracksError> {
    let needle = query.to_lowercase();
    let rows = sqlx::query("SELECT * FROM tracks")
        .fetch_all(pool)
        .await
        .map_err(TracksError::Storage)?;

    let mut matches = Vec::new();
    for row in rows {
        let track = row_to_track(row)?;
        let haystack = format!(
            "{} {} {}",
            track.title,
            track.artists.join(" "),
            track.album.as_deref().unwrap_or_default()
        )
        .to_lowercase();
        if haystack.contains(&needle) {
            matches.push(track);
            if matches.len() as u32 >= limit {
                break;
            }
        }
    }
    Ok(matches)
}

/// Filter applied by [`pool`] when selecting shuffle candidates. `select.rs`
/// layers facets/taste-profile ranking on top of this; kept to the one
/// invariant this module owns.
#[derive(Debug, Clone, Copy, Default)]
pub struct PoolFilter {
    /// Restrict to tracks whose `effective_lang` equals this value. `None`
    /// = no language restriction.
    pub lang: Option<LangClass>,
}

/// Candidate tracks for the shuffle picker.
///
/// Always excludes `file_path IS NULL` rows (data-model.md invariant: "A
/// track with `file_path` NULL never enters the queue or shuffle pool").
/// Also excludes rows with `liked = 0` UNLESS `source = 'claude'`: a
/// sync-sourced track that was explicitly unliked should stop circulating
/// (the feature is "play my likes"), but a Claude-added track starts
/// `liked = 0` by design (mcp-tools.md: "downloaded tracks are not liked in
/// Yandex; call `like` only on the user's word") and must still be
/// playable, or Claude's picks would silently never reach the shuffle pool.
pub async fn pool(pool: &SqlitePool, filter: PoolFilter) -> Result<Vec<TrackRow>, TracksError> {
    let rows = sqlx::query(
        "SELECT * FROM tracks WHERE file_path IS NOT NULL AND (liked = 1 OR source = 'claude')",
    )
    .fetch_all(pool)
    .await
    .map_err(TracksError::Storage)?;

    let mut result = Vec::new();
    for row in rows {
        let track = row_to_track(row)?;
        if let Some(lang) = filter.lang
            && track.effective_lang() != lang
        {
            continue;
        }
        result.push(track);
    }
    Ok(result)
}
