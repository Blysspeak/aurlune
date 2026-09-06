//! Proof for T026: `aurluned::mpris::metadata_for_track` builds the MPRIS
//! `Metadata` map contracts/control-protocol.md's `track` object promises
//! (trackid, length, artUrl, title, artist, album) straight from a fixture
//! `aurlune_core::protocol::Track` -- no `mpris_server::Server`, no session
//! bus, no `dbus-daemon`. Registering the real service and inspecting it
//! with `busctl --user introspect org.mpris.MediaPlayer2.aurlune
//! /org/mpris/MediaPlayer2` is the owner's manual check, not this test's.

use aurlune_core::protocol::{LangClass, Track, TrackSource};
use aurluned::mpris::metadata_for_track;
use mpris_server::{Time, TrackId};

fn fixture_track() -> Track {
    Track {
        id: 42,
        album_id: 7,
        title: "Skazka".to_string(),
        artists: vec!["Zemfira".to_string()],
        album: Some("Zemfira".to_string()),
        genre: Some("rock".to_string()),
        year: Some(1999),
        duration_ms: 215_000,
        explicit: false,
        has_lyrics: true,
        lang: LangClass::Ru,
        liked: true,
        source: TrackSource::Sync,
        file_present: true,
        cover_path: Some("/home/owner/.cache/aurlune/covers/42.jpg".to_string()),
    }
}

#[test]
fn builds_trackid_length_title_artist_album_and_art_url() {
    let track = fixture_track();

    let metadata = metadata_for_track(&track);

    assert_eq!(
        metadata.trackid(),
        Some(TrackId::try_from("/org/aurlune/track/42").expect("valid object path")),
        "mpris:trackid must be /org/aurlune/track/<yandex_id> (research.md R3)"
    );
    assert_eq!(
        metadata.length(),
        Some(Time::from_millis(215_000)),
        "mpris:length must come from duration_ms"
    );
    assert_eq!(metadata.title(), Some("Skazka"));
    assert_eq!(metadata.artist(), Some(vec!["Zemfira".to_string()]));
    assert_eq!(metadata.album(), Some("Zemfira"));
    assert_eq!(
        metadata.art_url(),
        Some("file:///home/owner/.cache/aurlune/covers/42.jpg".to_string()),
        "mpris:artUrl must be a file:// URL to the cached cover"
    );
}

#[test]
fn omits_album_and_art_url_when_the_track_has_neither() {
    let mut track = fixture_track();
    track.album = None;
    track.cover_path = None;

    let metadata = metadata_for_track(&track);

    assert_eq!(metadata.album(), None);
    assert_eq!(metadata.art_url(), None);
    // Required fields still present even without the optional ones.
    assert_eq!(metadata.title(), Some("Skazka"));
    assert_eq!(metadata.artist(), Some(vec!["Zemfira".to_string()]));
}

#[test]
fn multiple_artists_all_carry_through() {
    let mut track = fixture_track();
    track.artists = vec!["Zemfira".to_string(), "Guest".to_string()];

    let metadata = metadata_for_track(&track);

    assert_eq!(
        metadata.artist(),
        Some(vec!["Zemfira".to_string(), "Guest".to_string()])
    );
}
