//! Player state machine (T024): stopped/playing/paused, the current track,
//! queue-pop-or-shuffle selection (FR-012a), auto-advance on mpv `eof`, the
//! playback journal, and restore on daemon start (FR-012).
//!
//! Scope decisions, spelled out so a later task does not have to
//! re-derive them:
//!
//! - **`Desktop` (FIX-MPRIS).** [`Player`] holds one behind
//!   `Mutex<Box<dyn Desktop>>`, defaulting to [`crate::mpris::NoopDesktop`]
//!   from [`Player::start`] -- every existing call site of `start` (all of
//!   them predate this field) keeps compiling untouched. [`Self::set_desktop`]
//!   swaps in a live [`crate::mpris::DbusDesktop`] once one exists. The
//!   circular dependency this bullet used to describe (`Player` needs a
//!   `Desktop` first vs. `DbusDesktop` needing a `PlayerControl` -- i.e.
//!   this same `Player` -- first) is broken by `impl PlayerControl for
//!   Arc<Player>` below: `main.rs` builds the `Arc<Player>` from `start`
//!   (holding a `NoopDesktop`), clones it into `DbusDesktop::connect`, then
//!   calls `set_desktop` on the original with the result. Every state
//!   transition that changes the current track or `PlaybackStatus` pushes
//!   `PropertiesChanged`; every completed seek pushes `Seeked` -- both
//!   best-effort, same philosophy as [`Self::push_track_notification`].
//! - **`journal.rs` has no `stopped` outcome writer on purpose** (see its
//!   own module doc), so [`Player::stop`] leaves the currently open
//!   `play_events` row exactly as it is instead of inventing a write path
//!   that file does not expose.
//! - **`mpv.rs` exposes no raw "stop"/unload verb**, only
//!   `loadfile`/`set_property`/`seek`/`observe_property` (T023's scope).
//!   [`Player::stop`] approximates "stop" with `set_pause(true)` plus our
//!   own `Stopped` bookkeeping rather than widening that module.
//! - **Restore never touches mpv.** A freshly spawned mpv process always
//!   starts with an empty playlist, no matter what `player_state` says, so
//!   [`Player::start`] downgrades a persisted `playing` status to `paused`
//!   and marks nothing as loaded (`PlayerInner::loaded_in_mpv`). The next
//!   `play(None, ..)` reloads the restored track into mpv before resuming
//!   it, instead of unpausing a session that was never given a file.
//! - **The `queue` table is the only source of truth for the queue.**
//!   There is no in-memory mirror: [`Player`] pops its head directly out
//!   of SQLite on every advance, so nothing here can drift from what a
//!   restart would see, and `queue.list`/`queue.add`/`queue.remove` (T025)
//!   can read/write that table directly without going through this module
//!   at all.
//! - **No `rand` dependency.** [`random_index`] seeds a tiny splitmix64
//!   step from wall-clock time, a per-process call counter and the pid;
//!   FR-012a only asks for uniform randomness over the shuffle pool, not
//!   cryptographic strength, so pulling in a crate for one call site was
//!   not worth it.
//! - **`PlayerControl`'s inbound methods fire-and-forget onto a spawned
//!   task ([`Player::spawn_control`]).** `mpris.rs` requires every
//!   `PlayerControl` future to be `Send + Sync`, but every inherent method
//!   here touches sqlx, whose futures are `Send`-only, never `Sync` --
//!   awaiting one directly inside a trait method taints that method's own
//!   future the same way. Spawning the real work and returning
//!   immediately breaks the taint: the trait method's future never awaits
//!   anything but the (trivially `Sync`) act of spawning. This is why
//!   [`Player`] carries its own `Weak<Player>` (`self_weak`, built via
//!   `Arc::new_cyclic` in [`Player::start`]) -- a spawned task needs an
//!   owned `Arc`, and `&self` alone cannot produce one. [`Player::snapshot`]
//!   is the one exception: it never touches sqlx (only the in-memory
//!   `inner` mutex), so it awaits its own result directly like a normal
//!   method.
//! - **`position_ms` is a wall-clock anchor, not an observed mpv
//!   property.** `PlayerInner::playing_since` records the `Instant` of the
//!   last mpv-acknowledged transition into `Playing`; `live_position_ms`
//!   adds elapsed wall-clock time to the last-known `position_ms`, clamped
//!   to the current track's `duration_ms` when known. Rejected
//!   alternative: `mpv.observe_property("time-pos")` from a background
//!   task -- every daemon integration harness drives its fake mpv through
//!   a strict `next_request`/`respond_success` sequence, and an extra,
//!   independently-timed IPC request would land at a nondeterministic
//!   point in that sequence and break or flake all of them.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use mpris_server::{PlaybackStatus, Property};
use serde_json::json;
use sqlx::{Row, SqlitePool};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

use aurlune_core::catalogue::journal::{self, JournalError};
use aurlune_core::catalogue::settings::{self, SettingsError};
use aurlune_core::catalogue::tracks::{self, PoolFilter, TrackRow, TracksError};
use aurlune_core::config;
use aurlune_core::protocol::{LangClass, Track};
use aurlune_core::sync::runner::{LiveError, SyncRunner};

use crate::mpris::{
    Desktop, NoopDesktop, PlayerControl, PlayerSnapshot, metadata_for_track, no_track_metadata,
};
use crate::mpv::{EndFileReason, LoadMode, Mpv, MpvError, MpvEvent};
use crate::notify::{Notifier, TrackNotification};
use crate::wave::Wave;

/// Failure performing a playback command.
#[derive(Debug, Error)]
pub enum PlayerError {
    #[error("catalogue error: {0}")]
    Tracks(#[from] TracksError),
    #[error("journal error: {0}")]
    Journal(#[from] JournalError),
    #[error("settings error: {0}")]
    Settings(#[from] SettingsError),
    #[error("catalogue storage error: {0}")]
    Storage(#[from] sqlx::Error),
    #[error("mpv error: {0}")]
    Mpv(#[from] MpvError),
    #[error("queue is empty and the shuffle pool has no playable tracks")]
    NothingToPlay,
    #[error("track {0} not found in the catalogue")]
    TrackNotFound(i64),
    #[error("player_state.status holds a value outside its CHECK set: {0:?}")]
    CorruptStatus(String),
    #[error("yandex: {0}")]
    Live(#[from] LiveError),
}

/// In-memory playback state, protected by [`Player::inner`]'s mutex.
struct PlayerInner {
    status: PlaybackStatus,
    current: Option<TrackRow>,
    /// The open `play_events` row for `current`, if any (data-model.md:
    /// `outcome` stays `NULL` while playing).
    current_event_id: Option<i64>,
    event_started_at: Option<DateTime<Utc>>,
    /// Whether `current` has an actual `loadfile` sitting in the live mpv
    /// session -- see the module doc's "Restore never touches mpv" note.
    loaded_in_mpv: bool,
    /// Whether this player left mpv's `pause` set ([`Player::pause`],
    /// [`Player::stop`]). mpv keeps `pause` across `loadfile`, so
    /// [`Player::start_track`] clears it, or a track picked while paused
    /// would load and sit silent while the state says `playing`.
    mpv_paused: bool,
    position_ms: i64,
    /// `Instant` of the last mpv-acknowledged transition into `Playing`,
    /// or `None` while paused/stopped -- see the module doc's
    /// "`position_ms` is a wall-clock anchor" bullet. [`live_position_ms`]
    /// is the only reader.
    playing_since: Option<Instant>,
    volume: u8,
    filter_non_russian: bool,
    started_by: String,
    /// My Wave while it is the source of the next track ([`Self::start_wave`]);
    /// `None` is the usual queue-then-shuffle.
    wave: Option<Wave>,
}

/// `player_state`'s single row, as read back by [`load_persisted_state`].
struct PersistedState {
    current_track_id: Option<i64>,
    current_position_ms: i64,
    status: PlaybackStatus,
    started_by: Option<String>,
    filter_non_russian: bool,
    volume: u8,
}

/// How [`Player::close_current`] closes the currently open `play_events`
/// row; see [`journal::complete`]/[`journal::skip`].
enum CloseOutcome {
    Completed,
    Skipped,
}

/// The player: owns mpv, the catalogue pool and desktop notifications, and
/// serialises every command through one lock (deliberately -- playback is
/// inherently one-at-a-time, and this makes every transition atomic with
/// respect to every other).
pub struct Player {
    pool: SqlitePool,
    mpv: Mpv,
    notifier: Mutex<Box<dyn Notifier>>,
    /// See the module doc's "Desktop (FIX-MPRIS)" note: starts as
    /// `NoopDesktop`, swapped for a live `DbusDesktop` by
    /// [`Self::set_desktop`].
    desktop: Mutex<Box<dyn Desktop>>,
    inner: Mutex<PlayerInner>,
    /// Where the sync downloader caches covers, set once by
    /// [`Self::set_covers_dir`]. Unset (tests, headless runs) means no
    /// track carries a cover, exactly as before covers were wired.
    covers_dir: OnceLock<PathBuf>,
    /// Yandex, set once by [`Self::set_remote`]: My Wave, and a stream for a
    /// track with no local file. Unset (tests, headless runs) means neither,
    /// exactly as before the menu needed them.
    remote: OnceLock<Arc<SyncRunner>>,
    /// See the module doc's "fire-and-forget" note: lets a `&self`
    /// `PlayerControl` method reach an owned `Arc<Player>` to spawn work
    /// on, without needing one passed in.
    self_weak: Weak<Player>,
}

impl Player {
    /// Restores in-memory state from `player_state`/`current_track_id`
    /// (FR-012). See the module doc: this never touches mpv.
    pub async fn start(
        pool: SqlitePool,
        mpv: Mpv,
        notifier: Box<dyn Notifier>,
    ) -> Result<Arc<Self>, PlayerError> {
        let persisted = load_persisted_state(&pool).await?;
        let current = match persisted.current_track_id {
            Some(id) => tracks::by_id(&pool, id).await?,
            None => None,
        };
        // A freshly spawned mpv has nothing loaded regardless of what was
        // persisted; claiming `Playing` here would lie to every reader of
        // `snapshot()` (see the module doc).
        let status = match persisted.status {
            PlaybackStatus::Playing => PlaybackStatus::Paused,
            other => other,
        };

        Ok(Arc::new_cyclic(|weak| Player {
            pool,
            mpv,
            notifier: Mutex::new(notifier),
            desktop: Mutex::new(Box::new(NoopDesktop)),
            inner: Mutex::new(PlayerInner {
                status,
                current,
                current_event_id: None,
                event_started_at: None,
                loaded_in_mpv: false,
                mpv_paused: false,
                position_ms: persisted.current_position_ms,
                playing_since: None,
                volume: persisted.volume,
                filter_non_russian: persisted.filter_non_russian,
                started_by: persisted.started_by.unwrap_or_else(|| "auto".to_string()),
                wave: None,
            }),
            covers_dir: OnceLock::new(),
            remote: OnceLock::new(),
            self_weak: weak.clone(),
        }))
    }

    /// See the module doc's "fire-and-forget" note. Upgrading `self_weak`
    /// failing (the last `Arc<Player>` was dropped mid-call, e.g. daemon
    /// shutdown racing an inbound mpris call) is not an error worth
    /// logging -- there is nothing left to act on.
    fn spawn_control<F, Fut>(&self, work: F)
    where
        F: FnOnce(Arc<Player>) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        if let Some(player) = self.self_weak.upgrade() {
            tokio::spawn(work(player));
        }
    }

    /// Spawns the background task turning mpv `end-file` (`eof`) events
    /// into auto-advance (FR-012a; research.md R2's one-ahead scheme).
    /// The returned handle holds no `Player` reference itself -- the task
    /// keeps its own `Arc` clone alive -- so dropping the handle does not
    /// stop it; callers that need a clean shutdown must abort it.
    pub fn spawn_event_loop(self: &Arc<Self>) -> JoinHandle<()> {
        let player = Arc::clone(self);
        let mut events = player.mpv.subscribe();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(MpvEvent::EndFile {
                        reason: EndFileReason::Eof,
                    }) => {
                        if let Err(error) = player.auto_advance().await {
                            tracing::warn!(%error, "auto-advance after eof failed");
                        }
                    }
                    // A respawned mpv starts unpaused, at its default volume.
                    Ok(MpvEvent::Reconnected) => {
                        player.inner.lock().await.mpv_paused = false;
                        if let Err(error) = player.apply_volume().await {
                            tracing::warn!(%error, "restoring the volume after an mpv respawn failed");
                        }
                    }
                    Ok(_other) => {}
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return,
                }
            }
        })
    }

    /// Swaps in a live desktop push target (FIX-MPRIS). Called once from
    /// `main.rs`, after a [`crate::mpris::DbusDesktop`] wrapping this same
    /// `Player` (via `Arc<Player>`'s `PlayerControl` impl below) has been
    /// registered on the session bus -- see the module doc's "Desktop"
    /// note for why this is a post-construction setter rather than a
    /// [`Self::start`] parameter.
    pub async fn set_desktop(&self, desktop: Box<dyn Desktop>) {
        *self.desktop.lock().await = desktop;
    }

    /// Points the player at the cover cache (`config::covers_dir`), so the
    /// current track's cached cover reaches MPRIS (`mpris:artUrl`), the
    /// control protocol's `track.cover_path` and the track-change
    /// notification. Called once from `main.rs`, like [`Self::set_desktop`];
    /// a second call keeps the first directory.
    pub fn set_covers_dir(&self, dir: PathBuf) {
        let _ = self.covers_dir.set(dir);
    }

    /// Wires Yandex in for My Wave and streaming. Called once from
    /// `main.rs`; a second call keeps the first runner.
    pub fn set_remote(&self, runner: Arc<SyncRunner>) {
        let _ = self.remote.set(runner);
    }

    /// The control-protocol `track` for `row`, with its cached cover.
    pub fn protocol_track(&self, row: &TrackRow) -> Track {
        track_row_to_protocol(row, self.cover_of(row.id))
    }

    /// Hands mpv the persisted volume. mpv starts every process at 100, so
    /// `main.rs` calls this once mpv is up and the event loop again after
    /// each respawn.
    pub async fn apply_volume(&self) -> Result<(), PlayerError> {
        let level = self.inner.lock().await.volume;
        self.mpv
            .set_property("volume", json!(mpv_volume(level)))
            .await?;
        Ok(())
    }

    /// The cached cover of `track_id`, when the sync downloader fetched one.
    fn cover_of(&self, track_id: i64) -> Option<PathBuf> {
        cached_cover(self.covers_dir.get().map(PathBuf::as_path), track_id)
    }

    /// `play {track_id?}`: no id resumes (or reloads a restored-but-never-
    /// loaded track), or starts shuffle if stopped; an explicit id always
    /// switches to that track, bypassing the shuffle filter entirely (it
    /// never consults [`Self::select_next`]) and ending My Wave.
    pub async fn play(&self, track_id: Option<i64>, source: &str) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;

        if track_id.is_none() {
            match inner.status {
                PlaybackStatus::Playing => return Ok(()),
                PlaybackStatus::Paused if inner.loaded_in_mpv => {
                    self.mpv.set_pause(false).await?;
                    inner.mpv_paused = false;
                    inner.status = PlaybackStatus::Playing;
                    inner.started_by = source.to_string();
                    inner.playing_since = Some(Instant::now());
                    self.persist(&inner).await?;
                    self.push_status_changed(PlaybackStatus::Playing).await;
                    return Ok(());
                }
                _ => {}
            }
        }

        let track = if let Some(id) = track_id {
            inner.wave = None;
            tracks::by_id(&self.pool, id)
                .await?
                .ok_or(PlayerError::TrackNotFound(id))?
        } else if inner.status == PlaybackStatus::Paused && !inner.loaded_in_mpv {
            // Restored-but-never-loaded: replay the same track rather than
            // shuffling to a different one out from under the user.
            match inner.current.clone() {
                Some(track) => track,
                None => self
                    .select_next(&mut inner)
                    .await?
                    .ok_or(PlayerError::NothingToPlay)?,
            }
        } else {
            self.select_next(&mut inner)
                .await?
                .ok_or(PlayerError::NothingToPlay)?
        };

        if inner.current_event_id.is_some() {
            self.close_current(&mut inner, CloseOutcome::Skipped)
                .await?;
        }
        self.start_track(&mut inner, track, LoadMode::Replace, source)
            .await
    }

    pub async fn pause(&self) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;
        if inner.status != PlaybackStatus::Playing {
            return Ok(());
        }
        self.mpv.set_pause(true).await?;
        inner.mpv_paused = true;
        inner.position_ms = live_position_ms(&inner);
        inner.playing_since = None;
        inner.status = PlaybackStatus::Paused;
        self.persist(&inner).await?;
        self.push_status_changed(PlaybackStatus::Paused).await;
        Ok(())
    }

    pub async fn toggle(&self, source: &str) -> Result<(), PlayerError> {
        let status = self.inner.lock().await.status;
        match status {
            PlaybackStatus::Playing => self.pause().await,
            PlaybackStatus::Paused | PlaybackStatus::Stopped => self.play(None, source).await,
        }
    }

    pub async fn stop(&self) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;
        if inner.status == PlaybackStatus::Stopped {
            return Ok(());
        }
        self.mpv.set_pause(true).await?;
        inner.mpv_paused = true;
        inner.position_ms = live_position_ms(&inner);
        inner.playing_since = None;
        inner.status = PlaybackStatus::Stopped;
        inner.current = None;
        inner.current_event_id = None;
        inner.event_started_at = None;
        inner.loaded_in_mpv = false;
        inner.position_ms = 0;
        inner.wave = None;
        self.persist(&inner).await?;
        self.push_track_changed(PlaybackStatus::Stopped, None).await;
        Ok(())
    }

    /// `next`: marks the current track `skipped` and advances.
    pub async fn next(&self, source: &str) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;
        if inner.current_event_id.is_some() {
            self.close_current(&mut inner, CloseOutcome::Skipped)
                .await?;
        }
        self.advance_to_next_or_stop(&mut inner, source).await
    }

    /// `prev`: replays the track from the `play_events` row immediately
    /// before the current one (any outcome), marking the current track
    /// `skipped`. There is no separate "previous track" concept in
    /// data-model.md beyond the journal, so this is what "before this one"
    /// means here.
    pub async fn prev(&self, source: &str) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;
        let track_id = previous_track_id(&self.pool, inner.current_event_id)
            .await?
            .ok_or(PlayerError::NothingToPlay)?;

        if inner.current_event_id.is_some() {
            self.close_current(&mut inner, CloseOutcome::Skipped)
                .await?;
        }
        let track = tracks::by_id(&self.pool, track_id)
            .await?
            .ok_or(PlayerError::TrackNotFound(track_id))?;
        self.start_track(&mut inner, track, LoadMode::Replace, source)
            .await
    }

    pub async fn seek_relative(&self, offset_ms: i64) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;
        if inner.current.is_none() {
            return Ok(());
        }
        self.mpv.seek(offset_ms as f64 / 1000.0, "relative").await?;
        let base = live_position_ms(&inner);
        inner.position_ms = (base + offset_ms).max(0);
        inner.playing_since = (inner.status == PlaybackStatus::Playing).then(Instant::now);
        self.persist(&inner).await?;
        self.push_seeked(inner.position_ms).await;
        Ok(())
    }

    /// `mpris` `SetPosition`: ignores a stale `track_id` (the MPRIS spec's
    /// own contract for a race between a seek and a track change) instead
    /// of erroring.
    pub async fn seek_absolute(&self, track_id: i64, position_ms: i64) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;
        let matches_current = matches!(&inner.current, Some(track) if track.id == track_id);
        if !matches_current {
            return Ok(());
        }
        self.mpv
            .seek(position_ms as f64 / 1000.0, "absolute")
            .await?;
        inner.position_ms = position_ms.max(0);
        inner.playing_since = (inner.status == PlaybackStatus::Playing).then(Instant::now);
        self.persist(&inner).await?;
        self.push_seeked(inner.position_ms).await;
        Ok(())
    }

    /// `volume {level}`: `level` is loudness as heard, 0..=100, and is what
    /// `state` and MPRIS `Volume` report; mpv gets it through [`mpv_volume`].
    pub async fn set_volume(&self, level: u8) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;
        let clamped = level.min(100);
        self.mpv
            .set_property("volume", json!(mpv_volume(clamped)))
            .await?;
        inner.volume = clamped;
        self.persist(&inner).await?;
        self.push_properties_changed(vec![Property::Volume(f64::from(clamped) / 100.0)])
            .await;
        Ok(())
    }

    /// `wave.start`: My Wave becomes the source of every next track until
    /// a track is played by id, a list is started or playback stops. The
    /// queue is cleared first: it outranks the wave in [`Self::select_next`],
    /// and a list started from the menu fills it with hundreds of likes.
    pub async fn start_wave(&self, source: &str) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;
        sqlx::query("DELETE FROM queue").execute(&self.pool).await?;
        inner.wave = Some(Wave::default());
        let track = match self.select_next(&mut inner).await {
            Ok(Some(track)) => track,
            Ok(None) => {
                inner.wave = None;
                return Err(PlayerError::NothingToPlay);
            }
            Err(error) => {
                inner.wave = None;
                return Err(error);
            }
        };
        if inner.current_event_id.is_some() {
            self.close_current(&mut inner, CloseOutcome::Skipped)
                .await?;
        }
        self.start_track(&mut inner, track, LoadMode::Replace, source)
            .await
    }

    /// `filter.set {non_russian_only}` (T030, control.rs): flips the
    /// automatic-selection language filter [`Self::select_next`] reads on
    /// every shuffle pick, and persists it immediately so a restart sees
    /// the same value ([`load_persisted_state`]). Never consulted by an
    /// explicit `play {track_id}` or `queue.add` -- both reach a track by
    /// id directly and never call [`Self::select_next`], so neither is
    /// affected by this flag (contracts/control-protocol.md `filter.set`'s
    /// own scope: "applied to automatic selection only").
    pub async fn set_filter_non_russian(&self, value: bool) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;
        inner.filter_non_russian = value;
        self.persist(&inner).await?;
        Ok(())
    }

    pub async fn snapshot(&self) -> PlayerSnapshot {
        let inner = self.inner.lock().await;
        PlayerSnapshot {
            status: inner.status,
            track: inner
                .current
                .as_ref()
                .map(|row| track_row_to_protocol(row, self.cover_of(row.id))),
            position_ms: live_position_ms(&inner),
            volume: inner.volume,
        }
    }

    /// Whether My Wave picks the next track (`state.wave`).
    pub async fn wave_active(&self) -> bool {
        self.inner.lock().await.wave.is_some()
    }

    /// Whether the supervised mpv IPC session is currently connected
    /// (`control.rs`'s `status` response; see [`crate::mpv::Mpv::is_connected`]).
    pub fn mpv_connected(&self) -> bool {
        self.mpv.is_connected()
    }

    /// Reacts to mpv's `end-file` (`eof`): closes the current track as
    /// `completed` and advances -- the one-ahead `append-play` path (see
    /// [`Self::advance_to_next_or_stop`]).
    async fn auto_advance(&self) -> Result<(), PlayerError> {
        let mut inner = self.inner.lock().await;
        if inner.current_event_id.is_some() {
            self.close_current(&mut inner, CloseOutcome::Completed)
                .await?;
        }
        self.advance_to_next_or_stop(&mut inner, "auto").await
    }

    /// Shared tail of [`Self::next`] and [`Self::auto_advance`]: pick the
    /// next track (queue, else shuffle) and load it, or fall back to
    /// `Stopped` when nothing is playable -- an empty catalogue/queue is a
    /// normal state, not an error worth surfacing to the caller.
    async fn advance_to_next_or_stop(
        &self,
        inner: &mut PlayerInner,
        source: &str,
    ) -> Result<(), PlayerError> {
        match self.select_next(inner).await? {
            Some(track) => {
                // Only the eof-triggered auto-advance gets the gapless
                // one-ahead `append-play` scheme (research.md R2); a
                // manual next/prev/play is an explicit switch, not a
                // continuation, so a plain replace is enough.
                let mode = if source == "auto" {
                    LoadMode::AppendPlay
                } else {
                    LoadMode::Replace
                };
                self.start_track(inner, track, mode, source).await
            }
            None => {
                inner.status = PlaybackStatus::Stopped;
                inner.current = None;
                inner.current_event_id = None;
                inner.event_started_at = None;
                inner.loaded_in_mpv = false;
                inner.position_ms = 0;
                inner.playing_since = None;
                inner.wave = None;
                self.persist(inner).await?;
                self.push_track_changed(PlaybackStatus::Stopped, None).await;
                Ok(())
            }
        }
    }

    /// Queue pop, else the next track of My Wave while it plays, else a
    /// uniformly-random shuffle from `pool(filter)` (FR-012a). A queued
    /// track with no file (or since removed from the catalogue) is dropped
    /// and the queue keeps draining rather than failing the whole selection.
    async fn select_next(&self, inner: &mut PlayerInner) -> Result<Option<TrackRow>, PlayerError> {
        loop {
            let Some(track_id) = pop_queue_head(&self.pool).await? else {
                break;
            };
            if let Some(track) = tracks::by_id(&self.pool, track_id).await?
                && track.file_path.is_some()
            {
                return Ok(Some(track));
            }
        }

        if let Some(wave) = inner.wave.as_mut() {
            let Some(remote) = self.remote.get() else {
                return Ok(None);
            };
            return Ok(wave.next(remote).await?);
        }

        let filter = PoolFilter {
            lang: inner.filter_non_russian.then_some(LangClass::Other),
        };
        let candidates = tracks::pool(&self.pool, filter).await?;
        if candidates.is_empty() {
            return Ok(None);
        }
        let index = random_index(candidates.len());
        Ok(candidates.into_iter().nth(index))
    }

    /// Loads `track` into mpv, opens its `play_events` row, and updates
    /// every piece of state a track change touches (persisted state,
    /// desktop notification). Assumes the caller already closed whatever
    /// was open before (or that nothing was).
    async fn start_track(
        &self,
        inner: &mut PlayerInner,
        track: TrackRow,
        mode: LoadMode,
        source: &str,
    ) -> Result<(), PlayerError> {
        let location = match track.file_path.clone() {
            Some(relative_path) => {
                let collection_root = settings::get_collection_root(&self.pool).await?;
                collection_root
                    .join(relative_path)
                    .to_string_lossy()
                    .into_owned()
            }
            // Not downloaded yet (a like newer than the last sync, a wave
            // track): stream it, when Yandex is wired in.
            None => match self.remote.get() {
                Some(remote) => remote.stream_url(track.id, track.album_id).await?,
                None => return Err(PlayerError::TrackNotFound(track.id)),
            },
        };

        self.mpv.loadfile(&location, mode).await?;
        if inner.mpv_paused {
            self.mpv.set_pause(false).await?;
            inner.mpv_paused = false;
        }

        let now = Utc::now();
        let event_id = journal::start(&self.pool, track.id, source, now).await?;

        inner.current_event_id = Some(event_id);
        inner.event_started_at = Some(now);
        inner.loaded_in_mpv = true;
        inner.position_ms = 0;
        inner.playing_since = Some(Instant::now());
        inner.status = PlaybackStatus::Playing;
        inner.started_by = source.to_string();
        inner.current = Some(track.clone());

        self.persist(inner).await?;
        self.push_track_notification(&track).await;
        self.push_track_changed(PlaybackStatus::Playing, Some(&track))
            .await;

        Ok(())
    }

    /// Closes the currently open `play_events` row (if any) with
    /// `outcome`. A no-op when nothing is open (e.g. right after
    /// [`Self::stop`], whose own doc explains why it leaves its row open).
    async fn close_current(
        &self,
        inner: &mut PlayerInner,
        outcome: CloseOutcome,
    ) -> Result<(), PlayerError> {
        let Some(event_id) = inner.current_event_id else {
            return Ok(());
        };
        let started_at = inner.event_started_at.unwrap_or_else(Utc::now);
        let now = Utc::now();
        let elapsed_ms = (now - started_at).num_milliseconds().max(0);
        match outcome {
            CloseOutcome::Completed => {
                journal::complete(&self.pool, event_id, now, elapsed_ms).await?
            }
            CloseOutcome::Skipped => journal::skip(&self.pool, event_id, now, elapsed_ms).await?,
        };
        Ok(())
    }

    /// Writes every field of `player_state`'s single row that this module
    /// owns (FR-012's restore reads these back in [`Player::start`]).
    async fn persist(&self, inner: &PlayerInner) -> Result<(), PlayerError> {
        let current_track_id = inner.current.as_ref().map(|track| track.id);
        let paused_at = (inner.status == PlaybackStatus::Paused).then(|| Utc::now().to_rfc3339());
        sqlx::query(
            "UPDATE player_state SET current_track_id = ?, current_position_ms = ?, \
             status = ?, started_by = ?, paused_at = ?, filter_non_russian = ?, volume = ? \
             WHERE id = 1",
        )
        .bind(current_track_id)
        .bind(live_position_ms(inner))
        .bind(status_to_sql(inner.status))
        .bind(&inner.started_by)
        .bind(paused_at)
        .bind(inner.filter_non_russian)
        .bind(i64::from(inner.volume))
        .execute(&self.pool)
        .await
        .map_err(PlayerError::Storage)?;
        Ok(())
    }

    /// Best-effort desktop notification on a track change (T027's
    /// [`Notifier`]) -- never a reason to fail the playback command that
    /// triggered it.
    async fn push_track_notification(&self, track: &TrackRow) {
        let notification = TrackNotification::new(
            track.title.clone(),
            track.artists.join(", "),
            track.album.clone(),
            self.cover_of(track.id),
        );
        let mut notifier = self.notifier.lock().await;
        if let Err(error) = notifier.notify(&notification).await {
            tracing::warn!(%error, "failed to show desktop notification for track change");
        }
    }

    /// Pushes MPRIS `PropertiesChanged` for a transition that changes the
    /// current track (a new one loaded, or the current one cleared on
    /// `Stopped`) -- always both `Metadata` and `PlaybackStatus` together,
    /// since in this state machine loading a track always lands on
    /// `Playing` and clearing one always lands on `Stopped` (FIX-MPRIS).
    async fn push_track_changed(&self, status: PlaybackStatus, track: Option<&TrackRow>) {
        let metadata = track
            .map(|track| metadata_for_track(&track_row_to_protocol(track, self.cover_of(track.id))))
            .unwrap_or_else(no_track_metadata);
        self.push_properties_changed(vec![
            Property::Metadata(metadata),
            Property::PlaybackStatus(status),
        ])
        .await;
    }

    /// Pushes MPRIS `PropertiesChanged` for a transition that changes only
    /// `PlaybackStatus`, the current track staying the same (pause/resume;
    /// FIX-MPRIS).
    async fn push_status_changed(&self, status: PlaybackStatus) {
        self.push_properties_changed(vec![Property::PlaybackStatus(status)])
            .await;
    }

    /// Best-effort `PropertiesChanged` emit, shared by
    /// [`Self::push_track_changed`]/[`Self::push_status_changed`] -- a
    /// session-bus failure never fails the playback command that triggered
    /// it, same philosophy as [`Self::push_track_notification`].
    async fn push_properties_changed(&self, properties: Vec<Property>) {
        let desktop = self.desktop.lock().await;
        if let Err(error) = desktop.properties_changed(properties).await {
            tracing::warn!(%error, "failed to push mpris PropertiesChanged");
        }
    }

    /// Pushes MPRIS `Seeked` after a seek completes, absolute or relative
    /// (FIX-MPRIS). `Position` is deliberately excluded from
    /// `PropertiesChanged` by the MPRIS spec (see `mpris_server::Property`'s
    /// own doc comment) -- `Seeked` is the only channel for it.
    async fn push_seeked(&self, position_ms: i64) {
        let desktop = self.desktop.lock().await;
        if let Err(error) = desktop.seeked(position_ms).await {
            tracing::warn!(%error, "failed to push mpris Seeked");
        }
    }
}

/// Bridges mpris-server's inbound calls to [`Player`]'s own richer,
/// `Result`-returning API: mpris methods return `()` (mpris-server's own
/// contract, `mpris.rs`'s `PlayerControl`), so every failure here is
/// logged and swallowed rather than surfaced -- there is no mpris error
/// channel to put it on.
impl PlayerControl for Player {
    async fn play(&self) {
        self.spawn_control(|player| async move {
            if let Err(error) = Player::play(&player, None, "mpris").await {
                tracing::warn!(%error, "mpris play failed");
            }
        });
    }

    async fn pause(&self) {
        self.spawn_control(|player| async move {
            if let Err(error) = Player::pause(&player).await {
                tracing::warn!(%error, "mpris pause failed");
            }
        });
    }

    async fn play_pause(&self) {
        self.spawn_control(|player| async move {
            if let Err(error) = Player::toggle(&player, "mpris").await {
                tracing::warn!(%error, "mpris play_pause failed");
            }
        });
    }

    async fn stop(&self) {
        self.spawn_control(|player| async move {
            if let Err(error) = Player::stop(&player).await {
                tracing::warn!(%error, "mpris stop failed");
            }
        });
    }

    async fn next(&self) {
        self.spawn_control(|player| async move {
            if let Err(error) = Player::next(&player, "mpris").await {
                tracing::warn!(%error, "mpris next failed");
            }
        });
    }

    async fn previous(&self) {
        self.spawn_control(|player| async move {
            if let Err(error) = Player::prev(&player, "mpris").await {
                tracing::warn!(%error, "mpris previous failed");
            }
        });
    }

    async fn seek_by(&self, offset_ms: i64) {
        self.spawn_control(move |player| async move {
            if let Err(error) = Player::seek_relative(&player, offset_ms).await {
                tracing::warn!(%error, "mpris seek failed");
            }
        });
    }

    async fn set_position(&self, track_id: i64, position_ms: i64) {
        self.spawn_control(move |player| async move {
            if let Err(error) = Player::seek_absolute(&player, track_id, position_ms).await {
                tracing::warn!(%error, "mpris set_position failed");
            }
        });
    }

    async fn set_volume(&self, volume: u8) {
        self.spawn_control(move |player| async move {
            if let Err(error) = Player::set_volume(&player, volume).await {
                tracing::warn!(%error, "mpris set_volume failed");
            }
        });
    }

    async fn snapshot(&self) -> PlayerSnapshot {
        Player::snapshot(self).await
    }
}

/// Lets [`crate::mpris::DbusDesktop`] hold a shared handle to the very
/// same [`Player`] instance the rest of the daemon uses (an `Arc` clone),
/// rather than a second, disconnected one -- `DbusDesktop::connect` needs
/// to own its `P: PlayerControl` outright (moved into `mpris_server::Server`),
/// and `Arc<Player>` is the cheap-to-clone, shared-ownership handle
/// `main.rs` already gets back from [`Player::start`] (FIX-MPRIS).
///
/// Every method forwards through the fully-qualified `<Player as
/// PlayerControl>` path via `self.as_ref()`, not a plain `self.play()`:
/// `Player` also has an inherent method of the same name with a different
/// signature (`play(&self, track_id: Option<i64>, source: &str)`), and
/// inherent methods win name resolution over trait methods, so a bare
/// `self.play()` here would resolve to that one and fail to typecheck
/// against zero arguments.
impl PlayerControl for Arc<Player> {
    async fn play(&self) {
        <Player as PlayerControl>::play(self.as_ref()).await;
    }

    async fn pause(&self) {
        <Player as PlayerControl>::pause(self.as_ref()).await;
    }

    async fn play_pause(&self) {
        <Player as PlayerControl>::play_pause(self.as_ref()).await;
    }

    async fn stop(&self) {
        <Player as PlayerControl>::stop(self.as_ref()).await;
    }

    async fn next(&self) {
        <Player as PlayerControl>::next(self.as_ref()).await;
    }

    async fn previous(&self) {
        <Player as PlayerControl>::previous(self.as_ref()).await;
    }

    async fn seek_by(&self, offset_ms: i64) {
        <Player as PlayerControl>::seek_by(self.as_ref(), offset_ms).await;
    }

    async fn set_position(&self, track_id: i64, position_ms: i64) {
        <Player as PlayerControl>::set_position(self.as_ref(), track_id, position_ms).await;
    }

    async fn set_volume(&self, volume: u8) {
        <Player as PlayerControl>::set_volume(self.as_ref(), volume).await;
    }

    async fn snapshot(&self) -> PlayerSnapshot {
        <Player as PlayerControl>::snapshot(self.as_ref()).await
    }
}

fn status_to_sql(status: PlaybackStatus) -> &'static str {
    match status {
        PlaybackStatus::Playing => "playing",
        PlaybackStatus::Paused => "paused",
        PlaybackStatus::Stopped => "stopped",
    }
}

fn status_from_sql(raw: &str) -> Result<PlaybackStatus, PlayerError> {
    match raw {
        "playing" => Ok(PlaybackStatus::Playing),
        "paused" => Ok(PlaybackStatus::Paused),
        "stopped" => Ok(PlaybackStatus::Stopped),
        other => Err(PlayerError::CorruptStatus(other.to_string())),
    }
}

/// Reads `player_state`'s single row (`id = 1`, guaranteed by the schema's
/// migration and CHECK constraint).
async fn load_persisted_state(pool: &SqlitePool) -> Result<PersistedState, PlayerError> {
    let row = sqlx::query(
        "SELECT current_track_id, current_position_ms, status, started_by, \
         filter_non_russian, volume FROM player_state WHERE id = 1",
    )
    .fetch_one(pool)
    .await
    .map_err(PlayerError::Storage)?;

    let status_raw: String = row.try_get("status").map_err(PlayerError::Storage)?;
    let status = status_from_sql(&status_raw)?;
    let volume_raw: i64 = row.try_get("volume").map_err(PlayerError::Storage)?;

    Ok(PersistedState {
        current_track_id: row
            .try_get("current_track_id")
            .map_err(PlayerError::Storage)?,
        current_position_ms: row
            .try_get("current_position_ms")
            .map_err(PlayerError::Storage)?,
        status,
        started_by: row.try_get("started_by").map_err(PlayerError::Storage)?,
        filter_non_russian: row
            .try_get("filter_non_russian")
            .map_err(PlayerError::Storage)?,
        volume: u8::try_from(volume_raw).unwrap_or(100),
    })
}

/// Pops the lowest `position` row off `queue`, keeping the remaining
/// positions dense (data-model.md: "dense, 0-based").
async fn pop_queue_head(pool: &SqlitePool) -> Result<Option<i64>, sqlx::Error> {
    let row = sqlx::query("SELECT position, track_id FROM queue ORDER BY position LIMIT 1")
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let position: i64 = row.try_get("position")?;
    let track_id: i64 = row.try_get("track_id")?;

    sqlx::query("DELETE FROM queue WHERE position = ?")
        .bind(position)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE queue SET position = position - 1 WHERE position > ?")
        .bind(position)
        .execute(pool)
        .await?;

    Ok(Some(track_id))
}

/// The `track_id` of the most recent `play_events` row other than
/// `exclude_event_id`, used by [`Player::prev`].
async fn previous_track_id(
    pool: &SqlitePool,
    exclude_event_id: Option<i64>,
) -> Result<Option<i64>, sqlx::Error> {
    let row =
        sqlx::query("SELECT track_id FROM play_events WHERE id != ? ORDER BY id DESC LIMIT 1")
            .bind(exclude_event_id.unwrap_or(-1))
            .fetch_optional(pool)
            .await?;
    row.map(|row| row.try_get::<i64, _>("track_id")).transpose()
}

/// Picks a uniformly random index in `0..len`; `len == 0` returns `0`
/// (callers must check emptiness themselves -- this never divides by
/// zero). See the module doc for why there is no `rand` dependency.
fn random_index(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let calls = CALLS.fetch_add(1, Ordering::Relaxed);
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let nanos = elapsed
        .as_secs()
        .wrapping_mul(1_000_000_000)
        .wrapping_add(u64::from(elapsed.subsec_nanos()));
    let seed = nanos ^ calls.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(std::process::id());
    (splitmix64(seed) % len as u64) as usize
}

/// splitmix64 (Vigna): a small, fast, well-mixed PRNG step used only to
/// spread [`random_index`]'s seed -- not a security primitive.
fn splitmix64(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The position reported to every caller (`snapshot`, `persist`): the last
/// mpv-acknowledged `position_ms` plus wall-clock time elapsed since
/// `playing_since` (`0` while `playing_since` is `None`, i.e. paused or
/// stopped), clamped to the current track's `duration_ms` when known so a
/// slow poller never reports past the end of the file. See the module
/// doc's "`position_ms` is a wall-clock anchor" bullet for why this reads
/// a clock instead of an observed mpv property.
/// mpv's `volume` for a `level` that is linear in loudness as heard.
///
/// Loudness follows sound pressure to the power 0.6 (Stevens' power law:
/// every -10 dB halves it), and mpv scales pressure by `(volume/100)^3`. So
/// for `level/100` to be the fraction of full loudness, mpv needs
/// `100 * (level/100)^(1/(0.6*3))`: 50 sounds half as loud as 100
/// (-10 dB, mpv 68), 20 is -23 dB (mpv 41), where passing `level` straight
/// through made 20 a near-silent -42 dB.
fn mpv_volume(level: u8) -> f64 {
    let fraction = f64::from(level.min(100)) / 100.0;
    100.0 * fraction.powf(5.0 / 9.0)
}

fn live_position_ms(inner: &PlayerInner) -> i64 {
    let elapsed_ms = inner
        .playing_since
        .map(|since| since.elapsed().as_millis() as i64)
        .unwrap_or(0);
    let position_ms = inner.position_ms + elapsed_ms;
    match inner.current.as_ref().and_then(|track| track.duration_ms) {
        Some(duration_ms) => position_ms.min(duration_ms),
        None => position_ms,
    }
}

/// `covers_dir/<track_id>.jpg` when that file exists, else `None`: covers
/// come only from what the sync downloader already cached. Fetching one at
/// play time would tell Yandex what is being heard (README, FR-026).
fn cached_cover(covers_dir: Option<&Path>, track_id: i64) -> Option<PathBuf> {
    let path = config::cover_file(covers_dir?, track_id);
    path.is_file().then_some(path)
}

/// Maps a catalogue row to the control-protocol `track` DTO, with `cover`
/// (see [`cached_cover`]) as `cover_path`. A path that is not UTF-8 cannot
/// travel as a JSON string or a `file://` URL, so it is dropped.
fn track_row_to_protocol(row: &TrackRow, cover: Option<PathBuf>) -> Track {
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
        cover_path: cover.and_then(|path| path.to_str().map(str::to_owned)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aurlune_core::protocol::TrackSource;

    fn sample_row(id: i64) -> TrackRow {
        TrackRow {
            id,
            album_id: 7,
            title: "Prayer".to_string(),
            artists: vec!["Neil Cowley".to_string()],
            album: None,
            genre: None,
            year: None,
            duration_ms: Some(352_000),
            explicit: false,
            has_lyrics: false,
            lyrics_lang: None,
            cover_uri: None,
            lang_class: LangClass::Other,
            lang_override: None,
            liked: true,
            liked_at: None,
            unliked_at: None,
            source: TrackSource::Sync,
            added_at: "2026-12-14T00:00:00Z".to_string(),
            file_path: Some("/music/prayer.m4a".to_string()),
            codec: None,
            bitrate_kbps: None,
            size_bytes: None,
            downloaded_at: None,
        }
    }

    #[test]
    fn cached_cover_is_the_downloaded_file_of_that_track() {
        let covers = tempfile::tempdir().expect("temp covers dir");
        let file = covers.path().join("80958809.jpg");
        std::fs::write(&file, b"jpg").expect("write a cover");

        assert_eq!(cached_cover(Some(covers.path()), 80_958_809), Some(file));
    }

    #[test]
    fn cached_cover_is_none_without_a_file_or_a_covers_dir() {
        let covers = tempfile::tempdir().expect("temp covers dir");

        assert_eq!(cached_cover(Some(covers.path()), 80_958_809), None);
        assert_eq!(cached_cover(None, 80_958_809), None);
    }

    #[test]
    fn protocol_track_carries_the_cover_path() {
        let cover = PathBuf::from("/cache/aurlune/covers/80958809.jpg");

        let track = track_row_to_protocol(&sample_row(80_958_809), Some(cover));

        assert_eq!(
            track.cover_path.as_deref(),
            Some("/cache/aurlune/covers/80958809.jpg")
        );
        assert_eq!(track_row_to_protocol(&sample_row(1), None).cover_path, None);
    }

    #[test]
    fn status_round_trips_through_its_sql_encoding() {
        for status in [
            PlaybackStatus::Playing,
            PlaybackStatus::Paused,
            PlaybackStatus::Stopped,
        ] {
            let raw = status_to_sql(status);
            assert_eq!(status_from_sql(raw).expect("known status parses"), status);
        }
    }

    #[test]
    fn corrupt_status_text_is_reported_not_panicked_on() {
        let err = status_from_sql("dancing").expect_err("unknown status must error");
        assert!(matches!(err, PlayerError::CorruptStatus(text) if text == "dancing"));
    }

    /// Gain mpv applies at `level`, in dB: mpv's own cubic curve.
    fn gain_db(level: u8) -> f64 {
        20.0 * (mpv_volume(level) / 100.0).powi(3).log10()
    }

    #[test]
    fn volume_level_is_linear_in_loudness() {
        assert_eq!(mpv_volume(0), 0.0);
        assert!((mpv_volume(100) - 100.0).abs() < 1e-9);
        assert!(
            (gain_db(50) + 10.0).abs() < 0.1,
            "half the loudness is -10 dB"
        );
        assert!((gain_db(25) + 20.0).abs() < 0.1, "a quarter is -20 dB");
        assert!(
            gain_db(20) > -24.0,
            "20 must stay well above the old -42 dB"
        );
        assert_eq!(mpv_volume(250), mpv_volume(100));
    }

    #[test]
    fn random_index_never_panics_on_an_empty_pool() {
        assert_eq!(random_index(0), 0);
    }

    #[test]
    fn random_index_always_lands_inside_bounds() {
        for len in [1usize, 2, 7, 64] {
            for _ in 0..200 {
                let index = random_index(len);
                assert!(index < len, "index {index} out of bounds for len {len}");
            }
        }
    }

    #[test]
    fn random_index_is_always_zero_for_a_single_candidate() {
        for _ in 0..50 {
            assert_eq!(random_index(1), 0);
        }
    }
}
