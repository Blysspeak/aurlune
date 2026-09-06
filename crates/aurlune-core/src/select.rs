//! Shuffle pool selection with filter, facets and taste profile.
//!
//! Two read-only views over the catalogue, both driven from `select.rs`
//! rather than `catalogue::tracks` directly because they cut across
//! several tables (`tracks`, `play_events`, `feedback`) that no single
//! catalogue module owns:
//!
//! - [`facets`] answers control-protocol `facets` (contracts/control-protocol.md):
//!   candidates from the same playable pool `catalogue::tracks::pool` already
//!   defines, narrowed by [`FacetsArgs`]'s filters, each annotated with its
//!   play/feedback stats, plus a `facet_counts` breakdown of the surviving
//!   set along every facetable dimension.
//! - [`profile`] answers control-protocol `profile`: genres/artists/decades/
//!   feedback counted from `play_events` (optionally windowed to the last
//!   `days`), a `recent` preview, and totals (spec.md FR-021).

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::{Row, SqlitePool};
use thiserror::Error;

use crate::catalogue::feedback::{self, FeedbackError};
use crate::catalogue::tracks::{self, TrackRow, TracksError};
use crate::protocol::{FacetsArgs, LangClass, Track, Verdict};

/// How many `play_events` rows [`profile`]'s `recent` list previews, most
/// recent first. Not configurable by the contract (`profile`'s only arg is
/// `days`), so a fixed, generous-enough constant rather than a magic number
/// inline.
const RECENT_LIMIT: usize = 20;

/// Failure computing a [`facets`] or [`profile`] view.
#[derive(Debug, Error)]
pub enum SelectError {
    #[error("catalogue storage error: {0}")]
    Storage(#[source] sqlx::Error),
    #[error("catalogue read error: {0}")]
    Tracks(#[source] TracksError),
    #[error("catalogue read error: {0}")]
    Feedback(#[source] FeedbackError),
    #[error("catalogue column `{column}` holds a value this module cannot parse: {value:?}")]
    Corrupt { column: &'static str, value: String },
}

/// One candidate track plus its play/feedback stats (mcp-tools.md `facets`:
/// "candidates with play and feedback stats").
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CandidateWithStats {
    #[serde(flatten)]
    pub track: Track,
    pub play_count: i64,
    pub last_played_at: Option<String>,
    pub feedback_up: i64,
    pub feedback_down: i64,
}

/// Counts of the surviving candidate set broken down along each facetable
/// dimension (control-protocol.md `facets`: "facet_counts"). Computed over
/// the set *after* every filter — including `exclude_recent_hours` — but
/// *before* `limit` truncates `items`, so a client can see what else is
/// available even once `items` itself is capped. Tracks with no value for a
/// dimension (no `genre`, no `year`) are simply omitted from that
/// dimension's map rather than counted under a synthetic "unknown" key.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct FacetCounts {
    pub genre: BTreeMap<String, i64>,
    pub lang: BTreeMap<String, i64>,
    /// Keyed by the decade's starting year as text, e.g. `"1980"`.
    pub decade: BTreeMap<String, i64>,
    /// Keyed by `"true"`/`"false"` (JSON object keys must be strings, so a
    /// `bool` key is not an option here).
    pub has_lyrics: BTreeMap<String, i64>,
}

/// Result of [`facets`]: `{items, facet_counts}` (control-protocol.md).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct FacetsResult {
    pub items: Vec<CandidateWithStats>,
    pub facet_counts: FacetCounts,
}

/// Answers control-protocol `facets`. Starts from the same pool
/// `catalogue::tracks::pool` hands the shuffle picker (file downloaded,
/// and either liked or `source = 'claude'` — data-model.md's invariant),
/// applies every filter in `query` beyond `lang` (which `pool`'s
/// `PoolFilter` already narrows), then drops any track whose most recent
/// play falls inside `exclude_recent_hours`.
pub async fn facets(pool: &SqlitePool, query: &FacetsArgs) -> Result<FacetsResult, SelectError> {
    let candidates = tracks::pool(pool, tracks::PoolFilter { lang: query.lang })
        .await
        .map_err(SelectError::Tracks)?;

    let play_stats = play_stats_map(pool).await?;
    let feedback_stats = feedback_stats_map(pool).await?;
    let cutoff = query
        .exclude_recent_hours
        .map(|hours| Utc::now() - Duration::hours(hours));

    let mut surviving = Vec::new();
    for row in candidates {
        if !matches_facets(&row, query) {
            continue;
        }

        let (play_count, last_played_at) = play_stats.get(&row.id).cloned().unwrap_or((0, None));

        if let Some(cutoff) = cutoff
            && let Some(last) = &last_played_at
        {
            let played_at = parse_rfc3339("play_events.started_at", last)?;
            if played_at >= cutoff {
                continue;
            }
        }

        let (feedback_up, feedback_down) = feedback_stats.get(&row.id).copied().unwrap_or((0, 0));
        surviving.push(CandidateWithStats {
            track: track_row_to_track(&row),
            play_count,
            last_played_at,
            feedback_up,
            feedback_down,
        });
    }

    surviving.sort_by_key(|candidate| candidate.track.id);

    let facet_counts = count_facets(&surviving);

    let items = match query.limit {
        Some(limit) => surviving.into_iter().take(limit as usize).collect(),
        None => surviving,
    };

    Ok(FacetsResult {
        items,
        facet_counts,
    })
}

/// Every filter in [`FacetsArgs`] except `lang` (handled by the caller via
/// `PoolFilter`) and `exclude_recent_hours` (needs play stats, handled by
/// the caller once it has them).
fn matches_facets(row: &TrackRow, query: &FacetsArgs) -> bool {
    if let Some(genre) = &query.genre
        && row.genre.as_deref() != Some(genre.as_str())
    {
        return false;
    }
    if let Some(has_lyrics) = query.has_lyrics
        && row.has_lyrics != has_lyrics
    {
        return false;
    }
    if let Some(decade) = query.decade
        && row.year.map(decade_of) != Some(decade)
    {
        return false;
    }
    if let Some(artist) = &query.artist {
        let needle = artist.to_lowercase();
        if !row
            .artists
            .iter()
            .any(|candidate| candidate.to_lowercase().contains(&needle))
        {
            return false;
        }
    }
    if let Some(min_ms) = query.min_ms
        && row.duration_ms.is_none_or(|ms| ms < min_ms)
    {
        return false;
    }
    if let Some(max_ms) = query.max_ms
        && row.duration_ms.is_none_or(|ms| ms > max_ms)
    {
        return false;
    }
    true
}

/// The decade a release year falls in, e.g. `1985 -> 1980`. `div_euclid`
/// rather than plain integer division so an (unexpected) negative year
/// still floors towards the correct decade instead of truncating towards
/// zero.
fn decade_of(year: i32) -> i32 {
    year.div_euclid(10) * 10
}

fn count_facets(items: &[CandidateWithStats]) -> FacetCounts {
    let mut counts = FacetCounts::default();
    for item in items {
        if let Some(genre) = &item.track.genre {
            *counts.genre.entry(genre.clone()).or_insert(0) += 1;
        }
        let lang_key = match item.track.lang {
            LangClass::Ru => "ru",
            LangClass::Other => "other",
        };
        *counts.lang.entry(lang_key.to_string()).or_insert(0) += 1;
        if let Some(year) = item.track.year {
            *counts
                .decade
                .entry(decade_of(year).to_string())
                .or_insert(0) += 1;
        }
        let has_lyrics_key = if item.track.has_lyrics {
            "true"
        } else {
            "false"
        };
        *counts
            .has_lyrics
            .entry(has_lyrics_key.to_string())
            .or_insert(0) += 1;
    }
    counts
}

/// One `(play_count, last_played_at)` per `track_id`, computed once per
/// [`facets`] call instead of one query per candidate.
async fn play_stats_map(
    pool: &SqlitePool,
) -> Result<HashMap<i64, (i64, Option<String>)>, SelectError> {
    let rows = sqlx::query(
        "SELECT track_id, COUNT(*) as play_count, MAX(started_at) as last_played_at \
         FROM play_events GROUP BY track_id",
    )
    .fetch_all(pool)
    .await
    .map_err(SelectError::Storage)?;

    let mut map = HashMap::new();
    for row in rows {
        let track_id: i64 = row.try_get("track_id").map_err(SelectError::Storage)?;
        let play_count: i64 = row.try_get("play_count").map_err(SelectError::Storage)?;
        let last_played_at: Option<String> = row
            .try_get("last_played_at")
            .map_err(SelectError::Storage)?;
        map.insert(track_id, (play_count, last_played_at));
    }
    Ok(map)
}

/// One `(up_count, down_count)` per `track_id`, computed once per
/// [`facets`] call. Session-level feedback (`track_id IS NULL`) plays no
/// part here — it has no track to attach stats to — but does feed
/// [`profile`]'s `feedback_summary`.
async fn feedback_stats_map(pool: &SqlitePool) -> Result<HashMap<i64, (i64, i64)>, SelectError> {
    let rows = sqlx::query(
        "SELECT track_id, verdict, COUNT(*) as cnt FROM feedback \
         WHERE track_id IS NOT NULL GROUP BY track_id, verdict",
    )
    .fetch_all(pool)
    .await
    .map_err(SelectError::Storage)?;

    let mut map: HashMap<i64, (i64, i64)> = HashMap::new();
    for row in rows {
        let track_id: i64 = row.try_get("track_id").map_err(SelectError::Storage)?;
        let verdict: String = row.try_get("verdict").map_err(SelectError::Storage)?;
        let cnt: i64 = row.try_get("cnt").map_err(SelectError::Storage)?;
        let entry = map.entry(track_id).or_insert((0, 0));
        match verdict.as_str() {
            "up" => entry.0 += cnt,
            "down" => entry.1 += cnt,
            _ => {}
        }
    }
    Ok(map)
}

fn parse_rfc3339(column: &'static str, text: &str) -> Result<DateTime<Utc>, SelectError> {
    DateTime::parse_from_rfc3339(text)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| SelectError::Corrupt {
            column,
            value: text.to_string(),
        })
}

/// Maps a catalogue row to the control-protocol `track` DTO. Same
/// field-by-field shape as `aurlune-daemon`'s `control.rs::track_row_to_track`
/// (itself already a second copy of `player.rs`'s private conversion) —
/// worth the integrator's attention as a candidate to consolidate into one
/// shared helper; not worth it for this task, whose file list is
/// `select.rs` alone.
fn track_row_to_track(row: &TrackRow) -> Track {
    Track {
        id: row.id,
        album_id: row.album_id,
        title: row.title.clone(),
        artists: row.artists.clone(),
        album: row.album.clone(),
        genre: row.genre.clone(),
        year: row.year,
        duration_ms: row.duration_ms.unwrap_or(0),
        explicit: row.explicit,
        has_lyrics: row.has_lyrics,
        lang: row.effective_lang(),
        liked: row.liked,
        source: row.source,
        file_present: row.file_path.is_some(),
        cover_path: None,
    }
}

/// One `name`/`count` pair in a [`Profile`] breakdown list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NamedCount {
    pub name: String,
    pub count: i64,
}

/// One entry of [`Profile::recent`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecentPlay {
    pub track: Track,
    pub started_at: String,
    pub outcome: Option<String>,
}

/// Up/down verdict totals over the profile's window (spec.md FR-022a:
/// feedback "feeds the Taste profile"), counting both track-level and
/// session-level rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct FeedbackSummary {
    pub up: i64,
    pub down: i64,
}

/// `profile`'s `totals` (control-protocol.md).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct ProfileTotals {
    pub plays: i64,
    pub distinct_tracks: i64,
}

/// Result of [`profile`]: `{genres, artists, decades, recent,
/// feedback_summary, totals}` (control-protocol.md).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Profile {
    /// Sorted by count descending, name ascending on ties.
    pub genres: Vec<NamedCount>,
    /// Sorted by count descending, name ascending on ties. A collaboration
    /// credits every listed artist once per play.
    pub artists: Vec<NamedCount>,
    /// Sorted chronologically (ascending decade), unlike `genres`/`artists`
    /// — a "decades" breakdown reads as a timeline, not a leaderboard.
    pub decades: Vec<NamedCount>,
    /// Most recent play first, capped at [`RECENT_LIMIT`].
    pub recent: Vec<RecentPlay>,
    pub feedback_summary: FeedbackSummary,
    pub totals: ProfileTotals,
}

/// Answers control-protocol `profile` (spec.md FR-021: "computed from likes
/// plus the local play journal and report genres, top artists, decades,
/// and recent listening with counts"). `days = None` means all-time: the
/// contract leaves the no-`days` case undefined and spec.md names no
/// default, so this reads it literally rather than guessing an arbitrary
/// window.
pub async fn profile(pool: &SqlitePool, days: Option<i64>) -> Result<Profile, SelectError> {
    let cutoff = days.map(|window_days| Utc::now() - Duration::days(window_days));

    let plays = fetch_play_rows(pool, cutoff).await?;

    let mut genre_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut artist_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut decade_counts: BTreeMap<i32, i64> = BTreeMap::new();
    let mut distinct_tracks: HashSet<i64> = HashSet::new();

    for play in &plays {
        distinct_tracks.insert(play.track_id);
        if let Some(genre) = &play.genre {
            *genre_counts.entry(genre.clone()).or_insert(0) += 1;
        }
        for artist in &play.artists {
            *artist_counts.entry(artist.clone()).or_insert(0) += 1;
        }
        if let Some(year) = play.year {
            *decade_counts.entry(decade_of(year)).or_insert(0) += 1;
        }
    }

    let mut recent = Vec::with_capacity(plays.len().min(RECENT_LIMIT));
    for play in plays.iter().take(RECENT_LIMIT) {
        let Some(track_row) = tracks::by_id(pool, play.track_id)
            .await
            .map_err(SelectError::Tracks)?
        else {
            // A play_events row survives a track's removal from the
            // catalogue only in theory (nothing in this codebase deletes
            // rows from `tracks`); skip rather than error so a future
            // change there cannot turn a taste-profile read into a 500.
            continue;
        };
        recent.push(RecentPlay {
            track: track_row_to_track(&track_row),
            started_at: play.started_at.clone(),
            outcome: play.outcome.clone(),
        });
    }

    let feedback_summary = feedback_summary(pool, cutoff).await?;

    Ok(Profile {
        genres: to_named_counts_by_rank(genre_counts),
        artists: to_named_counts_by_rank(artist_counts),
        decades: decade_counts
            .into_iter()
            .map(|(decade, count)| NamedCount {
                name: decade.to_string(),
                count,
            })
            .collect(),
        recent,
        feedback_summary,
        totals: ProfileTotals {
            plays: plays.len() as i64,
            distinct_tracks: distinct_tracks.len() as i64,
        },
    })
}

/// One `play_events` row joined with the fields of its track that
/// [`profile`] aggregates over.
struct PlayRow {
    track_id: i64,
    started_at: String,
    outcome: Option<String>,
    genre: Option<String>,
    artists: Vec<String>,
    year: Option<i32>,
}

/// Every `play_events` row (optionally restricted to `started_at >=
/// cutoff`), newest first, joined with its track's `genre`/`artists`/`year`.
async fn fetch_play_rows(
    pool: &SqlitePool,
    cutoff: Option<DateTime<Utc>>,
) -> Result<Vec<PlayRow>, SelectError> {
    let cutoff_text = cutoff.map(|dt| dt.to_rfc3339());

    let rows = sqlx::query(
        "SELECT play_events.track_id as track_id, play_events.started_at as started_at, \
         play_events.outcome as outcome, tracks.genre as genre, tracks.artists as artists, \
         tracks.year as year \
         FROM play_events JOIN tracks ON tracks.id = play_events.track_id \
         WHERE (?1 IS NULL OR play_events.started_at >= ?1) \
         ORDER BY play_events.started_at DESC, play_events.id DESC",
    )
    .bind(cutoff_text)
    .fetch_all(pool)
    .await
    .map_err(SelectError::Storage)?;

    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let artists_raw: String = row.try_get("artists").map_err(SelectError::Storage)?;
        let artists: Vec<String> =
            serde_json::from_str(&artists_raw).map_err(|_| SelectError::Corrupt {
                column: "tracks.artists",
                value: artists_raw.clone(),
            })?;
        result.push(PlayRow {
            track_id: row.try_get("track_id").map_err(SelectError::Storage)?,
            started_at: row.try_get("started_at").map_err(SelectError::Storage)?,
            outcome: row.try_get("outcome").map_err(SelectError::Storage)?,
            genre: row.try_get("genre").map_err(SelectError::Storage)?,
            artists,
            year: row.try_get("year").map_err(SelectError::Storage)?,
        });
    }
    Ok(result)
}

/// `feedback_summary`: every feedback row (track-level and session-level)
/// with `recorded_at >= cutoff` when a window is given.
async fn feedback_summary(
    pool: &SqlitePool,
    cutoff: Option<DateTime<Utc>>,
) -> Result<FeedbackSummary, SelectError> {
    let rows = feedback::list(pool, None)
        .await
        .map_err(SelectError::Feedback)?;

    let mut summary = FeedbackSummary::default();
    for row in &rows {
        if let Some(cutoff) = cutoff {
            let recorded_at = parse_rfc3339("feedback.recorded_at", &row.recorded_at)?;
            if recorded_at < cutoff {
                continue;
            }
        }
        match row.verdict {
            Verdict::Up => summary.up += 1,
            Verdict::Down => summary.down += 1,
        }
    }
    Ok(summary)
}

/// Sorts a name -> count map by count descending, name ascending on ties
/// ("top genres"/"top artists" — a leaderboard, unlike `decades`).
fn to_named_counts_by_rank(counts: BTreeMap<String, i64>) -> Vec<NamedCount> {
    let mut items: Vec<NamedCount> = counts
        .into_iter()
        .map(|(name, count)| NamedCount { name, count })
        .collect();
    items.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::db;

    /// A freshly migrated temp catalogue DB. Kept alive alongside the pool
    /// (matches feedback.rs/journal.rs's test helper).
    async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("create temp dir for select tests");
        let db_path = dir.path().join("aurlune.db");
        let pool = db::open(&db_path).await.expect("open catalogue db");
        (dir, pool)
    }

    /// Everything [`insert_track`] needs beyond the NOT NULL minimum
    /// (title/artists/lang_class/source/added_at) that every other test
    /// file's `insert_track` helper already covers — this module's tests
    /// exercise genre/year/duration/has_lyrics/liked/source/file_path too.
    struct SeedTrack {
        id: i64,
        genre: Option<&'static str>,
        year: Option<i32>,
        duration_ms: Option<i64>,
        has_lyrics: bool,
        lang_class: &'static str,
        liked: bool,
        source: &'static str,
        downloaded: bool,
        artists: &'static [&'static str],
    }

    async fn insert_track(pool: &SqlitePool, seed: SeedTrack) {
        let artists_json = serde_json::to_string(seed.artists).expect("serialise artists");
        let file_path = seed.downloaded.then(|| format!("track-{}.m4a", seed.id));

        sqlx::query(
            "INSERT INTO tracks ( \
                id, title, artists, genre, year, duration_ms, has_lyrics, \
                lang_class, liked, source, added_at, file_path \
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '2026-01-01T00:00:00Z', ?)",
        )
        .bind(seed.id)
        .bind(format!("Track {}", seed.id))
        .bind(artists_json)
        .bind(seed.genre)
        .bind(seed.year)
        .bind(seed.duration_ms)
        .bind(seed.has_lyrics)
        .bind(seed.lang_class)
        .bind(seed.liked)
        .bind(seed.source)
        .bind(file_path)
        .execute(pool)
        .await
        .expect("insert seed track");
    }

    async fn insert_play_event(
        pool: &SqlitePool,
        track_id: i64,
        started_at: DateTime<Utc>,
        outcome: &str,
    ) {
        sqlx::query(
            "INSERT INTO play_events (track_id, started_at, outcome, elapsed_ms, source) \
             VALUES (?, ?, ?, 1000, 'cli')",
        )
        .bind(track_id)
        .bind(started_at.to_rfc3339())
        .bind(outcome)
        .execute(pool)
        .await
        .expect("insert seed play event");
    }

    /// The six-track fixture shared by the `facets` tests: two "rock"
    /// tracks in the 1980s (one played long ago, one played an hour ago),
    /// one "pop" track in the 1990s, one rock track that was never
    /// downloaded, one rock track that is `liked = 0` with `source =
    /// 'sync'`, and one *pop* track (kept out of "rock" so it does not leak
    /// into the genre-filtered assertions) that is `liked = 0` with
    /// `source = 'claude'` — covering both halves of
    /// `catalogue::tracks::pool`'s invariant in one seed.
    async fn seed_facets_fixture(pool: &SqlitePool) {
        insert_track(
            pool,
            SeedTrack {
                id: 1,
                genre: Some("rock"),
                year: Some(1985),
                duration_ms: Some(200_000),
                has_lyrics: true,
                lang_class: "other",
                liked: true,
                source: "sync",
                downloaded: true,
                artists: &["Kino"],
            },
        )
        .await;
        insert_track(
            pool,
            SeedTrack {
                id: 2,
                genre: Some("pop"),
                year: Some(1995),
                duration_ms: Some(180_000),
                has_lyrics: false,
                lang_class: "ru",
                liked: true,
                source: "sync",
                downloaded: true,
                artists: &["Alsou"],
            },
        )
        .await;
        insert_track(
            pool,
            SeedTrack {
                id: 3,
                genre: Some("rock"),
                year: Some(1989),
                duration_ms: Some(220_000),
                has_lyrics: true,
                lang_class: "other",
                liked: true,
                source: "sync",
                downloaded: true,
                artists: &["Kino"],
            },
        )
        .await;
        insert_track(
            pool,
            SeedTrack {
                id: 4,
                genre: Some("rock"),
                year: Some(1980),
                duration_ms: Some(150_000),
                has_lyrics: true,
                lang_class: "other",
                liked: true,
                source: "sync",
                downloaded: false,
                artists: &["Nobody"],
            },
        )
        .await;
        insert_track(
            pool,
            SeedTrack {
                id: 5,
                genre: Some("rock"),
                year: Some(1981),
                duration_ms: Some(150_000),
                has_lyrics: true,
                lang_class: "other",
                liked: false,
                source: "sync",
                downloaded: true,
                artists: &["Ghost"],
            },
        )
        .await;
        insert_track(
            pool,
            SeedTrack {
                id: 6,
                genre: Some("pop"),
                year: Some(2005),
                duration_ms: Some(150_000),
                has_lyrics: false,
                lang_class: "other",
                liked: false,
                source: "claude",
                downloaded: true,
                artists: &["Claude Pick"],
            },
        )
        .await;

        let now = Utc::now();
        insert_play_event(pool, 1, now - Duration::hours(100), "completed").await;
        insert_play_event(pool, 3, now - Duration::hours(1), "completed").await;

        feedback::add(pool, Some(1), None, Verdict::Up, None, "cli", now)
            .await
            .expect("add feedback 1");
        feedback::add(pool, Some(1), None, Verdict::Up, None, "cli", now)
            .await
            .expect("add feedback 2");
        feedback::add(pool, Some(2), None, Verdict::Down, None, "cli", now)
            .await
            .expect("add feedback 3");
    }

    #[tokio::test]
    async fn facets_filters_by_genre_and_reports_stats_and_counts() {
        let (_dir, pool) = fresh_pool().await;
        seed_facets_fixture(&pool).await;

        let result = facets(
            &pool,
            &FacetsArgs {
                genre: Some("rock".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("facets");

        let ids: Vec<i64> = result.items.iter().map(|c| c.track.id).collect();
        assert_eq!(
            ids,
            vec![1, 3],
            "only downloaded, liked (or claude) rock tracks, sorted by id"
        );

        assert_eq!(result.facet_counts.genre.get("rock"), Some(&2));
        assert_eq!(result.facet_counts.decade.get("1980"), Some(&2));
        assert_eq!(result.facet_counts.has_lyrics.get("true"), Some(&2));
        assert_eq!(result.facet_counts.lang.get("other"), Some(&2));

        let track1 = result
            .items
            .iter()
            .find(|c| c.track.id == 1)
            .expect("track 1 present");
        assert_eq!(track1.play_count, 1);
        assert!(track1.last_played_at.is_some());
        assert_eq!(track1.feedback_up, 2);
        assert_eq!(track1.feedback_down, 0);

        let track3 = result
            .items
            .iter()
            .find(|c| c.track.id == 3)
            .expect("track 3 present");
        assert_eq!(track3.play_count, 1);
        assert_eq!(track3.feedback_up, 0);
        assert_eq!(track3.feedback_down, 0);

        let limited = facets(
            &pool,
            &FacetsArgs {
                genre: Some("rock".to_string()),
                limit: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("facets with limit");
        assert_eq!(limited.items.len(), 1, "limit truncates items");
        assert_eq!(
            limited.facet_counts.genre.get("rock"),
            Some(&2),
            "facet_counts reflects the full surviving set, not the truncated items"
        );
    }

    #[tokio::test]
    async fn facets_excludes_undownloaded_and_unliked_non_claude_tracks() {
        let (_dir, pool) = fresh_pool().await;
        seed_facets_fixture(&pool).await;

        let result = facets(&pool, &FacetsArgs::default()).await.expect("facets");

        let ids: HashSet<i64> = result.items.iter().map(|c| c.track.id).collect();
        assert!(
            !ids.contains(&4),
            "track 4 has no file_path and must never enter the pool"
        );
        assert!(
            !ids.contains(&5),
            "track 5 is liked=0 with source=sync and must be excluded"
        );
        assert!(
            ids.contains(&6),
            "track 6 is liked=0 but source=claude and must still be a candidate"
        );
    }

    #[tokio::test]
    async fn facets_excludes_recently_played_tracks_by_exclude_recent_hours() {
        let (_dir, pool) = fresh_pool().await;
        seed_facets_fixture(&pool).await;

        let result = facets(
            &pool,
            &FacetsArgs {
                genre: Some("rock".to_string()),
                exclude_recent_hours: Some(24),
                ..Default::default()
            },
        )
        .await
        .expect("facets");

        let ids: Vec<i64> = result.items.iter().map(|c| c.track.id).collect();
        assert_eq!(
            ids,
            vec![1],
            "track 3 played 1h ago is excluded by a 24h window; track 1 played 100h ago survives"
        );
        assert_eq!(result.facet_counts.genre.get("rock"), Some(&1));
    }

    #[tokio::test]
    async fn facets_filters_by_artist_decade_and_duration_bounds() {
        let (_dir, pool) = fresh_pool().await;
        seed_facets_fixture(&pool).await;

        let by_artist = facets(
            &pool,
            &FacetsArgs {
                artist: Some("kino".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("facets by artist");
        let ids: Vec<i64> = by_artist.items.iter().map(|c| c.track.id).collect();
        assert_eq!(
            ids,
            vec![1, 3],
            "case-insensitive substring match on artist name"
        );

        let by_decade = facets(
            &pool,
            &FacetsArgs {
                decade: Some(1990),
                ..Default::default()
            },
        )
        .await
        .expect("facets by decade");
        let ids: Vec<i64> = by_decade.items.iter().map(|c| c.track.id).collect();
        assert_eq!(ids, vec![2], "only the 1995 pop track falls in the 1990s");

        let by_duration = facets(
            &pool,
            &FacetsArgs {
                min_ms: Some(190_000),
                max_ms: Some(210_000),
                ..Default::default()
            },
        )
        .await
        .expect("facets by duration");
        let ids: Vec<i64> = by_duration.items.iter().map(|c| c.track.id).collect();
        assert_eq!(
            ids,
            vec![1],
            "only track 1's 200_000ms falls in [190_000, 210_000]"
        );
    }

    #[tokio::test]
    async fn profile_counts_genres_artists_decades_and_feedback_within_days_window() {
        let (_dir, pool) = fresh_pool().await;

        insert_track(
            &pool,
            SeedTrack {
                id: 1,
                genre: Some("rock"),
                year: Some(1985),
                duration_ms: Some(200_000),
                has_lyrics: true,
                lang_class: "other",
                liked: true,
                source: "sync",
                downloaded: true,
                artists: &["Kino"],
            },
        )
        .await;
        insert_track(
            &pool,
            SeedTrack {
                id: 2,
                genre: Some("pop"),
                year: Some(1999),
                duration_ms: Some(180_000),
                has_lyrics: false,
                lang_class: "ru",
                liked: true,
                source: "sync",
                downloaded: true,
                artists: &["Alsou", "Other"],
            },
        )
        .await;

        let now = Utc::now();
        insert_play_event(&pool, 1, now - Duration::days(2), "completed").await;
        insert_play_event(&pool, 1, now - Duration::days(40), "completed").await;
        insert_play_event(&pool, 2, now - Duration::days(1), "completed").await;

        feedback::add(
            &pool,
            Some(1),
            None,
            Verdict::Up,
            None,
            "cli",
            now - Duration::days(1),
        )
        .await
        .expect("recent up feedback");
        feedback::add(
            &pool,
            Some(2),
            None,
            Verdict::Down,
            None,
            "cli",
            now - Duration::days(40),
        )
        .await
        .expect("old down feedback");

        let windowed = profile(&pool, Some(7)).await.expect("profile with days=7");

        assert_eq!(
            windowed.totals.plays, 2,
            "only the two plays in the last 7 days"
        );
        assert_eq!(windowed.totals.distinct_tracks, 2);
        assert_eq!(
            windowed.genres,
            vec![
                NamedCount {
                    name: "pop".to_string(),
                    count: 1
                },
                NamedCount {
                    name: "rock".to_string(),
                    count: 1
                },
            ]
        );
        assert_eq!(
            windowed.artists,
            vec![
                NamedCount {
                    name: "Alsou".to_string(),
                    count: 1
                },
                NamedCount {
                    name: "Kino".to_string(),
                    count: 1
                },
                NamedCount {
                    name: "Other".to_string(),
                    count: 1
                },
            ]
        );
        assert_eq!(
            windowed.decades,
            vec![
                NamedCount {
                    name: "1980".to_string(),
                    count: 1
                },
                NamedCount {
                    name: "1990".to_string(),
                    count: 1
                },
            ]
        );
        assert_eq!(
            windowed
                .recent
                .iter()
                .map(|r| r.track.id)
                .collect::<Vec<_>>(),
            vec![2, 1],
            "most recent play first"
        );
        assert_eq!(
            windowed.feedback_summary.up, 1,
            "recent up feedback counted"
        );
        assert_eq!(
            windowed.feedback_summary.down, 0,
            "40-day-old down feedback falls outside a 7-day window"
        );

        let all_time = profile(&pool, None).await.expect("profile with no window");
        assert_eq!(
            all_time.totals.plays, 3,
            "all three plays, including the 40-day-old one"
        );
        assert_eq!(all_time.totals.distinct_tracks, 2);
        assert_eq!(
            all_time.genres,
            vec![
                NamedCount {
                    name: "rock".to_string(),
                    count: 2
                },
                NamedCount {
                    name: "pop".to_string(),
                    count: 1
                },
            ]
        );
        assert_eq!(all_time.feedback_summary.up, 1);
        assert_eq!(
            all_time.feedback_summary.down, 1,
            "with no window the old down feedback counts too"
        );
    }
}
