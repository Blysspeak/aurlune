//! Desktop notifications on track change (T027, research.md R4).
//!
//! `notify-rust` over D-Bus: `summary` is the track title, `body` is the
//! artist (and album, when known), `image-path` is the cached cover file
//! (`$XDG_CACHE_HOME/aurlune/covers/<id>.jpg` -- `sync/downloader.rs`
//! populates that cache; this module only ever reads a path handed to it).
//! Consecutive track changes reuse the previous notification's id so the
//! desktop updates one bubble instead of stacking a new one per track.
//!
//! Actually sending is behind the [`Notifier`] trait -- the same idea
//! `mpris.rs`'s `Desktop` trait uses (T026) -- so `player.rs` and its
//! tests can depend on "something that shows a notification" without ever
//! touching the real D-Bus session: [`DesktopNotifier`] is the production
//! implementation, [`NoopNotifier`] is what tests (and this crate's own
//! unit test below) use instead.
//!
//! `mod notify;` is still private in `lib.rs` and nothing outside this
//! file constructs these types yet -- `player.rs` (T024) and `control.rs`
//! (T025) are what will actually call [`DesktopNotifier::notify`] on a
//! track change. Until that wiring lands, `#![allow(dead_code)]` below is
//! the honest way to stay clippy-clean without editing `lib.rs`, which is
//! outside this task's file list.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use notify_rust::Notification;
use thiserror::Error;

/// The pieces of a track a notification bubble shows. Deliberately a
/// small, catalogue-independent struct rather than `aurlune_core`'s
/// `TrackRow` -- this module only ever needs these four fields, and
/// `player.rs` (T024) is free to build one from whatever shape its queue
/// ends up holding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackNotification {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub cover_path: Option<PathBuf>,
}

impl TrackNotification {
    pub fn new(
        title: impl Into<String>,
        artist: impl Into<String>,
        album: Option<String>,
        cover_path: Option<PathBuf>,
    ) -> Self {
        Self {
            title: title.into(),
            artist: artist.into(),
            album,
            cover_path,
        }
    }

    /// `body` per research.md R4: the artist, plus the album when it is
    /// known and non-empty.
    fn body(&self) -> String {
        match &self.album {
            Some(album) if !album.is_empty() => format!("{} \u{2014} {album}", self.artist),
            _ => self.artist.clone(),
        }
    }
}

/// A cached cover path as the `file://` URI the freedesktop notification
/// spec's `image-path` hint expects (same convention as `mpris.rs`'s
/// `artUrl`, research.md R3/R4).
fn cover_uri(cover_path: &Path) -> String {
    format!("file://{}", cover_path.display())
}

/// Builds the notify-rust [`Notification`] for `track`, without sending
/// it. Pure and D-Bus-free -- this is what the unit test below exercises,
/// and what [`DesktopNotifier::notify`] sends. `replaces_id`, when set, is
/// the previous notification's id (research.md R4's "replace-id reuse").
fn build_notification(track: &TrackNotification, replaces_id: Option<u32>) -> Notification {
    let mut notification = Notification::new();
    notification
        .appname("aurlune")
        .summary(&track.title)
        .body(&track.body());

    if let Some(cover_path) = &track.cover_path {
        notification.image_path(&cover_uri(cover_path));
    }
    if let Some(id) = replaces_id {
        notification.id(id);
    }

    notification
}

/// Failure showing a desktop notification. Never fatal to playback --
/// callers log it and carry on (a missed notification bubble is not a
/// reason to stop the music).
#[derive(Debug, Error)]
pub enum NotifyError {
    #[error("failed to show desktop notification: {0}")]
    Show(#[source] notify_rust::error::Error),
}

/// Shows (or updates) the notification for a track change. Implementors
/// MUST return `Ok(())` when notifications are disabled rather than
/// erroring -- "disabled" is not a failure.
pub trait Notifier: Send {
    fn notify(&mut self, track: &TrackNotification) -> Result<(), NotifyError>;
}

/// Production sender: notify-rust over D-Bus. Honours the `notifications`
/// setting (data-model.md `settings.notifications`, default on --
/// `aurlune_core::catalogue::settings::get_notifications`) via
/// [`DesktopNotifier::set_enabled`]; the daemon reads that setting at
/// startup and whenever it changes and pushes the result here, since this
/// module has no catalogue access of its own.
pub struct DesktopNotifier {
    enabled: bool,
    last_id: Option<u32>,
}

impl DesktopNotifier {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            last_id: None,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }
}

impl Notifier for DesktopNotifier {
    /// Skips entirely (no D-Bus call at all) when disabled. Otherwise
    /// builds the notification, reusing the last shown id as
    /// `replaces_id` so this call updates that bubble in place, and
    /// remembers the id the desktop handed back for the next call.
    fn notify(&mut self, track: &TrackNotification) -> Result<(), NotifyError> {
        if !self.enabled {
            return Ok(());
        }

        let notification = build_notification(track, self.last_id);
        let handle = notification.show().map_err(NotifyError::Show)?;
        self.last_id = Some(handle.id());
        Ok(())
    }
}

/// Test double: records what it was asked to show instead of touching
/// D-Bus. Also what a `notifications = false` build could fall back to,
/// though [`DesktopNotifier`]'s own `enabled` gate is the real mechanism
/// in production.
#[derive(Debug, Default)]
pub struct NoopNotifier {
    pub sent: Vec<TrackNotification>,
}

impl Notifier for NoopNotifier {
    fn notify(&mut self, track: &TrackNotification) -> Result<(), NotifyError> {
        self.sent.push(track.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track() -> TrackNotification {
        TrackNotification::new(
            "Track title",
            "Artist One",
            Some("Album Name".to_string()),
            Some(PathBuf::from("/tmp/aurlune-cover.jpg")),
        )
    }

    /// T027 proof: the builder carries summary (title), body (artist and
    /// album) and the cover image path -- built without ever calling
    /// `.show()`, so this never touches D-Bus.
    #[test]
    fn builder_carries_summary_body_and_image_path() {
        let track = sample_track();

        let notification = build_notification(&track, None);

        assert_eq!(notification.summary, "Track title");
        assert_eq!(notification.body, "Artist One \u{2014} Album Name");
        assert!(
            notification.hints.iter().any(|hint| matches!(
                hint,
                notify_rust::Hint::ImagePath(path)
                    if path == "file:///tmp/aurlune-cover.jpg"
            )),
            "expected an ImagePath hint pointing at the cover file, got {:?}",
            notification.hints
        );
    }

    #[test]
    fn body_falls_back_to_artist_only_without_an_album() {
        let track = TrackNotification::new("Title", "Artist", None, None);

        let notification = build_notification(&track, None);

        assert_eq!(notification.body, "Artist");
        assert!(notification.hints.is_empty(), "no cover path, no hint");
    }

    #[test]
    fn body_falls_back_to_artist_only_with_an_empty_album() {
        let track = TrackNotification::new("Title", "Artist", Some(String::new()), None);

        let notification = build_notification(&track, None);

        assert_eq!(notification.body, "Artist");
    }

    /// `replaces_id` is accepted and does not change what tests can
    /// observe from outside `notify-rust` (the `id` field is private to
    /// that crate) -- this only proves it builds without panicking with a
    /// prior id in hand, the same shape `DesktopNotifier::notify` uses on
    /// its second call.
    #[test]
    fn build_notification_accepts_a_previous_replaces_id() {
        let track = sample_track();

        let notification = build_notification(&track, Some(42));

        assert_eq!(notification.summary, "Track title");
    }

    #[test]
    fn noop_notifier_records_without_touching_dbus() {
        let mut notifier = NoopNotifier::default();
        let track = sample_track();

        notifier.notify(&track).expect("noop notify never fails");

        assert_eq!(notifier.sent, vec![track]);
    }

    /// A disabled `DesktopNotifier` must return `Ok(())` without ever
    /// reaching `notification.show()` -- this is the only reason
    /// `DesktopNotifier::notify` is safe to call from `cargo test` at all
    /// (see the module doc: real desktop sessions are off limits here).
    #[test]
    fn disabled_desktop_notifier_is_a_dbus_free_no_op() {
        let mut notifier = DesktopNotifier::new(false);
        let track = sample_track();

        notifier
            .notify(&track)
            .expect("disabled notifier never fails");

        assert_eq!(notifier.last_id, None);
    }
}
