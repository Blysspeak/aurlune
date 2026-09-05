//! Diff remote likes against the catalogue to plan new/unliked track sets.
//!
//! `sync/runner.rs` (T019) drives one sync pass: fetch the current liked
//! short tracks from Yandex (`yandex::likes::liked_short`), load the whole
//! catalogue (`catalogue::tracks::all`), and hand both to [`plan`]. The
//! result tells the downloader which ids still need a metadata fetch and a
//! download (`to_fetch`), which catalogue rows should be marked
//! no-longer-liked (`to_mark_unliked`), and which need no action at all
//! (`unchanged`).
//!
//! data-model.md's invariant ("`source='claude'` tracks are never touched
//! by unlike-marking") is read conservatively here: a `source='claude'`
//! catalogue row is skipped by the per-row classification entirely, so it
//! can land in neither `to_mark_unliked` nor `unchanged`. Those rows are
//! downloaded and made playable independently of the likes list
//! (mcp-tools.md), so they sit outside the domain this diff reasons about;
//! whether the user later likes one for real is a job for the `like`
//! control command, not for a sync pass. They still count as "already
//! catalogued" for `to_fetch`'s purposes, so a claude-added track that the
//! owner later likes in Yandex is not re-fetched and re-downloaded.
//!
//! A catalogue row that is present in both `liked` and the catalogue is
//! `unchanged` regardless of its current `liked` flag: re-liking a
//! previously-unliked sync track is not one of the four states this task's
//! proof names, data-model.md's "State transitions" section has no
//! documented re-like transition, and inventing one here would be scope
//! creep. A future task can teach `plan` a fourth bucket once that
//! transition is actually specified.

use std::collections::HashSet;

use crate::catalogue::tracks::TrackRow;
use crate::protocol::TrackSource;
use crate::yandex::models::ShortTrack;

/// Output of [`plan`]: what `sync/downloader.rs` (T018) and
/// `sync/runner.rs` (T019) should do with one likes snapshot.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// Liked tracks with no catalogue row yet: need a `/tracks` metadata
    /// fetch and a download.
    pub to_fetch: Vec<ShortTrack>,
    /// Catalogue track ids that were liked before but are absent from the
    /// current likes snapshot: mark `liked = 0`, keep the file on disk.
    pub to_mark_unliked: Vec<i64>,
    /// Catalogue track ids present in both `liked` and the catalogue:
    /// nothing to do this run.
    pub unchanged: Vec<i64>,
}

/// Diffs `liked` (the current `/users/{uid}/likes/tracks` snapshot) against
/// `catalogue` (every row from `catalogue::tracks::all`) into a [`Plan`].
///
/// `source = 'claude'` rows are excluded from `to_mark_unliked` and
/// `unchanged` (see the module doc for why); they are still counted as
/// catalogued for `to_fetch`, so an already-downloaded claude-added track
/// is never queued for re-fetch just because it also shows up in `liked`.
pub fn plan(liked: &[ShortTrack], catalogue: &[TrackRow]) -> Plan {
    let liked_ids: HashSet<i64> = liked.iter().map(|track| track.id).collect();
    let catalogued_ids: HashSet<i64> = catalogue.iter().map(|row| row.id).collect();

    let mut to_mark_unliked = Vec::new();
    let mut unchanged = Vec::new();
    for row in catalogue {
        if row.source == TrackSource::Claude {
            continue;
        }
        if liked_ids.contains(&row.id) {
            unchanged.push(row.id);
        } else if row.liked {
            to_mark_unliked.push(row.id);
        }
        // else: liked == false and absent from `liked` -- already marked
        // unliked by an earlier run, nothing left to do.
    }

    let to_fetch = liked
        .iter()
        .filter(|track| !catalogued_ids.contains(&track.id))
        .cloned()
        .collect();

    Plan {
        to_fetch,
        to_mark_unliked,
        unchanged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use chrono::Utc;
    use serde_json::Value;
    use sqlx::SqlitePool;

    use crate::catalogue::{db, tracks};
    use crate::yandex::models::LikesResponse;

    const LIKES_FIXTURE: &str = include_str!("../../tests/fixtures/likes_tracks.json");
    const TRACKS_FIXTURE: &str = include_str!("../../tests/fixtures/tracks_batch.json");

    const ADELEINE_ID: i64 = 108_088_677;
    const MI_LOVE_ID: i64 = 153_992_687;
    const DRAMA_ID: i64 = 147_905_229;

    /// All 3 short tracks from `likes_tracks.json`, in fixture order:
    /// Adeleine, MI LOVE, драма.
    fn all_liked_short() -> Vec<ShortTrack> {
        let response: LikesResponse =
            serde_json::from_str(LIKES_FIXTURE).expect("parse likes_tracks.json");
        response.result.library.tracks
    }

    /// The 3 full-track JSON objects, in file order, for `tracks::upsert`.
    fn fixture_tracks() -> Vec<Value> {
        let root: Value = serde_json::from_str(TRACKS_FIXTURE).expect("parse tracks_batch.json");
        root["result"]
            .as_array()
            .expect("fixture result is an array")
            .clone()
    }

    async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("create temp dir for catalogue db");
        let db_path = dir.path().join("aurlune.db");
        let pool = db::open(&db_path).await.expect("open catalogue db");
        (dir, pool)
    }

    fn short_ids(tracks: &[ShortTrack]) -> HashSet<i64> {
        tracks.iter().map(|track| track.id).collect()
    }

    /// Empty catalogue: every liked track is new, nothing to unlike or
    /// leave unchanged.
    #[tokio::test]
    async fn empty_catalogue_queues_every_liked_track_for_fetch() {
        let liked = all_liked_short();

        let result = plan(&liked, &[]);

        assert_eq!(
            short_ids(&result.to_fetch),
            HashSet::from([ADELEINE_ID, MI_LOVE_ID, DRAMA_ID])
        );
        assert!(result.to_mark_unliked.is_empty());
        assert!(result.unchanged.is_empty());
    }

    /// Partial catalogue: one track already downloaded and still liked
    /// stays `unchanged`; the other liked track (not yet catalogued) is
    /// queued for fetch, carrying its `album_id` along for the batched
    /// `/tracks` lookup.
    #[tokio::test]
    async fn partial_catalogue_leaves_existing_liked_track_unchanged() {
        let (_dir, pool) = fresh_pool().await;
        let items = fixture_tracks();
        tracks::upsert(&pool, &items[0], TrackSource::Sync, true, Utc::now())
            .await
            .expect("upsert Adeleine");
        let catalogue = tracks::all(&pool).await.expect("load catalogue");

        // Yandex still reports both Adeleine and MI LOVE as liked; only
        // MI LOVE has no catalogue row yet.
        let liked: Vec<ShortTrack> = all_liked_short()
            .into_iter()
            .filter(|track| track.id == ADELEINE_ID || track.id == MI_LOVE_ID)
            .collect();

        let result = plan(&liked, &catalogue);

        assert_eq!(result.unchanged, vec![ADELEINE_ID]);
        assert!(result.to_mark_unliked.is_empty());
        let fetched = result.to_fetch;
        assert_eq!(fetched.len(), 1);
        assert_eq!(fetched[0].id, MI_LOVE_ID);
        assert_eq!(fetched[0].album_id, 43_211_395, "carries album id along");
    }

    /// One track un-liked: it drops out of the fresh likes snapshot while
    /// still marked liked in the catalogue, so it must be queued for
    /// unlike-marking; the other still-liked track stays `unchanged`.
    #[tokio::test]
    async fn one_track_missing_from_likes_is_queued_for_unlike() {
        let (_dir, pool) = fresh_pool().await;
        let items = fixture_tracks();
        tracks::upsert(&pool, &items[0], TrackSource::Sync, true, Utc::now())
            .await
            .expect("upsert Adeleine");
        tracks::upsert(&pool, &items[1], TrackSource::Sync, true, Utc::now())
            .await
            .expect("upsert MI LOVE");
        let catalogue = tracks::all(&pool).await.expect("load catalogue");

        // Yandex no longer reports MI LOVE as liked.
        let liked: Vec<ShortTrack> = all_liked_short()
            .into_iter()
            .filter(|track| track.id == ADELEINE_ID)
            .collect();

        let result = plan(&liked, &catalogue);

        assert_eq!(result.unchanged, vec![ADELEINE_ID]);
        assert_eq!(result.to_mark_unliked, vec![MI_LOVE_ID]);
        assert!(result.to_fetch.is_empty());
    }

    /// A `source='claude'` row must never be touched by this diff, in
    /// either direction: absent from the likes snapshot it still must not
    /// land in `to_mark_unliked`, and present in the snapshot it still must
    /// not land in `to_fetch` (it is already downloaded) nor `unchanged`
    /// (the row is simply invisible to this classification).
    #[tokio::test]
    async fn claude_added_track_is_never_touched_by_the_diff() {
        let (_dir, pool) = fresh_pool().await;
        let items = fixture_tracks();
        // Simulate a claude-added track that was later explicitly liked
        // (mcp-tools.md: "call `like` only on the user's word"): source
        // stays 'claude', liked flips to true. Without the source guard
        // this would be indistinguishable from a sync track that dropped
        // out of the likes list, so this is the scenario that actually
        // exercises the protection.
        tracks::upsert(&pool, &items[2], TrackSource::Claude, true, Utc::now())
            .await
            .expect("upsert драма as claude, liked");
        let catalogue = tracks::all(&pool).await.expect("load catalogue");

        // Case 1: Yandex likes snapshot does not mention this track at all.
        let liked_without_it: Vec<ShortTrack> = Vec::new();
        let result = plan(&liked_without_it, &catalogue);
        assert!(
            result.to_mark_unliked.is_empty(),
            "claude row must never be queued for unlike-marking"
        );
        assert!(result.unchanged.is_empty());
        assert!(result.to_fetch.is_empty());

        // Case 2: Yandex likes snapshot *does* include it (the owner liked
        // it for real) -- still no re-fetch, since it is already
        // catalogued and downloaded.
        let liked_with_it: Vec<ShortTrack> = all_liked_short()
            .into_iter()
            .filter(|track| track.id == DRAMA_ID)
            .collect();
        let result = plan(&liked_with_it, &catalogue);
        assert!(
            result.to_fetch.is_empty(),
            "already catalogued, no re-fetch"
        );
        assert!(
            result.unchanged.is_empty(),
            "claude row stays outside the diff"
        );
        assert!(result.to_mark_unliked.is_empty());
    }
}
