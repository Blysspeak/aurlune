//! Live reads from Yandex for the shell menu: the likes in Yandex's own
//! order, batches of My Wave, a stream URL for a track with no local file,
//! and covers for likes synced before covers were cached.
//!
//! FR-026 still holds: every call here is a read. My Wave is fetched without
//! the station's `queue` hint (the track just played), so Yandex is never
//! told what was heard; the player skips repeats locally instead.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::Utc;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

use super::SyncRunner;
use crate::catalogue::tracks::{self, TrackRow, TracksError};
use crate::config;
use crate::protocol::TrackSource;
use crate::yandex::client::ClientError;
use crate::yandex::models::ShortTrack;

/// The `user:onyourwave` station: Yandex's "Моя волна".
const MY_WAVE_PATH: &str = "/rotor/station/user:onyourwave/tracks";

/// Covers fetched at once by [`SyncRunner::cache_missing_covers`], the
/// downloader's own limit.
const COVER_FETCHES: usize = 4;

/// Failure of a live read.
#[derive(Debug, Error)]
pub enum LiveError {
    #[error("yandex request failed: {0}")]
    Client(#[from] ClientError),
    #[error("catalogue error: {0}")]
    Tracks(#[from] TracksError),
    #[error("could not resolve a stream url: {0}")]
    Resolve(String),
}

/// `GET /rotor/station/{station}/tracks` envelope, only the part used here.
#[derive(Debug, Deserialize)]
struct StationResponse {
    result: StationResult,
}

#[derive(Debug, Deserialize)]
struct StationResult {
    #[serde(default)]
    sequence: Vec<StationItem>,
}

/// One wave entry: the full track object (kept raw for `tracks::upsert`'s
/// `raw_json`) and whether the account has it liked.
#[derive(Debug, Deserialize)]
struct StationItem {
    track: Value,
    #[serde(default)]
    liked: bool,
}

impl SyncRunner {
    /// Every liked track, newest like first, as Yandex orders them.
    ///
    /// Likes the catalogue has never seen (made after the last sync) are
    /// fetched and stored without a file, the row a sync writes before it
    /// downloads, so they can be streamed now and the next sync downloads
    /// them. A track the catalogue holds as unliked is left out even if
    /// Yandex still lists it: that is a local unlike still on its way.
    /// A local like Yandex does not list is shown only while its own like
    /// still waits in `pending_likes`, ahead of the rest; any other one was
    /// unliked in Yandex since the last sync, which will mark it unliked.
    pub async fn liked_tracks(&self) -> Result<Vec<TrackRow>, LiveError> {
        let (_uid, remote) = self.fetch_liked().await?;
        let catalogue = tracks::all(&self.pool).await?;
        let known: HashSet<i64> = catalogue.iter().map(|row| row.id).collect();
        let mut liked: HashMap<i64, TrackRow> = catalogue
            .into_iter()
            .filter(|row| row.liked)
            .map(|row| (row.id, row))
            .collect();

        let unseen: Vec<ShortTrack> = remote
            .iter()
            .filter(|short| !known.contains(&short.id))
            .cloned()
            .collect();
        if !unseen.is_empty() {
            let now = Utc::now();
            for raw in self.fetch_full_tracks_raw(&unseen).await? {
                match tracks::upsert(&self.pool, &raw, TrackSource::Sync, true, now).await {
                    Ok(row) => {
                        liked.insert(row.id, row);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "skipping a new like Yandex described oddly")
                    }
                }
            }
        }

        let pending: HashSet<i64> =
            sqlx::query_scalar("SELECT track_id FROM pending_likes WHERE action = 'like'")
                .fetch_all(&self.pool)
                .await
                .map_err(TracksError::Storage)?
                .into_iter()
                .collect();
        let listed: HashSet<i64> = remote.iter().map(|short| short.id).collect();
        let mut ordered: Vec<TrackRow> = liked
            .values()
            .filter(|row| !listed.contains(&row.id) && pending.contains(&row.id))
            .cloned()
            .collect();
        ordered.sort_by(|a, b| b.liked_at.cmp(&a.liked_at).then(b.id.cmp(&a.id)));
        ordered.extend(remote.iter().filter_map(|short| liked.remove(&short.id)));
        Ok(ordered)
    }

    /// One batch of My Wave, in play order, as catalogue rows. A track the
    /// catalogue already holds comes back as stored (it may have a file); a
    /// new one is stored without a file, `source = 'manual'`, liked as
    /// Yandex reports it. A track Yandex marks unavailable is skipped.
    pub async fn wave_batch(&self) -> Result<Vec<TrackRow>, LiveError> {
        let response: StationResponse = self
            .yandex
            .get_json(MY_WAVE_PATH, &[("settings2", "true")])
            .await?;
        let now = Utc::now();
        let mut rows = Vec::new();
        for item in response.result.sequence {
            if item.track.get("available").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let Some(track_id) = raw_track_id(&item.track) else {
                tracing::warn!("skipping a wave entry without a track id");
                continue;
            };
            let row = match tracks::by_id(&self.pool, track_id).await? {
                Some(row) => row,
                None => {
                    tracks::upsert(
                        &self.pool,
                        &item.track,
                        TrackSource::Manual,
                        item.liked,
                        now,
                    )
                    .await?
                }
            };
            rows.push(row);
        }
        Ok(rows)
    }

    /// Caches the cover of each of `rows` that has a `cover_uri` and no
    /// cached file yet, [`COVER_FETCHES`] at a time, and returns how many
    /// it cached. Best effort: a cover that fails is tried again next time.
    /// Fetching the art of the whole collection says nothing about what is
    /// heard (FR-026); a cover is never fetched because a track plays.
    pub async fn cache_missing_covers(&self, rows: &[TrackRow]) -> usize {
        let covers_dir = self.downloader.covers_dir();
        let missing: Vec<(i64, String)> = rows
            .iter()
            .filter_map(|row| Some((row.id, row.cover_uri.clone()?)))
            .filter(|(id, _)| !config::cover_file(covers_dir, *id).is_file())
            .collect();
        let cached = AtomicUsize::new(0);
        futures::stream::iter(missing)
            .for_each_concurrent(COVER_FETCHES, |(id, uri)| {
                let cached = &cached;
                async move {
                    if self.downloader.fetch_cover(id, &uri).await.is_ok() {
                        cached.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .await;
        cached.into_inner()
    }

    /// A signed direct URL to `track_id`'s audio for mpv to stream. It
    /// expires within minutes: resolve it right before loading.
    pub async fn stream_url(&self, track_id: i64, album_id: i64) -> Result<String, LiveError> {
        self.resolve_download(track_id, album_id)
            .await
            .map(|(_, url)| url)
            .map_err(LiveError::Resolve)
    }
}

/// The track id of a raw Yandex track object: a JSON string in the real
/// API, a number in some responses.
fn raw_track_id(raw: &Value) -> Option<i64> {
    match raw.get("id")? {
        Value::String(text) => text.parse().ok(),
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn raw_track_id_reads_both_id_shapes() {
        assert_eq!(raw_track_id(&json!({"id": "157208339"})), Some(157_208_339));
        assert_eq!(raw_track_id(&json!({"id": 42})), Some(42));
        assert_eq!(raw_track_id(&json!({"id": "x"})), None);
        assert_eq!(raw_track_id(&json!({})), None);
    }
}
