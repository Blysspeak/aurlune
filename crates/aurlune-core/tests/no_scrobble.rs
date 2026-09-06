//! Proof for T037 (FR-026: "System MUST NOT send any listening event to
//! Yandex; the only outbound writes are likes the user or Claude explicitly
//! requested"): greps every source file under `src/yandex/` for the two
//! substrings that would mean this codebase has grown a scrobble call --
//! Yandex Music's real telemetry endpoints, `play-audio` (the classic
//! desktop-client "now playing"/"finished" report) and `/plays` (the
//! stats-writing counterpart) -- and fails the moment either shows up in
//! any of the six files that make up the `yandex` module (`mod.rs`,
//! `client.rs`, `download.rs`, `likes.rs`, `models.rs`, `search.rs`; see
//! that module's own `//!` doc for the list). `journal_sources.rs`
//! (`aurlune-daemon`) is this test's companion: that one proves every
//! `play_events.source` string is recorded *locally*; this one proves
//! nothing about *playback* ever reaches Yandex over the wire in the
//! first place -- `likes.rs`'s `like`/`unlike`/`retry_pending` are the
//! only writes this module is allowed to make, and none of them touch
//! either endpoint.
//!
//! `include_str!` reads these files at compile time (paths are relative
//! to this test file, so `../src/yandex/<name>.rs`), so the check runs
//! with no filesystem access at test time and no network at all --
//! consistent with this being a plain `#[test]`, not `#[tokio::test]`.

const MOD_RS: &str = include_str!("../src/yandex/mod.rs");
const CLIENT_RS: &str = include_str!("../src/yandex/client.rs");
const DOWNLOAD_RS: &str = include_str!("../src/yandex/download.rs");
const LIKES_RS: &str = include_str!("../src/yandex/likes.rs");
const MODELS_RS: &str = include_str!("../src/yandex/models.rs");
const SEARCH_RS: &str = include_str!("../src/yandex/search.rs");

/// Every `yandex` submodule source, paired with the name used in a
/// failing assertion message.
const YANDEX_SOURCES: &[(&str, &str)] = &[
    ("mod.rs", MOD_RS),
    ("client.rs", CLIENT_RS),
    ("download.rs", DOWNLOAD_RS),
    ("likes.rs", LIKES_RS),
    ("models.rs", MODELS_RS),
    ("search.rs", SEARCH_RS),
];

/// Substrings that would mean some method builds a request against a
/// Yandex playback-telemetry endpoint. Checked case-insensitively so
/// neither a literal `"/play-audio"` nor a differently-cased rewrite (nor
/// the underscore spelling some Yandex API docs use) slips through.
const FORBIDDEN_NEEDLES: &[&str] = &["play-audio", "play_audio", "/plays"];

#[test]
fn yandex_module_never_mentions_a_scrobble_endpoint() {
    for (file_name, source) in YANDEX_SOURCES {
        let lowercase = source.to_lowercase();
        for needle in FORBIDDEN_NEEDLES {
            assert!(
                !lowercase.contains(needle),
                "src/yandex/{file_name} mentions {needle:?} -- FR-026 forbids any call to a \
                 Yandex playback-telemetry endpoint; only likes.rs's explicit like/unlike \
                 writes are allowed to reach Yandex"
            );
        }
    }
}

/// The check above is only proof if it can actually fail. Runs the same
/// scan over a literal string carrying one of the forbidden needles (as a
/// path, the shape a real offending call would take) to confirm the
/// assertion in [`yandex_module_never_mentions_a_scrobble_endpoint`] would
/// have caught it.
#[test]
fn the_needle_scan_itself_catches_a_planted_scrobble_call() {
    let planted = r#"client.get_json("/play-audio", &[]).await"#;
    let lowercase = planted.to_lowercase();
    assert!(
        FORBIDDEN_NEEDLES
            .iter()
            .any(|needle| lowercase.contains(needle)),
        "the needle scan must flag a planted play-audio call, or the real test above is not \
         actually exercising anything"
    );
}
