# Research: 001-yandex-music-player

Date: 2026-09-05. All unknowns from Technical Context resolved below. Format: Decision / Rationale / Alternatives.

## R1. Yandex Music API surface (from the owner's archived mediasave bots, verified by grep)

- Decision: unofficial REST at `https://api.music.yandex.net`, header `Authorization: OAuth <token>`, desktop User-Agent. Endpoints used:
  - `GET /account/status` → `result.account.uid` (user id, token check)
  - `GET /users/{uid}/likes/tracks` → `result.library.tracks[] {id, albumId}` (short list)
  - `GET /tracks?track-ids=id:albumId,...` batched 50 per call → full tracks: `title, artists[].name, albums[] {id,title,genre,year}, durationMs, coverUri, lyricsAvailable / lyricsInfo, contentWarning (explicit), available`
  - `GET /search?text=&type=track&page=0&page-size=20` → `result.tracks.results[]`
  - `GET /tracks/{id}:{albumId}/download-info` → `result[] {codec, bitrateInKbps, downloadInfoUrl}`
  - `GET {downloadInfoUrl}` → XML `<host><path><ts><s>`; `sign = md5("XGRlBW9FXlekgbPrRHuSiA" + path[1..] + s)`; file URL `https://{host}/get-mp3/{sign}/{ts}{path}` (works for aac entries too, the path segment name is historical)
  - `POST /users/{uid}/likes/tracks/add-multiple` body `track-ids=id:albumId` (like); `.../remove` (unlike). Not in mediasave; taken from the public unofficial client behaviour, must be verified live in the first spike (T-spike).
  - Rotor/recommendations (`/rotor/station/user:onyourwave/tracks`) deferred to a later feature; spec allows "optionally".
- Rationale: the owner already holds a working token issued by this app family (client_id 23cabbbdc6cd418abb4b39c32c41195d); metadata fields for genre/year/lyrics were confirmed present in the 1490-track pull on 2026-09-05 (tracks.jsonl has genre, year, lyrics, explicit).
- Alternatives: `yandex-music` Python library as a sidecar (rejected: second runtime, the owner wants a single Rust binary set); official Yandex API (none exists for playback/download).
- Quality: choose download-info entry `codec == aac && bitrateInKbps == 192`, else highest aac ≤ 192, else mp3 192, else best available; store the actual codec/bitrate. Save as `.m4a` for aac, `.mp3` for mp3 fallback.
- Rate limits: none documented; mediasave used 50–100 ms between batches and 3 retries with linear backoff. Adopt: 4 concurrent downloads, 100 ms spacing on metadata batches, exponential backoff 1/2/4 s, honour 429 by pausing 60 s.

## R2. Audio engine: mpv over JSON IPC

- Decision: the daemon spawns `mpv --idle=yes --no-video --no-terminal --audio-display=no --gapless-audio=yes --input-ipc-server=$XDG_RUNTIME_DIR/aurlune/mpv.sock` and speaks the JSON IPC protocol (newline-delimited `{"command": [...], "request_id": n}`, events `end-file` with `reason` eof/stop/error, `observe_property` for `time-pos`, `duration`, `pause`, `eof-reached`).
- Rationale: decoder, resampling, gapless, PipeWire/ALSA all free; mpv 0.41 already installed; owner chose it in the questionnaire.
- Alternatives: rodio/symphonia in-process (rejected: no gapless out of the box, AAC decoding gaps); libmpv FFI (rejected: harder build, no benefit over IPC for a daemon).
- Gapless across tracks: keep the queue in the daemon, `loadfile <next> append-play` when the current track reaches its last 10 s or on `end-file` with reason `eof`; mpv's own playlist is used one-ahead only, the source of truth stays in SQLite.

## R3. MPRIS2 on D-Bus

- Decision: `mpris-server` 0.10 (feature `tokio`) implementing `RootInterface` + `PlayerInterface` manually on the daemon state; bus name `org.mpris.MediaPlayer2.aurlune`; `Metadata` with `mpris:trackid` (`/org/aurlune/track/<yandex_id>`), `mpris:length`, `mpris:artUrl` (file:// cover in cache), `xesam:title/artist/album`; emit `PropertiesChanged` on track change and pause; `Seeked` on seek.
- Rationale: Plasma media widget, lock screen and media keys all speak MPRIS; no need for a custom widget (owner ticked "stock MPRIS is enough").
- Alternatives: raw `zbus` interface (more code, same result); `playerctl`-style shelling (absent on the machine).

## R4. Desktop notifications

- Decision: `notify-rust` 4.18 over D-Bus; `image-path` pointing to the cached cover file (`$XDG_CACHE_HOME/aurlune/covers/<id>.jpg`, 200x200 from `coverUri` with `%%` replaced); replace-id reused so consecutive track changes update one bubble; setting `notifications = false` disables.
- Alternatives: KDE-specific `org.kde.Notifications` (unnecessary; freedesktop spec suffices).

## R5. Storage

- Decision: SQLite via `sqlx` 0.9 (`runtime-tokio`, `sqlite`, `chrono`), WAL mode, single file `$XDG_DATA_HOME/aurlune/aurlune.db`, migrations embedded with `sqlx::migrate!`. Tags and covers only in the DB/cache, never in audio files (owner's choice).
- Alternatives: rusqlite (sync; the daemon is async), tags-in-file via `lofty` (rejected by the owner).

## R6. Control plane between daemon, CLI and MCP

- Decision: Unix socket `$XDG_RUNTIME_DIR/aurlune/control.sock`, newline-delimited JSON, request/response plus a `subscribe` stream for events (see `contracts/control-protocol.md`). One daemon per user, enforced by an exclusive lock on `$XDG_RUNTIME_DIR/aurlune/daemon.lock`; a client that finds no live socket spawns `aurluned` detached and retries for 3 s.
- Rationale: both `lune` and `aurlune-mcp` are thin clients, so every behaviour exists once, in the daemon; multiple Claude sessions share one state (clarification Q5).
- Alternatives: D-Bus for control too (rejected: MCP process would need a bus connection and custom introspection; JSON over a socket is simpler to test with a fake); HTTP on localhost (rejected: no need for network reach).

## R7. MCP server

- Decision: `rmcp` 3.2 (`server`, `macros`, `transport-io`) stdio server; tools defined with `#[tool_router(server_handler)]`; each tool is a one-call proxy to the control protocol. Installed globally by `lune mcp install`, which writes the entry into `~/.claude.json` `mcpServers.aurlune = {command: "aurlune-mcp"}` (or prints the `claude mcp add` line if the file is absent).
- Alternatives: hand-rolled JSON-RPC (rejected: rmcp is the official SDK and stable).

## R8. CLI and TUI

- Decision: `clap` 4 derive for `lune`; `ratatui` 0.30 + `crossterm` for `lune tui` (three panes: now-playing, queue, search); TUI is also a thin client over the control socket with a `subscribe` stream for live updates.

## R9. Nightly sync and autostart

- Decision: the daemon runs its own scheduler task (next 04:00 local via `chrono`, re-armed after each run, skipped and logged when offline); `lune daemon install` writes a systemd user unit `aurluned.service` (`WantedBy=default.target`) so the daemon survives logout/login. No cron.
- Alternatives: systemd timer for sync (rejected: sync needs the daemon's DB lock and mpv-agnostic state anyway; one process is simpler).

## R10. Language classification

- Decision (clarification Q4): Russian if any of: Cyrillic in title, any artist name, or album title; genre in the `rus*` family from Yandex (rusrap, ruspop, rusrock, rusfolk, rusestrada, rusbards...); Yandex lyrics language `ru` when present. Stored as `lang_class` plus `lang_override`; a `lune lang recompute` re-runs the rule over the catalogue.
- Validation: replaying the rule over the 1490 likes must yield 804 non-Russian tracks (measured 2026-09-05 with the same rule minus the lyrics-language signal).
- **T032 re-measurement (2026-09-06, actual `classify()` code run against `/tmp/vlad-portrait/music/tracks.jsonl`, proof: `cargo test -p aurlune-core --test lang_replay -- --ignored --nocapture`): 794 non-Russian, not 804.** The 804 figure above equals `tracks-foreign.jsonl`'s row count, but that hand-curated subset was not produced by the album-Cyrillic signal `classify()` actually applies: 10 tracks in it (e.g. `Heathens` / twenty one pilots, album `«Отряд самоубийц»`; `Panoramic` / Atticus Ross, album `«Книга Илая»`) are foreign songs shipped by Yandex under a Cyrillic Russian movie/soundtrack/TV-series album title (`genre` in `films`/`tvseries`/`soundtrack`/`dance`), which trips the album-Cyrillic signal and makes `classify()` return `Ru` for them. Dropping the album signal alone reproduces `tracks-foreign.jsonl` exactly (804/804, zero symmetric difference). `classify()` itself is unchanged (out of T032's scope) — this is a recorded fact about its current behaviour on real data, not a code defect fixed here.
- **Phase integration (2026-09-06):** `crates/aurlune-core/tests/lang_replay.rs`'s acceptance threshold updated from `804 ± 5` to `794 ± 5` to match this re-measurement (the corrected, actually-observed baseline), so the replay test passes truthfully against `classify()`'s real, unmodified behaviour instead of asserting the superseded pre-measurement guess.

## R11. Testing strategy

- core: unit tests (classifier, path sanitiser, budget maths, selection with filter) + integration tests against recorded JSON fixtures of Yandex responses (redacted), no network in CI.
- daemon: a fake mpv IPC server in tests (unix socket answering commands and emitting events) and an in-memory SQLite; MPRIS and notifications behind traits with no-op test impls.
- cli/mcp: contract tests against a fake control socket.
- A single live smoke test (`cargo test --features live -- --ignored`) runs against the real token and is never in CI.

## R12. Workspace dependency pins (crates.io on 2026-09-05)

tokio 1, serde 1, serde_json 1, thiserror 2, anyhow 1, tracing 0.1, tracing-subscriber 0.3, chrono 0.4, sqlx 0.9, reqwest 0.13 (rustls, json, stream), md-5 0.10, quick-xml 0.37, clap 4.6, ratatui 0.30, crossterm 0.29, mpris-server 0.10, notify-rust 4.18, rmcp 3.2, dirs 6, fs2 or rustix for the lock.
