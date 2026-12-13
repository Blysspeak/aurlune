//! Control-protocol serde types shared by the daemon and its clients (contracts/control-protocol.md).
//!
//! Transport: one JSON object per line over the control socket. A [`Request`]
//! carries an `id`, a tagged [`Command`] (serialised as sibling `cmd` +
//! `args` fields) and a [`ClientKind`]; a [`Response`] answers by `id` with
//! either `data` or an [`ErrorPayload`]; a [`Event`] is pushed after
//! `subscribe`. [`Command`] is adjacently tagged on `cmd`/`args`, so an
//! unrecognised `cmd` string fails to deserialise instead of silently
//! matching some other variant.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// One line sent from a client to the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub command: Command,
    pub client: ClientKind,
}

/// Every `cmd` from contracts/control-protocol.md, adjacently tagged so the
/// `cmd` string selects the variant and `args` (when present) is decoded as
/// that variant's payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", content = "args")]
pub enum Command {
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "state")]
    State,
    #[serde(rename = "play")]
    Play(PlayArgs),
    #[serde(rename = "pause")]
    Pause,
    #[serde(rename = "toggle")]
    Toggle,
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "next")]
    Next,
    #[serde(rename = "prev")]
    Prev,
    #[serde(rename = "seek")]
    Seek(SeekArgs),
    #[serde(rename = "volume")]
    Volume(VolumeArgs),
    #[serde(rename = "queue.list")]
    QueueList,
    #[serde(rename = "queue.add")]
    QueueAdd(QueueAddArgs),
    #[serde(rename = "queue.remove")]
    QueueRemove(QueueRemoveArgs),
    #[serde(rename = "queue.clear")]
    QueueClear,
    #[serde(rename = "search")]
    Search(SearchArgs),
    #[serde(rename = "search.yandex")]
    SearchYandex(SearchArgs),
    #[serde(rename = "like")]
    Like(LikeArgs),
    #[serde(rename = "unlike")]
    Unlike(LikeArgs),
    #[serde(rename = "download")]
    Download(DownloadArgs),
    #[serde(rename = "sync.run")]
    SyncRun,
    #[serde(rename = "sync.status")]
    SyncStatus,
    #[serde(rename = "filter.set")]
    FilterSet(FilterSetArgs),
    #[serde(rename = "lang.override")]
    LangOverride(LangOverrideArgs),
    #[serde(rename = "lang.recompute")]
    LangRecompute,
    #[serde(rename = "facets")]
    Facets(FacetsArgs),
    #[serde(rename = "profile")]
    Profile(ProfileArgs),
    #[serde(rename = "history")]
    History(HistoryArgs),
    #[serde(rename = "feedback.add")]
    FeedbackAdd(FeedbackAddArgs),
    #[serde(rename = "status")]
    Status,
    #[serde(rename = "subscribe")]
    Subscribe(SubscribeArgs),
    /// Every liked track, newest like first: `{tracks: [track], live}`.
    #[serde(rename = "likes.list")]
    LikesList,
    /// Plays `track_id` and queues the likes after it, in list order.
    #[serde(rename = "likes.play")]
    LikesPlay(LikesPlayArgs),
    /// Starts My Wave ("Моя волна"); it plays until a track is picked by id,
    /// a list is started, or playback stops.
    #[serde(rename = "wave.start")]
    WaveStart,
}

/// `play` args: no `track_id` resumes, or starts shuffle if stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayArgs {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub track_id: Option<i64>,
}

/// `likes.play` args.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LikesPlayArgs {
    pub track_id: i64,
}

/// `seek` args.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeekArgs {
    pub position_ms: i64,
}

/// `volume` args; `level` is 0..=100.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeArgs {
    pub level: u8,
}

/// `queue.add` args.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueAddArgs {
    pub track_ids: Vec<i64>,
}

/// `queue.remove` args.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRemoveArgs {
    pub position: i64,
}

/// `search` / `search.yandex` args (same shape, different endpoint).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchArgs {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub limit: Option<u32>,
}

/// `like` / `unlike` args: no `track_id` targets the current track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LikeArgs {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub track_id: Option<i64>,
}

/// `download` args: either an already-known track (optionally with its
/// album pairing) or a free-text Yandex query to resolve first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DownloadArgs {
    ById {
        track_id: i64,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        album_id: Option<i64>,
    },
    ByQuery {
        yandex_query: String,
    },
}

/// `filter.set` args.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterSetArgs {
    pub non_russian_only: bool,
}

/// `lang.override` args; `lang: null` clears a manual override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LangOverrideArgs {
    pub track_id: i64,
    #[serde(default)]
    pub lang: Option<LangClass>,
}

/// `facets` args: all filters optional.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FacetsArgs {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub lang: Option<LangClass>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub has_lyrics: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub decade: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub artist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub min_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub max_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub exclude_recent_hours: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub limit: Option<u32>,
}

/// `profile` args.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProfileArgs {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub days: Option<i64>,
}

/// `history` args.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HistoryArgs {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub since: Option<String>,
}

/// `feedback.add` args; `track_id` absent means a session-level verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackAddArgs {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub track_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub session_key: Option<String>,
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub note: Option<String>,
}

/// `subscribe` args.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeArgs {
    pub events: Vec<EventKind>,
}

/// `feedback.add` verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Up,
    Down,
}

/// The `client` field on every [`Request`]: who is talking to the daemon.
/// Distinct from the broader `started_by`/`source` actor vocabulary in
/// data-model.md (which also allows `media-key` / `mpris` / `auto`) — only
/// these three ever originate a control-socket request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientKind {
    Cli,
    Tui,
    Mcp(String),
}

impl fmt::Display for ClientKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientKind::Cli => f.write_str("cli"),
            ClientKind::Tui => f.write_str("tui"),
            ClientKind::Mcp(session) => write!(f, "mcp:{session}"),
        }
    }
}

impl Serialize for ClientKind {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ClientKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        match raw.as_str() {
            "cli" => Ok(ClientKind::Cli),
            "tui" => Ok(ClientKind::Tui),
            _ => match raw.strip_prefix("mcp:") {
                Some(session) if !session.is_empty() => Ok(ClientKind::Mcp(session.to_string())),
                _ => Err(serde::de::Error::custom(format!(
                    "unknown client kind: {raw}"
                ))),
            },
        }
    }
}

/// One reply to a [`Request`] by `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<ErrorPayload>,
}

impl Response {
    pub fn ok(id: u64, data: Value) -> Self {
        Response {
            id,
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(id: u64, error: ErrorPayload) -> Self {
        Response {
            id,
            ok: false,
            data: None,
            error: Some(error),
        }
    }
}

/// The `error` object of a failed [`Response`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorPayload {
    pub code: ErrorCode,
    pub message: String,
    /// Set only for `over_budget`: bytes still needed.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub need: Option<u64>,
    /// Set only for `over_budget`: bytes currently free.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub free: Option<u64>,
}

/// The closed set of `error.code` values from contracts/control-protocol.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    DaemonBusy,
    NotFound,
    NoFile,
    OverBudget,
    TokenInvalid,
    Offline,
    MpvDead,
    BadArgs,
    /// Autostart contract: connect failed, spawn failed or retry window
    /// (200 ms up to 3 s) elapsed with no live socket.
    DaemonUnavailable,
}

/// A push after `subscribe`, unprompted by any request `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub event: EventKind,
    pub data: Value,
}

/// The event stream names accepted by `subscribe` and carried on [`Event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Track,
    State,
    Sync,
    Queue,
}

/// Automatic Russian/other classification, manual override, and facet/state
/// filter value (data-model.md `lang_class` / `lang_override`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LangClass {
    Ru,
    Other,
}

/// How a track entered the catalogue (data-model.md `tracks.source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackSource {
    Sync,
    Claude,
    Manual,
}

/// The `track` object shared by every command that returns one
/// (contracts/control-protocol.md).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub id: i64,
    pub album_id: i64,
    pub title: String,
    pub artists: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub year: Option<i32>,
    pub duration_ms: i64,
    pub explicit: bool,
    pub has_lyrics: bool,
    pub lang: LangClass,
    pub liked: bool,
    pub source: TrackSource,
    pub file_present: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cover_path: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track() -> Track {
        Track {
            id: 108_088_677,
            album_id: 12345,
            title: "Sample".to_string(),
            artists: vec!["Someone".to_string()],
            album: Some("An Album".to_string()),
            genre: Some("pop".to_string()),
            year: Some(2020),
            duration_ms: 210_000,
            explicit: false,
            has_lyrics: true,
            lang: LangClass::Other,
            liked: true,
            source: TrackSource::Sync,
            file_present: true,
            cover_path: Some("covers/108088677.jpg".to_string()),
        }
    }

    fn roundtrip(req: &Request) {
        let text = serde_json::to_string(req).expect("serialise request");
        let back: Request = serde_json::from_str(&text).expect("deserialise request");
        assert_eq!(&back, req, "roundtrip mismatch for {text}");
    }

    fn samples() -> Vec<Request> {
        vec![
            Request {
                id: 1,
                command: Command::Ping,
                client: ClientKind::Cli,
            },
            Request {
                id: 2,
                command: Command::State,
                client: ClientKind::Tui,
            },
            Request {
                id: 3,
                command: Command::Play(PlayArgs { track_id: Some(42) }),
                client: ClientKind::Mcp("claude-1".to_string()),
            },
            Request {
                id: 4,
                command: Command::Pause,
                client: ClientKind::Cli,
            },
            Request {
                id: 5,
                command: Command::Toggle,
                client: ClientKind::Cli,
            },
            Request {
                id: 6,
                command: Command::Stop,
                client: ClientKind::Cli,
            },
            Request {
                id: 7,
                command: Command::Next,
                client: ClientKind::Cli,
            },
            Request {
                id: 8,
                command: Command::Prev,
                client: ClientKind::Cli,
            },
            Request {
                id: 9,
                command: Command::Seek(SeekArgs { position_ms: 1500 }),
                client: ClientKind::Cli,
            },
            Request {
                id: 10,
                command: Command::Volume(VolumeArgs { level: 80 }),
                client: ClientKind::Cli,
            },
            Request {
                id: 11,
                command: Command::QueueList,
                client: ClientKind::Cli,
            },
            Request {
                id: 12,
                command: Command::QueueAdd(QueueAddArgs {
                    track_ids: vec![1, 2, 3],
                }),
                client: ClientKind::Cli,
            },
            Request {
                id: 13,
                command: Command::QueueRemove(QueueRemoveArgs { position: 0 }),
                client: ClientKind::Cli,
            },
            Request {
                id: 14,
                command: Command::QueueClear,
                client: ClientKind::Cli,
            },
            Request {
                id: 15,
                command: Command::Search(SearchArgs {
                    text: "Kino".to_string(),
                    limit: Some(10),
                }),
                client: ClientKind::Cli,
            },
            Request {
                id: 16,
                command: Command::SearchYandex(SearchArgs {
                    text: "Kino".to_string(),
                    limit: None,
                }),
                client: ClientKind::Cli,
            },
            Request {
                id: 17,
                command: Command::Like(LikeArgs { track_id: None }),
                client: ClientKind::Cli,
            },
            Request {
                id: 18,
                command: Command::Unlike(LikeArgs { track_id: Some(99) }),
                client: ClientKind::Cli,
            },
            Request {
                id: 19,
                command: Command::Download(DownloadArgs::ById {
                    track_id: 99,
                    album_id: Some(7),
                }),
                client: ClientKind::Cli,
            },
            Request {
                id: 20,
                command: Command::Download(DownloadArgs::ByQuery {
                    yandex_query: "Kino Gruppa krovi".to_string(),
                }),
                client: ClientKind::Cli,
            },
            Request {
                id: 21,
                command: Command::SyncRun,
                client: ClientKind::Cli,
            },
            Request {
                id: 22,
                command: Command::SyncStatus,
                client: ClientKind::Cli,
            },
            Request {
                id: 23,
                command: Command::FilterSet(FilterSetArgs {
                    non_russian_only: true,
                }),
                client: ClientKind::Cli,
            },
            Request {
                id: 24,
                command: Command::LangOverride(LangOverrideArgs {
                    track_id: 42,
                    lang: Some(LangClass::Ru),
                }),
                client: ClientKind::Cli,
            },
            Request {
                id: 25,
                command: Command::LangOverride(LangOverrideArgs {
                    track_id: 42,
                    lang: None,
                }),
                client: ClientKind::Cli,
            },
            Request {
                id: 26,
                command: Command::LangRecompute,
                client: ClientKind::Cli,
            },
            Request {
                id: 27,
                command: Command::Facets(FacetsArgs {
                    genre: Some("rock".to_string()),
                    lang: Some(LangClass::Other),
                    has_lyrics: Some(true),
                    decade: Some(1980),
                    artist: None,
                    min_ms: None,
                    max_ms: None,
                    exclude_recent_hours: Some(24),
                    limit: Some(50),
                }),
                client: ClientKind::Mcp("session-x".to_string()),
            },
            Request {
                id: 28,
                command: Command::Profile(ProfileArgs { days: Some(30) }),
                client: ClientKind::Cli,
            },
            Request {
                id: 29,
                command: Command::History(HistoryArgs {
                    limit: Some(20),
                    since: Some("2026-09-01T00:00:00Z".to_string()),
                }),
                client: ClientKind::Cli,
            },
            Request {
                id: 30,
                command: Command::FeedbackAdd(FeedbackAddArgs {
                    track_id: Some(42),
                    session_key: Some("session-x".to_string()),
                    verdict: Verdict::Up,
                    note: Some("nice pick".to_string()),
                }),
                client: ClientKind::Mcp("session-x".to_string()),
            },
            Request {
                id: 31,
                command: Command::Status,
                client: ClientKind::Cli,
            },
            Request {
                id: 32,
                command: Command::Subscribe(SubscribeArgs {
                    events: vec![
                        EventKind::Track,
                        EventKind::State,
                        EventKind::Sync,
                        EventKind::Queue,
                    ],
                }),
                client: ClientKind::Tui,
            },
            Request {
                id: 33,
                command: Command::LikesList,
                client: ClientKind::Cli,
            },
            Request {
                id: 34,
                command: Command::LikesPlay(LikesPlayArgs { track_id: 42 }),
                client: ClientKind::Cli,
            },
            Request {
                id: 35,
                command: Command::WaveStart,
                client: ClientKind::Cli,
            },
        ]
    }

    #[test]
    fn every_cmd_roundtrips() {
        let samples = samples();
        // 33 Command variants, plus one extra LangOverride sample (lang: None)
        // and one extra Download sample (ByQuery) to cover both sub-shapes.
        assert_eq!(samples.len(), 35);
        let distinct_cmds: std::collections::HashSet<_> = samples
            .iter()
            .map(|req| serde_json::to_value(&req.command).unwrap()["cmd"].clone())
            .collect();
        assert_eq!(
            distinct_cmds.len(),
            33,
            "one sample per cmd in the contract"
        );
        for req in &samples {
            roundtrip(req);
        }
    }

    #[test]
    fn unit_variant_omits_args_key() {
        let text = serde_json::to_string(&Request {
            id: 1,
            command: Command::Ping,
            client: ClientKind::Cli,
        })
        .expect("serialise");
        let value: Value = serde_json::from_str(&text).expect("parse");
        assert_eq!(value["cmd"], "ping");
        assert!(value.get("args").is_none());
    }

    #[test]
    fn dotted_cmd_name_serialises_verbatim() {
        let text = serde_json::to_string(&Request {
            id: 1,
            command: Command::QueueList,
            client: ClientKind::Cli,
        })
        .expect("serialise");
        assert!(text.contains("\"cmd\":\"queue.list\""));
    }

    #[test]
    fn unknown_cmd_fails_to_deserialise() {
        let text = r#"{"id":1,"cmd":"nope","client":"cli"}"#;
        let result: Result<Request, _> = serde_json::from_str(text);
        assert!(result.is_err(), "unknown cmd must not deserialise");
    }

    #[test]
    fn unknown_client_kind_fails_to_deserialise() {
        let text = r#"{"id":1,"cmd":"ping","client":"browser"}"#;
        let result: Result<Request, _> = serde_json::from_str(text);
        assert!(result.is_err(), "unknown client kind must not deserialise");
    }

    #[test]
    fn mcp_client_kind_roundtrips_session() {
        let text = r#"{"id":1,"cmd":"ping","client":"mcp:abc-123"}"#;
        let req: Request = serde_json::from_str(text).expect("deserialise");
        assert_eq!(req.client, ClientKind::Mcp("abc-123".to_string()));
        let back = serde_json::to_string(&req).expect("serialise");
        assert_eq!(back, text.replace(' ', ""));
    }

    #[test]
    fn response_ok_roundtrips() {
        let resp = Response::ok(1, serde_json::json!({"uptime_s": 12}));
        let text = serde_json::to_string(&resp).expect("serialise");
        let back: Response = serde_json::from_str(&text).expect("deserialise");
        assert_eq!(back, resp);
        assert!(!text.contains("error"));
    }

    #[test]
    fn response_err_roundtrips_with_over_budget_fields() {
        let resp = Response::err(
            2,
            ErrorPayload {
                code: ErrorCode::OverBudget,
                message: "not enough disk budget left".to_string(),
                need: Some(1_000_000),
                free: Some(500_000),
            },
        );
        let text = serde_json::to_string(&resp).expect("serialise");
        let back: Response = serde_json::from_str(&text).expect("deserialise");
        assert_eq!(back, resp);
        assert!(!text.contains("\"data\""));
    }

    #[test]
    fn event_roundtrips() {
        let event = Event {
            event: EventKind::Track,
            data: serde_json::to_value(sample_track()).expect("track to value"),
        };
        let text = serde_json::to_string(&event).expect("serialise");
        let back: Event = serde_json::from_str(&text).expect("deserialise");
        assert_eq!(back, event);
    }

    #[test]
    fn track_dto_roundtrips() {
        let track = sample_track();
        let text = serde_json::to_string(&track).expect("serialise");
        let back: Track = serde_json::from_str(&text).expect("deserialise");
        assert_eq!(back, track);
    }
}
