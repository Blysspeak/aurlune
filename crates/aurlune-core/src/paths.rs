//! Filesystem path sanitiser and layout: Artist/Album/NN Title.ext.
//!
//! Pure and I/O-free: [`layout`] only ever looks at the fields on
//! [`LayoutTrack`], never the filesystem. FR-002 (spec.md) also requires
//! "never overwriting an existing different track"; detecting that a path
//! is already taken by a different track id is the caller's job (the
//! not-yet-implemented `sync/downloader.rs`, T018), since only the caller
//! knows what is already on disk. Once it detects that collision it should
//! re-derive the path with [`layout_disambiguated`], which appends the
//! track id (`" (id)"`) to the filename stem so the two paths can never
//! collide again (ids are unique).

use std::path::PathBuf;

/// Fallback folder name (data-model.md `tracks.album` is nullable; FR-002).
const FALLBACK_ALBUM: &str = "Без альбома";

/// Max bytes for one path component (folder or file name), per T012.
const MAX_COMPONENT_BYTES: usize = 200;

/// Just the fields [`layout`] needs, borrowed from whatever richer track
/// type the caller has (`catalogue::tracks::TrackRow` or a Yandex DTO) so
/// this module stays decoupled from both.
#[derive(Debug, Clone, Copy)]
pub struct LayoutTrack<'a> {
    /// Yandex track id; the only thing guaranteed unique across tracks.
    pub id: i64,
    pub artist: &'a str,
    /// `None` (or empty after sanitising) becomes [`FALLBACK_ALBUM`].
    pub album: Option<&'a str>,
    /// Position within the album; `None` renders as `00`.
    pub track_number: Option<u32>,
    pub title: &'a str,
    /// File extension without the leading dot (`"m4a"`, `"mp3"`).
    pub ext: &'a str,
}

/// Canonical relative path for `track`: `Artist/Album/NN Title.ext`.
///
/// Deterministic: the same `track` always yields the same path. Does not
/// know about, or avoid collisions with, any other track — see the module
/// doc and [`layout_disambiguated`].
pub fn layout(track: &LayoutTrack<'_>) -> PathBuf {
    build_path(track, None)
}

/// Same layout as [`layout`], but with `track.id` appended to the filename
/// stem as `" (id)"` so it never collides with the plain [`layout`] path
/// (or any other track's, since ids are unique). Call this once the caller
/// has detected that [`layout`]'s path is already occupied by a different
/// track.
pub fn layout_disambiguated(track: &LayoutTrack<'_>) -> PathBuf {
    build_path(track, Some(track.id))
}

fn build_path(track: &LayoutTrack<'_>, id_suffix: Option<i64>) -> PathBuf {
    let artist = sanitise_folder(track.artist, track.id);
    let album = track
        .album
        .map(sanitise_component)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| FALLBACK_ALBUM.to_string());
    let album = cap_bytes(&album, MAX_COMPONENT_BYTES);
    let filename = build_filename(track.track_number, track.title, track.ext, id_suffix);

    PathBuf::from(artist).join(album).join(filename)
}

/// Sanitises a folder-name field (artist) and falls back to the track id
/// on the pathological case where sanitising strips it down to nothing
/// (e.g. an artist name made entirely of dots), so a path component is
/// never empty.
fn sanitise_folder(raw: &str, id: i64) -> String {
    let sanitised = sanitise_component(raw);
    let non_empty = if sanitised.is_empty() {
        id.to_string()
    } else {
        sanitised
    };
    cap_bytes(&non_empty, MAX_COMPONENT_BYTES)
}

/// Replaces `/`, `:` and control characters with `_`, then trims leading
/// and trailing dots and spaces (hidden-file / trailing-dot avoidance).
fn sanitise_component(raw: &str) -> String {
    let replaced: String = raw
        .chars()
        .map(|c| {
            if c == '/' || c == ':' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    replaced
        .trim_matches(|c: char| c == '.' || c == ' ')
        .to_string()
}

/// Builds the `NN Title.ext` (optionally `NN Title (id).ext`) filename,
/// reserving room for the `NN `, ` (id)` and `.ext` parts up front so the
/// 200-byte cap always lands on the title, never truncating the id suffix
/// or extension away.
fn build_filename(
    track_number: Option<u32>,
    title: &str,
    ext: &str,
    id_suffix: Option<i64>,
) -> String {
    let prefix = format!("{:02} ", track_number.unwrap_or(0));
    let suffix = id_suffix.map(|id| format!(" ({id})")).unwrap_or_default();
    let ext_part = format!(".{ext}");

    let reserved = prefix.len() + suffix.len() + ext_part.len();
    let title_budget = MAX_COMPONENT_BYTES.saturating_sub(reserved);

    let sanitised_title = sanitise_component(title);
    let capped_title = cap_bytes(&sanitised_title, title_budget);
    // Capping can re-expose a boundary dot/space (e.g. cutting "Foo. Bar"
    // right after the dot); trim once more so the visible title stays clean.
    let capped_title = capped_title.trim_matches(|c: char| c == '.' || c == ' ');

    format!("{prefix}{capped_title}{suffix}{ext_part}")
}

/// Truncates `s` to at most `max_bytes` bytes, cutting on a char boundary
/// (never splitting a multi-byte UTF-8 char, which matters here since
/// titles/artists/albums are routinely Cyrillic — 2 bytes per char).
fn cap_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track<'a>(
        id: i64,
        artist: &'a str,
        album: Option<&'a str>,
        track_number: Option<u32>,
        title: &'a str,
        ext: &'a str,
    ) -> LayoutTrack<'a> {
        LayoutTrack {
            id,
            artist,
            album,
            track_number,
            title,
            ext,
        }
    }

    #[test]
    fn basic_layout_matches_artist_album_nn_title() {
        let t = track(
            1,
            "Ленинград",
            Some("Пуля"),
            Some(3),
            "В Питере — пить",
            "m4a",
        );
        let path = layout(&t);
        assert_eq!(
            path,
            PathBuf::from("Ленинград")
                .join("Пуля")
                .join("03 В Питере — пить.m4a")
        );
    }

    #[test]
    fn title_with_slash_is_sanitised_and_stays_one_component() {
        let t = track(
            2,
            "AC/DC",
            Some("Back In Black"),
            Some(1),
            "Rock/Roll Ain't Noise",
            "mp3",
        );
        let path = layout(&t);
        let components: Vec<_> = path.components().collect();
        // Exactly 3 components: the '/' inside artist/title must not have
        // split them into extra path segments.
        assert_eq!(components.len(), 3);
        assert_eq!(
            path,
            PathBuf::from("AC_DC")
                .join("Back In Black")
                .join("01 Rock_Roll Ain't Noise.mp3")
        );
    }

    #[test]
    fn colon_and_control_chars_are_sanitised() {
        let t = track(
            3,
            "DJ: Snake",
            Some("Album\u{0007}Name"),
            Some(2),
            "Track\tTitle",
            "m4a",
        );
        let path = layout(&t);
        assert_eq!(
            path,
            PathBuf::from("DJ_ Snake")
                .join("Album_Name")
                .join("02 Track_Title.m4a")
        );
    }

    #[test]
    fn leading_and_trailing_dots_and_spaces_are_trimmed() {
        let t = track(
            4,
            "  . Artist . ",
            Some(" ..Album.. "),
            Some(1),
            " Title. ",
            "m4a",
        );
        let path = layout(&t);
        assert_eq!(
            path,
            PathBuf::from("Artist").join("Album").join("01 Title.m4a")
        );
    }

    #[test]
    fn missing_album_falls_back_to_bez_albuma() {
        let t = track(5, "Некий Артист", None, Some(1), "Сингл", "m4a");
        let path = layout(&t);
        assert_eq!(
            path,
            PathBuf::from("Некий Артист")
                .join(FALLBACK_ALBUM)
                .join("01 Сингл.m4a")
        );
    }

    #[test]
    fn empty_album_after_sanitising_also_falls_back() {
        // Album is only dots and spaces: sanitises down to empty.
        let t = track(6, "Артист", Some(" . . "), Some(1), "Трек", "m4a");
        let path = layout(&t);
        assert_eq!(
            path.components().nth(1).unwrap().as_os_str(),
            FALLBACK_ALBUM
        );
    }

    #[test]
    fn missing_track_number_renders_as_00() {
        let t = track(7, "Артист", Some("Альбом"), None, "Трек", "m4a");
        let path = layout(&t);
        assert_eq!(
            path,
            PathBuf::from("Артист").join("Альбом").join("00 Трек.m4a")
        );
    }

    #[test]
    fn two_identical_titles_different_ids_collide_under_plain_layout() {
        // Same artist/album/track_number/title, only the id differs: this
        // is exactly the case a real collection can hit (e.g. a
        // re-released single with identical tags). Plain `layout` can't
        // see the other track, so both resolve to the same path...
        let a = track(10, "Артист", Some("Альбом"), Some(1), "Интро", "m4a");
        let b = track(11, "Артист", Some("Альбом"), Some(1), "Интро", "m4a");
        assert_eq!(layout(&a), layout(&b));

        // ...which is exactly when the caller must switch to
        // `layout_disambiguated` for the second one it places.
        let disambiguated_a = layout_disambiguated(&a);
        let disambiguated_b = layout_disambiguated(&b);
        assert_ne!(disambiguated_a, disambiguated_b);
        assert_ne!(layout(&a), disambiguated_b);
        assert_eq!(
            disambiguated_b.file_name().unwrap().to_str().unwrap(),
            "01 Интро (11).m4a"
        );
        assert_eq!(
            disambiguated_a.file_name().unwrap().to_str().unwrap(),
            "01 Интро (10).m4a"
        );
    }

    #[test]
    fn component_is_capped_at_200_bytes_on_a_char_boundary() {
        // Cyrillic is 2 bytes/char in UTF-8, so 150 chars = 300 bytes,
        // forcing a cut that must not land mid-character.
        let long_title: String = std::iter::repeat_n('А', 150).collect();
        let t = track(20, "Артист", Some("Альбом"), Some(9), &long_title, "m4a");
        let path = layout(&t);
        let filename = path.file_name().unwrap().to_str().unwrap();

        assert!(filename.is_char_boundary(filename.len()));
        assert!(String::from_utf8(filename.as_bytes().to_vec()).is_ok());
        assert!(filename.len() <= MAX_COMPONENT_BYTES);
        assert!(filename.starts_with("09 "));
        assert!(filename.ends_with(".m4a"));
    }

    #[test]
    fn long_title_still_leaves_room_for_disambiguation_suffix() {
        let long_title: String = std::iter::repeat_n('А', 150).collect();
        let t = track(21, "Артист", Some("Альбом"), Some(9), &long_title, "m4a");
        let path = layout_disambiguated(&t);
        let filename = path.file_name().unwrap().to_str().unwrap();

        assert!(filename.len() <= MAX_COMPONENT_BYTES);
        assert!(filename.ends_with(" (21).m4a"));
    }
}
