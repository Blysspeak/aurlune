//! Proof for T014's `models.rs`: every fixture under `tests/fixtures/`
//! (except `download_info.xml`, which is not JSON and belongs to T016's
//! `download.rs`) deserialises into the matching serde struct, with the
//! specific fields research.md R1 and data-model.md name actually
//! populated.

use aurlune_core::yandex::models::{
    AccountStatusResponse, DownloadInfoResponse, LikesResponse, SearchResponse, TracksBatchResponse,
};

const ACCOUNT_STATUS: &str = include_str!("fixtures/account_status.json");
const LIKES_TRACKS: &str = include_str!("fixtures/likes_tracks.json");
const TRACKS_BATCH: &str = include_str!("fixtures/tracks_batch.json");
const SEARCH: &str = include_str!("fixtures/search.json");
const DOWNLOAD_INFO: &str = include_str!("fixtures/download_info.json");

#[test]
fn account_status_exposes_uid() {
    let parsed: AccountStatusResponse =
        serde_json::from_str(ACCOUNT_STATUS).expect("deserialise account_status.json");
    assert_eq!(parsed.result.account.uid, 123_456_789);
    assert_eq!(parsed.result.account.region_code.as_deref(), Some("ru"));
    assert_eq!(parsed.result.account.service_available, Some(true));
}

#[test]
fn likes_tracks_lists_the_three_fixture_ids_with_string_ids_parsed_as_i64() {
    let parsed: LikesResponse =
        serde_json::from_str(LIKES_TRACKS).expect("deserialise likes_tracks.json");
    assert_eq!(parsed.result.library.uid, 123_456_789);
    let tracks = parsed.result.library.tracks;
    assert_eq!(tracks.len(), 3);

    assert_eq!(tracks[0].id, 108_088_677);
    assert_eq!(tracks[0].album_id, 25_628_771);
    assert!(tracks[0].timestamp.is_some());

    assert_eq!(tracks[1].id, 153_992_687);
    assert_eq!(tracks[1].album_id, 43_211_395);

    assert_eq!(tracks[2].id, 147_905_229);
    assert_eq!(tracks[2].album_id, 40_526_405);
}

#[test]
fn tracks_batch_deserialises_all_three_full_tracks_with_album_genre_year_and_lyrics() {
    let parsed: TracksBatchResponse =
        serde_json::from_str(TRACKS_BATCH).expect("deserialise tracks_batch.json");
    let tracks = parsed.result;
    assert_eq!(tracks.len(), 3);

    // "Adeleine": Latin title/artist, album genre "alternative", explicit
    // via the album's contentWarning, lyricsAvailable false but
    // lyricsInfo present with both sync/text flags true.
    let adeleine = &tracks[0];
    assert_eq!(adeleine.id, 108_088_677);
    assert_eq!(adeleine.title, "Adeleine");
    assert_eq!(adeleine.artists.len(), 1);
    assert_eq!(adeleine.artists[0].name, "Champs");
    assert_eq!(adeleine.duration_ms, Some(269_000));
    assert!(
        adeleine
            .cover_uri
            .as_deref()
            .unwrap()
            .contains("avatars.yandex.net")
    );
    assert_eq!(adeleine.lyrics_available, Some(false));
    let lyrics_info = adeleine.lyrics_info.as_ref().expect("lyricsInfo present");
    assert_eq!(lyrics_info.has_available_sync_lyrics, Some(true));
    assert_eq!(lyrics_info.has_available_text_lyrics, Some(true));

    assert_eq!(adeleine.albums.len(), 1);
    let album = &adeleine.albums[0];
    assert_eq!(album.id, 25_628_771);
    assert_eq!(album.title.as_deref(), Some("Ride The Morning Glass"));
    assert_eq!(album.genre.as_deref(), Some("alternative"));
    assert_eq!(album.year, Some(2023));
    assert_eq!(album.content_warning.as_deref(), Some("explicit"));

    // "MI LOVE": two artists, one Cyrillic, rus* genre family.
    let mi_love = &tracks[1];
    assert_eq!(mi_love.id, 153_992_687);
    assert_eq!(mi_love.title, "MI LOVE");
    assert_eq!(mi_love.artists.len(), 2);
    assert_eq!(mi_love.artists[0].name, "Эндшпиль");
    assert_eq!(mi_love.artists[1].name, "TumaniYO");
    assert_eq!(mi_love.albums[0].genre.as_deref(), Some("rusrap"));
    assert_eq!(mi_love.albums[0].year, Some(2026));

    // "драма": Cyrillic title, non-rus* genre, no contentWarning anywhere
    // (fixtures/README.md: "no contentWarning field on this album").
    let drama = &tracks[2];
    assert_eq!(drama.id, 147_905_229);
    assert_eq!(drama.title, "драма");
    assert_eq!(drama.albums[0].genre.as_deref(), Some("rap"));
    assert_eq!(drama.albums[0].content_warning, None);
    assert_eq!(drama.content_warning, None);
}

#[test]
fn search_deserialises_a_track_with_a_bare_numeric_id_and_top_level_content_warning() {
    let parsed: SearchResponse = serde_json::from_str(SEARCH).expect("deserialise search.json");
    let result = parsed.result;
    assert_eq!(result.result_type.as_deref(), Some("track"));
    assert_eq!(result.text.as_deref(), Some("noize mc"));

    let tracks = result.tracks.expect("search.tracks present");
    assert_eq!(tracks.total, Some(970));
    assert_eq!(tracks.results.len(), 1);

    let track = &tracks.results[0];
    // search.json's "id" is a bare JSON number (unlike the quoted string in
    // tracks_batch.json/likes_tracks.json) -- flexible_i64 must accept both.
    assert_eq!(track.id, 40_053_650);
    assert_eq!(track.title, "Выдыхай");
    assert_eq!(track.artists[0].name, "Noize MC");
    // search.json puts contentWarning directly on the track, in addition
    // to the album-level one.
    assert_eq!(track.content_warning.as_deref(), Some("explicit"));
    assert_eq!(track.albums[0].content_warning.as_deref(), Some("explicit"));
    assert_eq!(track.albums[0].genre.as_deref(), Some("rusrap"));
    assert_eq!(track.albums[0].year, Some(2008));
}

#[test]
fn download_info_deserialises_all_four_codec_bitrate_entries() {
    let parsed: DownloadInfoResponse =
        serde_json::from_str(DOWNLOAD_INFO).expect("deserialise download_info.json");
    let entries = parsed.result;
    assert_eq!(entries.len(), 4);

    assert_eq!(entries[0].codec, "aac");
    assert_eq!(entries[0].bitrate_in_kbps, 192);
    assert!(entries[0].download_info_url.starts_with("https://"));

    assert_eq!(entries[1].codec, "aac");
    assert_eq!(entries[1].bitrate_in_kbps, 128);

    assert_eq!(entries[2].codec, "mp3");
    assert_eq!(entries[2].bitrate_in_kbps, 320);

    assert_eq!(entries[3].codec, "mp3");
    assert_eq!(entries[3].bitrate_in_kbps, 192);
}
