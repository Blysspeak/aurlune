//! MPRIS2 over D-Bus (T026, research.md R3).
//!
//! `mpris-server` 0.10 gives us two traits to implement, `RootInterface`
//! (`org.mpris.MediaPlayer2`) and `PlayerInterface`
//! (`org.mpris.MediaPlayer2.Player`); [`MprisPlayer`] implements both by
//! forwarding to [`PlayerControl`], a small trait the real player (T024,
//! `player.rs`) implements so this file never has to know how commands
//! reach mpv. `identity` is fixed to `"aurlune"` and `can_quit` to `false`
//! per the task: this is a background daemon, not something MPRIS clients
//! should be able to shut down.
//!
//! Registering `MprisPlayer` on the session bus (`mpris_server::Server`)
//! and pushing `PropertiesChanged`/`Seeked` back out is behind the
//! [`Desktop`] trait -- the same idea `notify.rs`'s `Notifier` trait uses
//! (T027) -- so tests and headless runs use [`NoopDesktop`] instead of
//! [`DbusDesktop`] and never touch a real `dbus-daemon`. Registering on
//! the session bus for real, and `busctl --user introspect
//! org.mpris.MediaPlayer2.aurlune /org/mpris/MediaPlayer2`, is the owner's
//! manual check, not something `cargo test` attempts.

use std::future::Future;
use std::pin::Pin;

use aurlune_core::protocol::Track;
use mpris_server::{
    LoopStatus, Metadata, PlaybackRate, PlaybackStatus, PlayerInterface, Property, RootInterface,
    Server, Signal, Time, TrackId, Volume,
    zbus::{self, fdo},
};
use thiserror::Error;

/// `mpris:trackid` objects live under this path, one per Yandex track id
/// (research.md R3: `/org/aurlune/track/<yandex_id>`).
const TRACK_ID_PREFIX: &str = "/org/aurlune/track/";

/// `Identity` (`RootInterface::identity`) and the bus name suffix, so the
/// service ends up at `org.mpris.MediaPlayer2.aurlune`.
const IDENTITY: &str = "aurlune";

/// A read-only snapshot of `player_state` (data-model.md) plus the current
/// track, cheap enough that [`PlayerControl::snapshot`] can be called on
/// every MPRIS property read.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerSnapshot {
    pub status: PlaybackStatus,
    pub track: Option<Track>,
    pub position_ms: i64,
    /// 0..=100, matching `aurlune_core::protocol::VolumeArgs::level`.
    pub volume: u8,
}

/// What `MprisPlayer` needs from the real player (T024) to answer MPRIS
/// method calls and property reads. Deliberately plain milliseconds and
/// our own `track_id: i64`, not `mpris_server::Time`/`TrackId` -- the
/// player should never have to think in MPRIS's units; the conversion
/// happens once, at this file's boundary, the same way provider amounts
/// are normalised at the adapter boundary elsewhere in this project.
///
/// Methods return `impl Future<..> + Send + Sync` rather than being
/// declared `async fn` directly: a plain `async fn` in a trait does not
/// promise anything about the returned future's auto traits, and
/// `mpris-server`'s own `RootInterface`/`PlayerInterface`
/// (`#[trait_variant::make(Send + Sync)]`) require both -- `Send` because
/// `Server` holds its implementor behind an `Arc` shared across the zbus
/// executor, `Sync` because that same `Arc` is read from concurrently.
/// Spelling the bound out here means every implementor (T024 included)
/// gets a compile error up front instead of a confusing failure deep in
/// `Server::new`.
pub trait PlayerControl: Send + Sync {
    fn play(&self) -> impl Future<Output = ()> + Send + Sync;
    fn pause(&self) -> impl Future<Output = ()> + Send + Sync;
    fn play_pause(&self) -> impl Future<Output = ()> + Send + Sync;
    fn stop(&self) -> impl Future<Output = ()> + Send + Sync;
    fn next(&self) -> impl Future<Output = ()> + Send + Sync;
    fn previous(&self) -> impl Future<Output = ()> + Send + Sync;
    /// `mpris` `Seek`: relative offset, may be negative.
    fn seek_by(&self, offset_ms: i64) -> impl Future<Output = ()> + Send + Sync;
    /// `mpris` `SetPosition`: absolute; implementors MUST ignore this when
    /// `track_id` no longer matches the current track (stale seek race,
    /// see `PlayerInterface::set_position`'s own doc).
    fn set_position(
        &self,
        track_id: i64,
        position_ms: i64,
    ) -> impl Future<Output = ()> + Send + Sync;
    /// `volume` is 0..=100; callers already clamped a negative or
    /// out-of-range `mpris` value before calling this.
    fn set_volume(&self, volume: u8) -> impl Future<Output = ()> + Send + Sync;
    fn snapshot(&self) -> impl Future<Output = PlayerSnapshot> + Send + Sync;
}

/// Builds the `mpris:trackid` object path for a Yandex track id.
fn track_id_for(id: i64) -> TrackId {
    TrackId::try_from(format!("{TRACK_ID_PREFIX}{id}")).unwrap_or(TrackId::NO_TRACK)
}

/// The inverse of [`track_id_for`], for `PlayerInterface::set_position`.
/// `None` for anything that is not one of our own track ids (including
/// `TrackId::NO_TRACK`) -- `PlayerInterface::set_position` below treats
/// that as the "stale, ignore" case the MPRIS spec asks for.
fn track_id_to_i64(track_id: &TrackId) -> Option<i64> {
    track_id
        .as_str()
        .strip_prefix(TRACK_ID_PREFIX)?
        .parse()
        .ok()
}

/// Builds the MPRIS `Metadata` map for `track`: `mpris:trackid`,
/// `mpris:length`, `mpris:artUrl` (the cached cover as a `file://` URL,
/// same convention as `notify.rs`'s `cover_uri`), `xesam:title`,
/// `xesam:artist`, `xesam:album`. `album`/`artUrl` are omitted entirely
/// when the track has none, rather than sent as an empty string.
pub fn metadata_for_track(track: &Track) -> Metadata {
    let mut builder = Metadata::builder()
        .trackid(track_id_for(track.id))
        .length(Time::from_millis(track.duration_ms))
        .title(track.title.clone())
        .artist(track.artists.clone());

    if let Some(album) = &track.album {
        builder = builder.album(album.clone());
    }
    if let Some(cover_path) = &track.cover_path {
        builder = builder.art_url(format!("file://{cover_path}"));
    }

    builder.build()
}

/// The `Metadata` MPRIS sends when nothing is loaded: just `mpris:trackid`
/// set to [`TrackId::NO_TRACK`], no other keys. Shared by
/// [`PlayerInterface::metadata`] below and by `player.rs`'s desktop-push
/// wiring (FIX-MPRIS) so both build the exact same "nothing playing"
/// value instead of duplicating this two-line construction.
pub fn no_track_metadata() -> Metadata {
    Metadata::builder().trackid(TrackId::NO_TRACK).build()
}

/// Bridges [`PlayerControl`] to `mpris-server`'s `RootInterface`/
/// `PlayerInterface`; this is the `T` a [`Server::new`] registers on the
/// session bus. Root properties beyond `identity`/`can_quit` are fixed,
/// conservative values (no raise, no fullscreen, no URI opening) since
/// aurlune has no window and only ever plays local files it already
/// downloaded.
pub struct MprisPlayer<P> {
    control: P,
}

impl<P: PlayerControl> MprisPlayer<P> {
    pub fn new(control: P) -> Self {
        Self { control }
    }
}

impl<P: PlayerControl> RootInterface for MprisPlayer<P> {
    async fn raise(&self) -> fdo::Result<()> {
        Ok(())
    }

    async fn quit(&self) -> fdo::Result<()> {
        Ok(())
    }

    async fn can_quit(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn set_fullscreen(&self, _fullscreen: bool) -> zbus::Result<()> {
        Ok(())
    }

    async fn can_set_fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn can_raise(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn has_track_list(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn identity(&self) -> fdo::Result<String> {
        Ok(IDENTITY.to_string())
    }

    async fn desktop_entry(&self) -> fdo::Result<String> {
        Ok(IDENTITY.to_string())
    }

    async fn supported_uri_schemes(&self) -> fdo::Result<Vec<String>> {
        Ok(vec!["file".to_string()])
    }

    async fn supported_mime_types(&self) -> fdo::Result<Vec<String>> {
        Ok(vec!["audio/aac".to_string(), "audio/mp4".to_string()])
    }
}

impl<P: PlayerControl> PlayerInterface for MprisPlayer<P> {
    async fn next(&self) -> fdo::Result<()> {
        self.control.next().await;
        Ok(())
    }

    async fn previous(&self) -> fdo::Result<()> {
        self.control.previous().await;
        Ok(())
    }

    async fn pause(&self) -> fdo::Result<()> {
        self.control.pause().await;
        Ok(())
    }

    async fn play_pause(&self) -> fdo::Result<()> {
        self.control.play_pause().await;
        Ok(())
    }

    async fn stop(&self) -> fdo::Result<()> {
        self.control.stop().await;
        Ok(())
    }

    async fn play(&self) -> fdo::Result<()> {
        self.control.play().await;
        Ok(())
    }

    async fn seek(&self, offset: Time) -> fdo::Result<()> {
        self.control.seek_by(offset.as_millis()).await;
        Ok(())
    }

    async fn set_position(&self, track_id: TrackId, position: Time) -> fdo::Result<()> {
        if let Some(id) = track_id_to_i64(&track_id) {
            self.control.set_position(id, position.as_millis()).await;
        }
        Ok(())
    }

    async fn open_uri(&self, _uri: String) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(
            "aurlune has no supported URI scheme; queue tracks through the control socket".into(),
        ))
    }

    async fn playback_status(&self) -> fdo::Result<PlaybackStatus> {
        Ok(self.control.snapshot().await.status)
    }

    async fn loop_status(&self) -> fdo::Result<LoopStatus> {
        Ok(LoopStatus::None)
    }

    async fn set_loop_status(&self, _loop_status: LoopStatus) -> zbus::Result<()> {
        Ok(())
    }

    async fn rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn set_rate(&self, _rate: PlaybackRate) -> zbus::Result<()> {
        Ok(())
    }

    async fn shuffle(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn set_shuffle(&self, _shuffle: bool) -> zbus::Result<()> {
        Ok(())
    }

    async fn metadata(&self) -> fdo::Result<Metadata> {
        let snapshot = self.control.snapshot().await;
        Ok(match &snapshot.track {
            Some(track) => metadata_for_track(track),
            None => no_track_metadata(),
        })
    }

    async fn volume(&self) -> fdo::Result<Volume> {
        Ok(f64::from(self.control.snapshot().await.volume) / 100.0)
    }

    async fn set_volume(&self, volume: Volume) -> zbus::Result<()> {
        let level = (volume.clamp(0.0, 1.0) * 100.0).round() as u8;
        self.control.set_volume(level).await;
        Ok(())
    }

    async fn position(&self) -> fdo::Result<Time> {
        Ok(Time::from_millis(self.control.snapshot().await.position_ms))
    }

    async fn minimum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn maximum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn can_go_next(&self) -> fdo::Result<bool> {
        Ok(true)
    }

    async fn can_go_previous(&self) -> fdo::Result<bool> {
        Ok(true)
    }

    async fn can_play(&self) -> fdo::Result<bool> {
        Ok(true)
    }

    async fn can_pause(&self) -> fdo::Result<bool> {
        Ok(true)
    }

    async fn can_seek(&self) -> fdo::Result<bool> {
        Ok(true)
    }

    async fn can_control(&self) -> fdo::Result<bool> {
        Ok(true)
    }
}

/// Failure pushing an update to the session bus. Never a reason to stop
/// playback -- same philosophy as `notify.rs`'s `NotifyError`: callers log
/// it and carry on.
#[derive(Debug, Error)]
pub enum DesktopError {
    #[error("failed to emit mpris PropertiesChanged: {0}")]
    PropertiesChanged(#[source] zbus::Error),
    #[error("failed to emit mpris Seeked: {0}")]
    Seeked(#[source] zbus::Error),
}

/// Abstracts "a registered `org.mpris.MediaPlayer2.aurlune` service that
/// can push updates" so the rest of the daemon (T024's player, on every
/// track/state change) does not need to know whether a real session bus
/// is available. [`NoopDesktop`] is what tests and headless runs use;
/// [`DbusDesktop`] is production. `&self` (not `&mut self`) because,
/// unlike `notify.rs`'s `Notifier`, a `DbusDesktop` is expected to be
/// shared (`Arc`) across whatever concurrently reports track and state
/// changes.
///
/// Returns a boxed future (`Pin<Box<dyn Future<..> + Send + 'a>>`) rather
/// than a plain RPITIT (`-> impl Future<..> + Send`): `player.rs` (FIX-MPRIS)
/// stores this behind `Mutex<Box<dyn Desktop>>`, and a trait with an RPITIT
/// method is not dyn-compatible (the returned future has no nameable,
/// object-safe type) -- the exact same reason `notify.rs`'s `Notifier`
/// trait already uses this shape; see its doc.
pub trait Desktop: Send + Sync {
    fn properties_changed(
        &self,
        properties: Vec<Property>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DesktopError>> + Send + '_>>;

    fn seeked(
        &self,
        position_ms: i64,
    ) -> Pin<Box<dyn Future<Output = Result<(), DesktopError>> + Send + '_>>;
}

/// Production [`Desktop`]: a live `mpris-server` [`Server`] registered on
/// the session bus at `org.mpris.MediaPlayer2.aurlune`.
pub struct DbusDesktop<P: PlayerControl + 'static> {
    server: Server<MprisPlayer<P>>,
}

impl<P: PlayerControl + 'static> DbusDesktop<P> {
    /// Registers `org.mpris.MediaPlayer2.aurlune` on the session bus.
    /// Fails when there is no session bus to connect to (headless CI,
    /// most test environments) -- callers there should fall back to
    /// [`NoopDesktop`] instead of propagating this as a daemon-fatal
    /// error, since MPRIS is a convenience, not the control socket.
    pub async fn connect(control: P) -> zbus::Result<Self> {
        let server = Server::new(IDENTITY, MprisPlayer::new(control)).await?;
        Ok(Self { server })
    }
}

impl<P: PlayerControl + 'static> Desktop for DbusDesktop<P> {
    fn properties_changed(
        &self,
        properties: Vec<Property>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DesktopError>> + Send + '_>> {
        Box::pin(async move {
            self.server
                .properties_changed(properties)
                .await
                .map_err(DesktopError::PropertiesChanged)
        })
    }

    fn seeked(
        &self,
        position_ms: i64,
    ) -> Pin<Box<dyn Future<Output = Result<(), DesktopError>> + Send + '_>> {
        Box::pin(async move {
            self.server
                .emit(Signal::Seeked {
                    position: Time::from_millis(position_ms),
                })
                .await
                .map_err(DesktopError::Seeked)
        })
    }
}

/// Test/headless [`Desktop`]: never touches D-Bus, always succeeds.
#[derive(Debug, Default)]
pub struct NoopDesktop;

impl Desktop for NoopDesktop {
    fn properties_changed(
        &self,
        _properties: Vec<Property>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DesktopError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    fn seeked(
        &self,
        _position_ms: i64,
    ) -> Pin<Box<dyn Future<Output = Result<(), DesktopError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}
