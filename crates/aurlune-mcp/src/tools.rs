//! The 17-odd MCP tools from contracts/mcp-tools.md, wired onto
//! [`AurluneServer`] with rmcp's `#[tool_router]`/`#[tool_handler]` macros.
//!
//! Every tool is a one-call proxy: build the matching
//! `aurlune_core::protocol::Command`, hand it to [`AurluneServer::call`],
//! which opens one connection to the control socket through
//! `aurlune_core::client` (autostart included, contracts/control-protocol.md),
//! sends exactly that one request, and turns the `Response` into either
//! `Json` structured content or an `ErrorData`. No tool keeps a connection
//! open across calls.
//!
//! The `client` field on every request this server sends is
//! `"mcp:<session>"`, where `<session>` is `AURLUNE_SESSION` if set and
//! non-empty, else this process's own name plus its OS pid ([`session_id`])
//! -- distinct fallback per running `aurlune-mcp` instance even when no
//! session env var was threaded through.
//!
//! Argument and filter shapes are mirrored locally (`PlayInput`,
//! `FacetsInput`, ...) rather than reusing `aurlune_core::protocol`'s own
//! `*Args`/`LangClass`/`Verdict` types directly: those derive `Serialize`/
//! `Deserialize` only, not `schemars::JsonSchema`, and protocol.rs is not
//! this task's file to extend. Each mirror converts into the real
//! protocol type immediately before building a `Command`.
//!
//! Tool descriptions quote contracts/mcp-tools.md's own etiquette rules
//! verbatim, attached to the tools each rule actually governs: playback
//! start/stop/replace on `player_state`/`player_play`/`player_toggle`/
//! `player_pause`/`player_stop`/`player_next`/`player_prev`; the
//! facets/taste_profile/feedback workflow on `facets`/`taste_profile`/
//! `feedback`; the never-liked-by-download rule on `download`/`like`.

use std::path::PathBuf;

use aurlune_core::client::{ClientKind, ConnectOptions, connect};
use aurlune_core::protocol::{
    Command, DownloadArgs, FacetsArgs, FeedbackAddArgs, FilterSetArgs, HistoryArgs, LangClass,
    LikeArgs, PlayArgs, ProfileArgs, QueueAddArgs, SearchArgs, Verdict,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

/// Resolves this process's control-protocol client id (contracts/mcp-tools.md:
/// `client = "mcp:<AURLUNE_SESSION or the MCP client name plus PID>"`):
/// `AURLUNE_SESSION` if set and non-empty, else this binary's own crate
/// name plus its OS pid.
fn session_id() -> String {
    match std::env::var("AURLUNE_SESSION") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => format!("{}-{}", env!("CARGO_PKG_NAME"), std::process::id()),
    }
}

/// The stdio MCP server (contracts/mcp-tools.md, server name `aurlune`):
/// one field for the control socket every tool call proxies to, one for
/// the `mcp:<session>` client id every one of those calls carries, one for
/// the tool router `#[tool_router]` builds from this impl's `#[tool]`
/// methods.
#[derive(Debug, Clone)]
pub struct AurluneServer {
    socket_path: PathBuf,
    session: String,
    tool_router: ToolRouter<Self>,
}

impl AurluneServer {
    /// Builds a server that proxies every tool call to `socket_path`.
    /// Production (`main.rs`) passes `aurlune_core::config::control_socket_path()`;
    /// tests point this at a fake control socket.
    pub fn new(socket_path: PathBuf) -> Self {
        AurluneServer {
            socket_path,
            session: session_id(),
            tool_router: Self::tool_router(),
        }
    }

    /// Sends one `command` as `"mcp:<session>"` over a fresh connection to
    /// the control socket (autostart per contracts/control-protocol.md's
    /// own contract) and turns the reply into this method's return shape:
    /// `response.data` (or `null` if absent) as `Json` structured content
    /// on `ok`, else an `ErrorData` carrying the daemon's own message and
    /// error payload.
    async fn call(&self, command: Command) -> Result<Json<Value>, ErrorData> {
        let mut client = connect(&self.socket_path, &ConnectOptions::default())
            .await
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        let response = client
            .request(command, ClientKind::Mcp(self.session.clone()))
            .await
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;

        if response.ok {
            return Ok(Json(response.data.unwrap_or(Value::Null)));
        }

        let message = response
            .error
            .as_ref()
            .map(|error| error.message.clone())
            .unwrap_or_else(|| "daemon reported failure without an error payload".to_string());
        let data = response
            .error
            .and_then(|error| serde_json::to_value(error).ok());
        Err(ErrorData::invalid_request(message, data))
    }
}

/// Mirrors `aurlune_core::protocol::LangClass` with `JsonSchema` added.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum LangClassInput {
    Ru,
    Other,
}

impl From<LangClassInput> for LangClass {
    fn from(value: LangClassInput) -> Self {
        match value {
            LangClassInput::Ru => LangClass::Ru,
            LangClassInput::Other => LangClass::Other,
        }
    }
}

/// Mirrors `aurlune_core::protocol::Verdict` with `JsonSchema` added.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum VerdictInput {
    Up,
    Down,
}

impl From<VerdictInput> for Verdict {
    fn from(value: VerdictInput) -> Self {
        match value {
            VerdictInput::Up => Verdict::Up,
            VerdictInput::Down => Verdict::Down,
        }
    }
}

/// `player_play` input.
#[derive(Debug, Deserialize, JsonSchema)]
struct PlayInput {
    /// Track id to play; omitted resumes, or starts shuffle if stopped.
    #[serde(default)]
    track_id: Option<i64>,
}

/// `queue_add` input.
#[derive(Debug, Deserialize, JsonSchema)]
struct QueueAddInput {
    /// Track ids to append to the queue, in order.
    track_ids: Vec<i64>,
}

/// `search_local` / `search_yandex` input.
#[derive(Debug, Deserialize, JsonSchema)]
struct SearchInput {
    /// Free-text search.
    text: String,
    /// Maximum number of results.
    #[serde(default)]
    limit: Option<u32>,
}

/// `download` input: either an already-known track (optionally with its
/// album pairing) or a free-text Yandex query to resolve first.
#[derive(Debug, Deserialize, JsonSchema)]
struct DownloadInput {
    /// Known track id to download.
    #[serde(default)]
    track_id: Option<i64>,
    /// That track's album id, when known.
    #[serde(default)]
    album_id: Option<i64>,
    /// Free-text Yandex query, used when `track_id` is omitted.
    #[serde(default)]
    query: Option<String>,
}

/// `like` input.
#[derive(Debug, Deserialize, JsonSchema)]
struct LikeInput {
    /// Track id to like; omitted targets the current track.
    #[serde(default)]
    track_id: Option<i64>,
}

/// `facets` input: every filter optional.
#[derive(Debug, Deserialize, JsonSchema)]
struct FacetsInput {
    #[serde(default)]
    genre: Option<String>,
    #[serde(default)]
    lang: Option<LangClassInput>,
    #[serde(default)]
    has_lyrics: Option<bool>,
    #[serde(default)]
    decade: Option<i32>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    min_ms: Option<i64>,
    #[serde(default)]
    max_ms: Option<i64>,
    #[serde(default)]
    exclude_recent_hours: Option<i64>,
    #[serde(default)]
    limit: Option<u32>,
}

/// `taste_profile` input.
#[derive(Debug, Deserialize, JsonSchema)]
struct ProfileInput {
    /// How many days back to summarise.
    #[serde(default)]
    days: Option<i64>,
}

/// `history` input.
#[derive(Debug, Deserialize, JsonSchema)]
struct HistoryInput {
    /// Maximum number of events to return, newest first.
    #[serde(default)]
    limit: Option<u32>,
}

/// `feedback` input.
#[derive(Debug, Deserialize, JsonSchema)]
struct FeedbackInput {
    /// Track this verdict is about; omitted records a session-level verdict.
    #[serde(default)]
    track_id: Option<i64>,
    verdict: VerdictInput,
    /// Free-text note attached to this verdict.
    #[serde(default)]
    note: Option<String>,
}

/// `filter_set` input.
#[derive(Debug, Deserialize, JsonSchema)]
struct FilterSetInput {
    non_russian_only: bool,
}

#[tool_router]
impl AurluneServer {
    /// Read the shared daemon's current playback state.
    ///
    /// Call `player_state` first; if `status == playing` and `started_by`
    /// is not you, do not start/stop/replace music unless the user
    /// explicitly asks in this session. Autonomous start is allowed only
    /// when `can_autostart` is true.
    #[tool]
    async fn player_state(&self) -> Result<Json<Value>, ErrorData> {
        self.call(Command::State).await
    }

    /// Start playback (no `track_id` resumes, or starts shuffle if
    /// stopped).
    ///
    /// Call `player_state` first; if `status == playing` and `started_by`
    /// is not you, do not start/stop/replace music unless the user
    /// explicitly asks in this session. Autonomous start is allowed only
    /// when `can_autostart` is true.
    #[tool]
    async fn player_play(
        &self,
        Parameters(input): Parameters<PlayInput>,
    ) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Play(PlayArgs {
            track_id: input.track_id,
        }))
        .await
    }

    /// Pause playback.
    ///
    /// Call `player_state` first; if `status == playing` and `started_by`
    /// is not you, do not start/stop/replace music unless the user
    /// explicitly asks in this session.
    #[tool]
    async fn player_pause(&self) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Pause).await
    }

    /// Toggle play/pause.
    ///
    /// Call `player_state` first; if `status == playing` and `started_by`
    /// is not you, do not start/stop/replace music unless the user
    /// explicitly asks in this session. Autonomous start is allowed only
    /// when `can_autostart` is true.
    #[tool]
    async fn player_toggle(&self) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Toggle).await
    }

    /// Stop playback.
    ///
    /// Call `player_state` first; if `status == playing` and `started_by`
    /// is not you, do not start/stop/replace music unless the user
    /// explicitly asks in this session.
    #[tool]
    async fn player_stop(&self) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Stop).await
    }

    /// Skip to the next track.
    ///
    /// Call `player_state` first; if `status == playing` and `started_by`
    /// is not you, do not start/stop/replace music unless the user
    /// explicitly asks in this session.
    #[tool]
    async fn player_next(&self) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Next).await
    }

    /// Go back to the previous track.
    ///
    /// Call `player_state` first; if `status == playing` and `started_by`
    /// is not you, do not start/stop/replace music unless the user
    /// explicitly asks in this session.
    #[tool]
    async fn player_prev(&self) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Prev).await
    }

    /// List the current queue.
    #[tool]
    async fn queue_list(&self) -> Result<Json<Value>, ErrorData> {
        self.call(Command::QueueList).await
    }

    /// Append tracks to the queue.
    #[tool]
    async fn queue_add(
        &self,
        Parameters(input): Parameters<QueueAddInput>,
    ) -> Result<Json<Value>, ErrorData> {
        self.call(Command::QueueAdd(QueueAddArgs {
            track_ids: input.track_ids,
        }))
        .await
    }

    /// Clear the queue.
    #[tool]
    async fn queue_clear(&self) -> Result<Json<Value>, ErrorData> {
        self.call(Command::QueueClear).await
    }

    /// Search the local catalogue.
    #[tool]
    async fn search_local(
        &self,
        Parameters(input): Parameters<SearchInput>,
    ) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Search(SearchArgs {
            text: input.text,
            limit: input.limit,
        }))
        .await
    }

    /// Search Yandex Music directly (not just the local catalogue).
    #[tool]
    async fn search_yandex(
        &self,
        Parameters(input): Parameters<SearchInput>,
    ) -> Result<Json<Value>, ErrorData> {
        self.call(Command::SearchYandex(SearchArgs {
            text: input.text,
            limit: input.limit,
        }))
        .await
    }

    /// Download a track by id (optionally with its album pairing), or by
    /// a free-text Yandex query to resolve first.
    ///
    /// Downloaded tracks are not liked in Yandex; call `like` only on the
    /// user's word.
    #[tool]
    async fn download(
        &self,
        Parameters(input): Parameters<DownloadInput>,
    ) -> Result<Json<Value>, ErrorData> {
        let args = match (input.track_id, input.query) {
            (Some(track_id), _) => DownloadArgs::ById {
                track_id,
                album_id: input.album_id,
            },
            (None, Some(query)) => DownloadArgs::ByQuery {
                yandex_query: query,
            },
            (None, None) => {
                return Err(ErrorData::invalid_params(
                    "download needs either track_id or query",
                    None,
                ));
            }
        };
        self.call(Command::Download(args)).await
    }

    /// Like a track (current track if `track_id` is omitted).
    ///
    /// Downloaded tracks are not liked in Yandex; call `like` only on the
    /// user's word.
    #[tool]
    async fn like(
        &self,
        Parameters(input): Parameters<LikeInput>,
    ) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Like(LikeArgs {
            track_id: input.track_id,
        }))
        .await
    }

    /// List catalogue candidates matching the given filters, with
    /// per-facet counts.
    ///
    /// The player does not understand moods: use `facets` and
    /// `taste_profile`, choose yourself, explain the choice, and after a
    /// while ask the user for feedback and record it with `feedback`.
    #[tool]
    async fn facets(
        &self,
        Parameters(input): Parameters<FacetsInput>,
    ) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Facets(FacetsArgs {
            genre: input.genre,
            lang: input.lang.map(LangClass::from),
            has_lyrics: input.has_lyrics,
            decade: input.decade,
            artist: input.artist,
            min_ms: input.min_ms,
            max_ms: input.max_ms,
            exclude_recent_hours: input.exclude_recent_hours,
            limit: input.limit,
        }))
        .await
    }

    /// Summarise recent listening: genres, artists, decades, feedback.
    ///
    /// The player does not understand moods: use `facets` and
    /// `taste_profile`, choose yourself, explain the choice, and after a
    /// while ask the user for feedback and record it with `feedback`.
    #[tool]
    async fn taste_profile(
        &self,
        Parameters(input): Parameters<ProfileInput>,
    ) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Profile(ProfileArgs { days: input.days }))
            .await
    }

    /// List recent play events, newest first.
    #[tool]
    async fn history(
        &self,
        Parameters(input): Parameters<HistoryInput>,
    ) -> Result<Json<Value>, ErrorData> {
        self.call(Command::History(HistoryArgs {
            limit: input.limit,
            since: None,
        }))
        .await
    }

    /// Record an up/down verdict, for a track or for this session as a
    /// whole.
    ///
    /// The player does not understand moods: use `facets` and
    /// `taste_profile`, choose yourself, explain the choice, and after a
    /// while ask the user for feedback and record it with `feedback`.
    #[tool]
    async fn feedback(
        &self,
        Parameters(input): Parameters<FeedbackInput>,
    ) -> Result<Json<Value>, ErrorData> {
        self.call(Command::FeedbackAdd(FeedbackAddArgs {
            track_id: input.track_id,
            session_key: Some(self.session.clone()),
            verdict: input.verdict.into(),
            note: input.note,
        }))
        .await
    }

    /// Toggle the "non-Russian only" playback filter.
    #[tool]
    async fn filter_set(
        &self,
        Parameters(input): Parameters<FilterSetInput>,
    ) -> Result<Json<Value>, ErrorData> {
        self.call(Command::FilterSet(FilterSetArgs {
            non_russian_only: input.non_russian_only,
        }))
        .await
    }

    /// Trigger a sync run now, instead of waiting for the nightly cron.
    #[tool]
    async fn sync_now(&self) -> Result<Json<Value>, ErrorData> {
        self.call(Command::SyncRun).await
    }

    /// Read overall gateway health: daemon, mpv, filter, disk budget,
    /// last sync, token validity.
    #[tool]
    async fn status(&self) -> Result<Json<Value>, ErrorData> {
        self.call(Command::Status).await
    }
}

#[tool_handler(router = self.tool_router, name = "aurlune")]
impl ServerHandler for AurluneServer {}
