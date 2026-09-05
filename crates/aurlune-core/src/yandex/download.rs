//! download-info XML parsing and md5-signed direct download URL derivation.
//!
//! Per research.md: `GET {downloadInfoUrl}` (the entry [`pick_quality`]
//! chooses) returns a small `<download-info>` XML document with the fields
//! needed to build the actual file URL: `sign = md5(SIGN_SECRET + path[1..]
//! + s)`, then `https://{host}/get-mp3/{sign}/{ts}{path}`.
//!
//! `models.rs` (T014) is still an empty stub at the time this module was
//! written, so [`DownloadInfo`] is defined locally here rather than reused
//! from there, per this task's instruction; T014 should either re-export
//! this type or fold its fields into a richer DTO, not duplicate the ladder
//! logic in [`pick_quality`].

use md5::{Digest, Md5};
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use thiserror::Error;

/// md5 signing secret used by Yandex Music's `get-mp3` URLs (research.md).
const SIGN_SECRET: &str = "XGRlBW9FXlekgbPrRHuSiA";

/// Failure parsing a `download-info` XML document.
#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("download-info XML parse error: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error("download-info XML missing required <{0}> field")]
    MissingField(&'static str),
}

/// One entry from `GET /tracks/{id}:{albumId}/download-info`'s `result[]`.
///
/// Only the fields [`pick_quality`] needs; `gain`/`preview`/`direct` from
/// the real response are irrelevant to the quality ladder and are left for
/// whichever module owns the full deserialisation (T014 `models.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadInfo {
    /// `"aac"` or `"mp3"` (other values fall through to the "best
    /// available" tier of [`pick_quality`]).
    pub codec: String,
    pub bitrate_in_kbps: u32,
    /// URL to `GET` next; its response is the XML [`DownloadTicket::from_xml`] parses.
    pub download_info_url: String,
}

/// Target audio quality for [`pick_quality`]. Only `Aac192` exists today —
/// data-model.md's `settings.quality` is fixed at `aac192`; add variants
/// here only once a second setting value ships (no speculative ladder for
/// a quality nothing can select yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Aac192,
}

/// Picks the best [`DownloadInfo`] for `quality` out of `infos`, per
/// research.md's ladder: exact aac 192 kbps, else the highest aac at or
/// below 192, else exact mp3 192 kbps, else the highest bitrate available
/// of any codec. Returns `None` only when `infos` is empty.
pub fn pick_quality(infos: &[DownloadInfo], quality: Quality) -> Option<&DownloadInfo> {
    match quality {
        Quality::Aac192 => pick_aac192(infos),
    }
}

fn pick_aac192(infos: &[DownloadInfo]) -> Option<&DownloadInfo> {
    if let Some(exact) = infos
        .iter()
        .find(|info| info.codec == "aac" && info.bitrate_in_kbps == 192)
    {
        return Some(exact);
    }
    if let Some(best_aac) = infos
        .iter()
        .filter(|info| info.codec == "aac" && info.bitrate_in_kbps <= 192)
        .max_by_key(|info| info.bitrate_in_kbps)
    {
        return Some(best_aac);
    }
    if let Some(mp3_192) = infos
        .iter()
        .find(|info| info.codec == "mp3" && info.bitrate_in_kbps == 192)
    {
        return Some(mp3_192);
    }
    infos.iter().max_by_key(|info| info.bitrate_in_kbps)
}

/// The four fields parsed out of a `download-info` XML document, enough to
/// derive the direct file URL via [`DownloadTicket::direct_url`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadTicket {
    pub host: String,
    pub path: String,
    pub ts: String,
    pub s: String,
}

/// Which `download-info` child element a `Text` event belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Host,
    Path,
    Ts,
    S,
}

impl DownloadTicket {
    /// Parses a `<download-info><host>...</host><path>...</path><ts>...</ts>
    /// <region>...</region><s>...</s></download-info>` document. `region`
    /// (and any other unrecognised element) is ignored.
    pub fn from_xml(xml: &str) -> Result<Self, DownloadError> {
        let mut reader = Reader::from_str(xml);

        let mut host: Option<String> = None;
        let mut path: Option<String> = None;
        let mut ts: Option<String> = None;
        let mut s: Option<String> = None;
        let mut current: Option<Field> = None;

        loop {
            match reader.read_event()? {
                Event::Start(start) => {
                    current = match start.name().as_ref() {
                        b"host" => Some(Field::Host),
                        b"path" => Some(Field::Path),
                        b"ts" => Some(Field::Ts),
                        b"s" => Some(Field::S),
                        _ => None,
                    };
                }
                Event::Text(text) => {
                    if let Some(field) = current {
                        let value = text.unescape()?.into_owned();
                        match field {
                            Field::Host => host = Some(value),
                            Field::Path => path = Some(value),
                            Field::Ts => ts = Some(value),
                            Field::S => s = Some(value),
                        }
                    }
                }
                Event::End(_) => current = None,
                Event::Eof => break,
                _ => {}
            }
        }

        Ok(DownloadTicket {
            host: host.ok_or(DownloadError::MissingField("host"))?,
            path: path.ok_or(DownloadError::MissingField("path"))?,
            ts: ts.ok_or(DownloadError::MissingField("ts"))?,
            s: s.ok_or(DownloadError::MissingField("s"))?,
        })
    }

    /// `https://{host}/get-mp3/{sign}/{ts}{path}` — `path` already carries
    /// its leading `/`, `sign` is [`Self::sign`].
    pub fn direct_url(&self) -> String {
        self.direct_url_with_scheme("https")
    }

    /// Same as [`Self::direct_url`] but with a caller-chosen scheme instead
    /// of the hardcoded `"https"`. Added for `sync/runner.rs` (T019) for the
    /// identical reason `sync::downloader::Downloader::with_cover_scheme`
    /// exists: a wiremock-based proof has no TLS listener to satisfy a real
    /// `https://` URL, so a caller resolving a ticket in a test needs to
    /// point the derived URL at a plain-HTTP mock server instead.
    pub fn direct_url_with_scheme(&self, scheme: &str) -> String {
        format!(
            "{scheme}://{}/get-mp3/{}/{}{}",
            self.host,
            self.sign(),
            self.ts,
            self.path
        )
    }

    /// `md5(SIGN_SECRET + path-without-its-leading-slash + s)`, hex-encoded.
    fn sign(&self) -> String {
        let path_without_leading_slash = self.path.strip_prefix('/').unwrap_or(&self.path);
        let mut hasher = Md5::new();
        hasher.update(SIGN_SECRET.as_bytes());
        hasher.update(path_without_leading_slash.as_bytes());
        hasher.update(self.s.as_bytes());
        hex(&hasher.finalize())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_XML: &str = include_str!("../../tests/fixtures/download_info.xml");

    fn info(codec: &str, bitrate_in_kbps: u32) -> DownloadInfo {
        DownloadInfo {
            codec: codec.to_string(),
            bitrate_in_kbps,
            download_info_url: format!("https://example.invalid/{codec}{bitrate_in_kbps}"),
        }
    }

    #[test]
    fn parses_fixture_fields() {
        let ticket = DownloadTicket::from_xml(FIXTURE_XML).expect("fixture parses");

        assert_eq!(ticket.host, "s223vla.storage.yandex.net");
        assert_eq!(
            ticket.path,
            "/rmusic/U2FsdGVkX1_ELqhO8VbQbU58MhFMwK3zo0OkgeigmkUQ9FtPg6PiSJONjbP1hvPJaLdS_16C6pdhaY3pkUcoVMOD7Rr5OIdePFC1MUSGn-Q/9f686577557967de69ad811c7315e2e49b17052d575960b0a388f7982d1108f3"
        );
        assert_eq!(ticket.ts, "00065ac33d685ca6");
        assert_eq!(
            ticket.s,
            "9f686577557967de69ad811c7315e2e49b17052d575960b0a388f7982d1108f3"
        );
    }

    #[test]
    fn direct_url_matches_hand_computed_fixture_value() {
        // Computed by hand: md5("XGRlBW9FXlekgbPrRHuSiA" + path[1..] + s)
        // over the fixture's own host/path/ts/s.
        let ticket = DownloadTicket::from_xml(FIXTURE_XML).expect("fixture parses");

        assert_eq!(
            ticket.direct_url(),
            "https://s223vla.storage.yandex.net/get-mp3/1df091607a8928886f08fa5a16d4203f/00065ac33d685ca6/rmusic/U2FsdGVkX1_ELqhO8VbQbU58MhFMwK3zo0OkgeigmkUQ9FtPg6PiSJONjbP1hvPJaLdS_16C6pdhaY3pkUcoVMOD7Rr5OIdePFC1MUSGn-Q/9f686577557967de69ad811c7315e2e49b17052d575960b0a388f7982d1108f3"
        );
    }

    #[test]
    fn missing_field_is_reported() {
        let err = DownloadTicket::from_xml("<download-info><host>h</host></download-info>")
            .expect_err("path/ts/s missing");
        assert!(matches!(err, DownloadError::MissingField("path")));
    }

    /// Set 1 (the real fixture shape, data-model.md's target): exact aac
    /// 192 is present alongside lower aac and higher mp3 — must win outright.
    #[test]
    fn quality_ladder_picks_exact_aac192_when_present() {
        let infos = vec![
            info("aac", 192),
            info("aac", 128),
            info("mp3", 320),
            info("mp3", 192),
        ];
        let picked = pick_quality(&infos, Quality::Aac192).expect("non-empty");
        assert_eq!(picked, &info("aac", 192));
    }

    /// Set 2: no exact aac 192, but two aac candidates below it plus an
    /// exact mp3 192 — must still prefer aac (the highest one <= 192) over
    /// the mp3 tier.
    #[test]
    fn quality_ladder_picks_best_aac_below_192_over_exact_mp3() {
        let infos = vec![info("aac", 96), info("aac", 128), info("mp3", 192)];
        let picked = pick_quality(&infos, Quality::Aac192).expect("non-empty");
        assert_eq!(picked, &info("aac", 128));
    }

    /// Set 3: no aac at all — falls to the exact mp3 192 tier, ignoring a
    /// higher-bitrate mp3 also present.
    #[test]
    fn quality_ladder_falls_back_to_exact_mp3_192() {
        let infos = vec![info("mp3", 320), info("mp3", 192), info("mp3", 128)];
        let picked = pick_quality(&infos, Quality::Aac192).expect("non-empty");
        assert_eq!(picked, &info("mp3", 192));
    }

    /// Set 4: nothing matches aac<=192 or exact mp3 192 — last resort is
    /// simply the highest bitrate on offer, whatever the codec (here mp3
    /// beats a higher-than-192 aac, proving the fallback ignores codec).
    #[test]
    fn quality_ladder_falls_back_to_best_available() {
        let infos = vec![info("aac", 256), info("mp3", 320)];
        let picked = pick_quality(&infos, Quality::Aac192).expect("non-empty");
        assert_eq!(picked, &info("mp3", 320));
    }
}
