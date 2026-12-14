//! My Wave ("Моя волна") while it plays: the tracks fetched from Yandex and
//! not played yet, and every track this wave has already handed out.
//!
//! The station is asked without the "just played" hint (FR-026, see
//! `SyncRunner::wave_batch`), so it can send a track again; a repeat is
//! skipped here instead.

use std::collections::{HashSet, VecDeque};

use aurlune_core::catalogue::tracks::TrackRow;
use aurlune_core::sync::runner::{LiveError, SyncRunner};

/// Batches to fetch before giving up on finding a track this wave has not
/// played: one batch is five tracks, a whole batch of repeats is rare.
const MAX_BATCHES: usize = 3;

#[derive(Debug, Default)]
pub struct Wave {
    upcoming: VecDeque<TrackRow>,
    seen: HashSet<i64>,
}

impl Wave {
    /// The next wave track, fetching a batch when none is left; `None` when
    /// Yandex keeps sending only tracks this wave already played.
    pub async fn next(&mut self, remote: &SyncRunner) -> Result<Option<TrackRow>, LiveError> {
        for _ in 0..MAX_BATCHES {
            if let Some(track) = self.upcoming.pop_front() {
                return Ok(Some(track));
            }
            let batch = remote.wave_batch().await?;
            self.push_unseen(batch);
        }
        Ok(self.upcoming.pop_front())
    }

    /// Queues the tracks of `batch` this wave has not handed out yet.
    fn push_unseen(&mut self, batch: Vec<TrackRow>) {
        for track in batch {
            if self.seen.insert(track.id) {
                self.upcoming.push_back(track);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aurlune_core::protocol::{LangClass, TrackSource};

    fn row(id: i64) -> TrackRow {
        TrackRow {
            id,
            album_id: 1,
            title: format!("track {id}"),
            artists: vec!["someone".to_string()],
            album: None,
            genre: None,
            year: None,
            duration_ms: Some(180_000),
            explicit: false,
            has_lyrics: false,
            lyrics_lang: None,
            cover_uri: None,
            lang_class: LangClass::Other,
            lang_override: None,
            liked: false,
            liked_at: None,
            unliked_at: None,
            source: TrackSource::Manual,
            added_at: "2026-12-14T00:00:00Z".to_string(),
            file_path: None,
            codec: None,
            bitrate_kbps: None,
            size_bytes: None,
            downloaded_at: None,
        }
    }

    #[test]
    fn a_track_the_wave_already_handed_out_is_not_queued_again() {
        let mut wave = Wave::default();
        wave.push_unseen(vec![row(1), row(2)]);
        wave.push_unseen(vec![row(2), row(3), row(1)]);

        let ids: Vec<i64> = wave.upcoming.iter().map(|track| track.id).collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }
}
