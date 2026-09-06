//! Russian-language classifier per FR-013 (Cyrillic, rus* genre family, lyrics_lang, override).

use sqlx::SqlitePool;

use crate::catalogue::tracks::{self, TrackRow, TracksError};
use crate::protocol::LangClass;

/// True if `s` contains at least one Cyrillic codepoint (U+0400..=U+04FF,
/// the Unicode Cyrillic block — covers Russian plus the historic/extended
/// letters Yandex metadata might contain).
fn has_cyrillic(s: &str) -> bool {
    s.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
}

/// True when `genre` belongs to Yandex's `rus*` family (`rusrap`, `ruspop`,
/// `rusrock`, `rusfolk`, `rusestrada`, `rusbards`, ... per research.md R10,
/// an open-ended list — matched by *prefix*, case-insensitively, not by
/// substring, so an unrelated genre that merely contains "rus" (e.g. a
/// hypothetical "belarusian") does not falsely classify as Russian.
fn is_rus_genre(genre: &str) -> bool {
    genre.to_lowercase().starts_with("rus")
}

/// FR-013 signals only: Cyrillic in title, any artist name or album, a
/// `rus*` genre, or `lyrics_lang == "ru"`. Any single signal is sufficient.
/// Does not consult a manual override — combine with a track's own
/// `lang_override` (see [`TrackRow::effective_lang`]) for the final,
/// override-aware class.
pub fn classify(
    title: &str,
    artists: &[String],
    album: Option<&str>,
    genre: Option<&str>,
    lyrics_lang: Option<&str>,
) -> LangClass {
    if has_cyrillic(title) {
        return LangClass::Ru;
    }
    if artists.iter().any(|artist| has_cyrillic(artist)) {
        return LangClass::Ru;
    }
    if album.is_some_and(has_cyrillic) {
        return LangClass::Ru;
    }
    if genre.is_some_and(is_rus_genre) {
        return LangClass::Ru;
    }
    if lyrics_lang.is_some_and(|lang| lang.eq_ignore_ascii_case("ru")) {
        return LangClass::Ru;
    }
    LangClass::Other
}

/// [`classify`] applied to one catalogue row's own fields.
fn classify_track(track: &TrackRow) -> LangClass {
    classify(
        &track.title,
        &track.artists,
        track.album.as_deref(),
        track.genre.as_deref(),
        track.lyrics_lang.as_deref(),
    )
}

/// Re-runs FR-013 classification over every catalogued track, writing the
/// result to `lang_class` for rows whose automatic class actually changed.
/// `lang_override` is never touched here: it wins over `lang_class`
/// regardless (`TrackRow::effective_lang`'s `COALESCE`), so recomputing the
/// automatic signal cannot undo a manual override. Returns the number of
/// rows whose `lang_class` changed (control-protocol.md `lang.recompute` ->
/// `{changed}`).
pub async fn recompute_all(pool: &SqlitePool) -> Result<u64, TracksError> {
    let rows = tracks::all(pool).await?;
    let mut changed = 0u64;
    for row in rows {
        let computed = classify_track(&row);
        if computed != row.lang_class {
            tracks::set_lang_class(pool, row.id, computed).await?;
            changed += 1;
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One row of the FR-013 classifier table: raw signals plus an optional
    /// manual override, and the expected *effective* class — i.e. what a
    /// client would see after override precedence
    /// (`override.unwrap_or(classify(..))`, mirroring
    /// `TrackRow::effective_lang`'s `COALESCE`).
    struct Case {
        name: &'static str,
        title: &'static str,
        artists: &'static [&'static str],
        album: Option<&'static str>,
        genre: Option<&'static str>,
        lyrics_lang: Option<&'static str>,
        r#override: Option<LangClass>,
        expected: LangClass,
    }

    #[test]
    fn classify_and_override_precedence_table() {
        let cases = [
            Case {
                name: "all-Latin, no extra signals",
                title: "Adeleine",
                artists: &["Champs"],
                album: Some("Ride The Morning Glass"),
                genre: Some("alternative"),
                lyrics_lang: None,
                r#override: None,
                expected: LangClass::Other,
            },
            Case {
                name: "Cyrillic title",
                title: "драма",
                artists: &["UNIK"],
                album: Some("Drama"),
                genre: Some("rap"),
                lyrics_lang: None,
                r#override: None,
                expected: LangClass::Ru,
            },
            Case {
                name: "Latin title, Cyrillic artist",
                title: "MI LOVE",
                artists: &["Эндшпиль", "TumaniYO"],
                album: Some("CHAMPION SOUND"),
                genre: Some("rap"),
                lyrics_lang: None,
                r#override: None,
                expected: LangClass::Ru,
            },
            Case {
                name: "Cyrillic in second artist only",
                title: "Track",
                artists: &["Artist One", "Артист"],
                album: Some("Album"),
                genre: Some("pop"),
                lyrics_lang: None,
                r#override: None,
                expected: LangClass::Ru,
            },
            Case {
                name: "Cyrillic album only",
                title: "Track",
                artists: &["Artist"],
                album: Some("Альбом"),
                genre: Some("pop"),
                lyrics_lang: None,
                r#override: None,
                expected: LangClass::Ru,
            },
            Case {
                name: "rusrap genre with Latin title",
                title: "Track",
                artists: &["Artist"],
                album: Some("Album"),
                genre: Some("rusrap"),
                lyrics_lang: None,
                r#override: None,
                expected: LangClass::Ru,
            },
            Case {
                name: "genre family match is case-insensitive",
                title: "Track",
                artists: &["Artist"],
                album: Some("Album"),
                genre: Some("RUSFOLK"),
                lyrics_lang: None,
                r#override: None,
                expected: LangClass::Ru,
            },
            Case {
                name: "genre containing \"rus\" as a substring, not a prefix, must not match",
                title: "Track",
                artists: &["Artist"],
                album: Some("Album"),
                genre: Some("belarusian"),
                lyrics_lang: None,
                r#override: None,
                expected: LangClass::Other,
            },
            Case {
                name: "plain non-rus genre",
                title: "Track",
                artists: &["Artist"],
                album: Some("Album"),
                genre: Some("rap"),
                lyrics_lang: None,
                r#override: None,
                expected: LangClass::Other,
            },
            Case {
                name: "lyrics_lang == ru",
                title: "Track",
                artists: &["Artist"],
                album: Some("Album"),
                genre: None,
                lyrics_lang: Some("ru"),
                r#override: None,
                expected: LangClass::Ru,
            },
            Case {
                name: "lyrics_lang other than ru, all else Latin",
                title: "Track",
                artists: &["Artist"],
                album: Some("Album"),
                genre: None,
                lyrics_lang: Some("en"),
                r#override: None,
                expected: LangClass::Other,
            },
            Case {
                name: "manual override to other wins over a Cyrillic title",
                title: "драма",
                artists: &["UNIK"],
                album: Some("Drama"),
                genre: Some("rap"),
                lyrics_lang: None,
                r#override: Some(LangClass::Other),
                expected: LangClass::Other,
            },
        ];

        for case in cases {
            let artists: Vec<String> = case.artists.iter().map(|a| a.to_string()).collect();
            let class = classify(
                case.title,
                &artists,
                case.album,
                case.genre,
                case.lyrics_lang,
            );
            let effective = case.r#override.unwrap_or(class);
            assert_eq!(
                effective, case.expected,
                "case {:?}: classify()={:?}, override={:?}, expected={:?}",
                case.name, class, case.r#override, case.expected
            );
        }
    }
}
