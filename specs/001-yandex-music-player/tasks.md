# Tasks: Local-first Yandex Music player and sync daemon

**Input**: Design documents from `/specs/001-yandex-music-player/`

**Prerequisites**: plan.md, spec.md, research.md, data-model.md, contracts/, quickstart.md

**Tests**: Requested by the owner (verify-loop rule: done = green evidence). Every implementation task names the test that proves it; tests live next to the code (`#[cfg(test)]`) or in `crates/<crate>/tests/`. Network is never touched in `cargo test --workspace`; the single live smoke is `--ignored`.

**Organization**: by user story; delivery order follows plan.md §"Delivery order". Each task is sized for one agent: one or two files plus its test.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: parallelisable (different files, no dependency on an unfinished task)
- **[Story]**: US1..US6 from spec.md
- Paths are repo-relative; crate roots are `crates/aurlune-core`, `crates/aurlune-daemon`, `crates/aurlune-cli`, `crates/aurlune-mcp`

---

## Phase 1: Setup

**Purpose**: workspace deps, lint, CI, fixtures dir

- [X] T001 Pin workspace dependencies from research.md R12 in `Cargo.toml` `[workspace.dependencies]` (tokio, serde, serde_json, thiserror, anyhow, tracing, tracing-subscriber, chrono, sqlx 0.9 sqlite runtime-tokio, reqwest 0.13 rustls json stream, md-5, quick-xml, clap 4 derive, ratatui 0.30, crossterm, mpris-server 0.10 tokio, notify-rust 4, rmcp 3 server macros transport-io, dirs 6, tempfile dev) and wire each crate's `Cargo.toml` to `workspace = true`; proof: `cargo check --workspace`
- [X] T002 [P] Add `rustfmt.toml`, `clippy.toml` (deny warnings in CI) and `.github/workflows/ci.yml` running `cargo fmt --check`, `cargo clippy --workspace --all-targets -D warnings`, `cargo test --workspace`; proof: workflow file parses (`act -l` or push)
- [X] T003 [P] Create `crates/aurlune-core/tests/fixtures/` with redacted JSON captured from the real API: `account_status.json`, `likes_tracks.json` (3 short tracks), `tracks_batch.json` (3 full tracks incl. one Cyrillic, one rus* genre, one Latin), `download_info.json` (aac 192, aac 128, mp3 320), `download_info.xml`, `search.json`; record capture date in `fixtures/README.md`; proof: files are valid JSON/XML (`python3 -m json.tool`, `xmllint --noout`)
- [X] T004 [P] Add `contrib/aurluned.service` (systemd user unit: `ExecStart=%h/.local/bin/aurluned`, `Restart=on-failure`, `WantedBy=default.target`) and `README.md` install section; proof: `systemd-analyze verify --user contrib/aurluned.service`

---

## Phase 2: Foundational

**Purpose**: catalogue, protocol types, config; blocks every story

- [X] T005 Write `crates/aurlune-core/migrations/0001_init.sql` from data-model.md (tracks, queue, player_state single row, play_events, feedback, sync_runs, settings, indexes on tracks.liked, tracks.lang_class, play_events.started_at) and `src/catalogue/db.rs` (`open(path) -> SqlitePool`, WAL, `sqlx::migrate!`); proof: `tests/db_open.rs` opens a temp DB, migrates, asserts 7 tables and exactly one player_state row
- [X] T006 [P] Implement `src/catalogue/settings.rs` (typed get/set for collection_root, budget_bytes, sync_hour_local, notifications, autostart_idle_minutes, quality; defaults from data-model.md) ; proof: unit tests round-trip each key and default
- [X] T007 [P] Implement `src/protocol.rs`: serde types for Request, Response, Event, ErrorCode and every `cmd` from contracts/control-protocol.md plus `Track` DTO; proof: unit tests serialise/deserialise one sample per cmd and reject an unknown cmd
- [X] T008 [P] Implement `src/config.rs`: XDG paths (`runtime_dir()/aurlune/{control.sock,mpv.sock,daemon.lock}`, `data_dir()/aurlune/aurlune.db`, `cache_dir()/aurlune/covers`), `token_path()` = `~/.config/ym/token`, `read_token()` trims whitespace and validates `^y[0-3]_`; proof: unit tests with `HOME`/`XDG_*` overridden via tempdir, token with trailing newline accepted, garbage rejected
- [X] T009 Implement `src/catalogue/tracks.rs`: upsert from Yandex track JSON, `mark_downloaded`, `mark_unliked`, `set_lang_override`, `by_id`, `search_local` (LIKE over title/artists/album, case-insensitive), `pool(filter)` for shuffle; proof: `tests/tracks.rs` inserts the 3 fixture tracks and checks each query
- [X] T010 [P] Implement `src/catalogue/journal.rs` (play_events start/finish/skip) and `src/catalogue/feedback.rs` (add/list); proof: unit tests for completed vs skipped rows and feedback listing
- [X] T011 [P] Implement `src/lang.rs` per FR-013: Cyrillic detection over title/artists/album, rus* genre family list, lyrics_lang == ru, override precedence, `recompute_all(pool)`; proof: unit table test with 12 cases incl. Latin title + Cyrillic artist, `rusrap` with Latin title, override to other
- [X] T012 [P] Implement `src/paths.rs`: `layout(track) -> PathBuf` as `Артист/Альбом/NN Трек.<ext>`, sanitiser (replace `/`, `:`, control chars, trim dots/spaces, 200-byte cap), collision suffix ` (id)`; proof: unit tests incl. title with `/`, two identical titles different ids, missing album → `Без альбома`
- [X] T013 Add a shared socket client in `src/client.rs` behind feature `client` (connect, send Request, read Response, `subscribe` stream, autostart `aurluned` + retry 3 s per contracts/control-protocol.md); proof: `tests/client_fake_socket.rs` spins a fake Unix socket server and checks request/response and the `daemon_unavailable` path with autostart disabled

**Checkpoint**: `cargo test -p aurlune-core` green; no daemon yet

---

## Phase 3: User Story 1 — Keep a local copy of my likes (P1) 🎯 MVP

**Goal**: `lune sync` fills `/Музыка` from likes, idempotent, budget-aware, marks un-likes

**Independent Test**: quickstart lines `lune sync` twice → second run "new 0"; un-like a track in Yandex → row marked, file kept

- [X] T014 [P] [US1] Implement `crates/aurlune-core/src/yandex/client.rs` (reqwest client with `Authorization: OAuth`, desktop UA, base URL injectable for tests, 429 → sleep 60 s once, exponential retry 1/2/4 s) and `models.rs` (serde structs for account, short track, full track incl. albums[].genre/year, coverUri, lyricsAvailable/lyricsInfo, contentWarning, download-info); proof: `tests/yandex_models.rs` deserialises every fixture
- [X] T015 [P] [US1] Implement `src/yandex/likes.rs`: `account_uid()`, `liked_short()`, `tracks_full(ids)` batched by 50 with 100 ms spacing; proof: `tests/yandex_likes.rs` against a `wiremock`-style local HTTP server (add `wiremock` dev-dep) serving the fixtures, asserts batching (2 calls for 51 ids)
- [X] T016 [P] [US1] Implement `src/yandex/download.rs`: `pick_quality(infos, Quality::Aac192)` (aac 192 → best aac ≤192 → mp3 192 → best), XML parse host/path/ts/s, `sign = md5("XGRlBW9FXlekgbPrRHuSiA" + path[1..] + s)`, `direct_url()`; proof: unit tests with `download_info.xml` produce the known URL and the quality ladder picks correctly for 4 input sets
- [X] T017 [US1] Implement `src/sync/planner.rs`: diff likes vs catalogue → `Plan {to_fetch, to_mark_unliked, unchanged}`, never touching `source='claude'`; proof: unit tests with catalogue states (empty, partial, one un-liked, one claude-added)
- [X] T018 [US1] Implement `src/sync/downloader.rs`: budget check before each fetch (`SUM(size_bytes)` + expected), stream to `<path>.part` then atomic rename, 4-way concurrency (`tokio::sync::Semaphore`), cover fetch to cache 200x200, `mark_downloaded`; proof: `tests/downloader.rs` with wiremock: happy path, `.part` left from a crash is discarded, over-budget refuses and returns `OverBudget {need, free}`
- [X] T019 [US1] Implement `src/sync/runner.rs`: `run(trigger) -> SyncRun` writing sync_runs, outcomes ok/partial/failed/skipped-offline/over-budget, progress events via `tokio::sync::broadcast`; proof: `tests/sync_runner.rs` full run over fixtures into a tempdir root asserts 3 files at the layout paths and a second run with `new_count == 0`
- [X] T020 [US1] Create daemon skeleton `crates/aurlune-daemon/src/main.rs` + `control.rs`: lock file, bind control.sock, dispatch `ping`, `status`, `sync.run`, `sync.status`, `subscribe` to core; no mpv yet; proof: `tests/control_flow.rs` starts the daemon in-process on a temp runtime dir and drives `ping` → `sync.run` → `sync.status` through the core client
- [X] T021 [US1] Implement `crates/aurlune-cli/src/main.rs`, `client.rs` (uses core client) and `commands/sync.rs`, `commands/status.rs` with progress lines and exit codes 5/6/7 from contracts/cli.md; proof: `tests/cli_sync.rs` runs the binary with `--socket` against the fake socket and checks output + exit codes
- [X] T022 [US1] Add the live smoke `crates/aurlune-core/tests/live_smoke.rs` (`#[ignore]`, feature `live`): account uid, first 5 likes, one download-info + direct URL HEAD 200; proof: `cargo test -p aurlune-core --features live -- --ignored` passes on the owner's machine; record the result in specs/001-yandex-music-player/quickstart.md

**Checkpoint**: `lune sync` on the real machine fills `/Музыка`; SC-001, SC-002 measurable

---

## Phase 4: User Story 2 — Play like a native desktop player (P2)

**Goal**: daemon plays via mpv, MPRIS, media keys, notifications; `lune play/pause/next/prev/now`

**Independent Test**: quickstart `lune play`, media keys, tray widget, notification on change

- [X] T023 [P] [US2] Implement `crates/aurlune-daemon/src/mpv.rs`: spawn mpv with flags from research R2, JSON IPC client (request ids, `loadfile`, `set_property pause`, `seek`, `observe_property` time-pos/duration/eof-reached, `end-file` events with reason), reconnect on exit; proof: `tests/fake_mpv.rs` implements a fake IPC server and asserts command framing and event parsing
- [X] T024 [US2] Implement `src/player.rs`: state machine stopped/playing/paused, current track, queue pop or shuffle from `pool(filter)` (FR-012a), auto-advance on eof with one-ahead `append-play`, journal start/complete/skip with `source`, restore queue + current on start (FR-012); proof: `tests/player_flow.rs` with fake mpv: play → next marks skipped, eof marks completed and starts another, restart restores current
- [X] T025 [US2] Extend `src/control.rs` with play/pause/toggle/stop/next/prev/seek/volume/state/queue.* commands and `subscribe` events track/state/queue; proof: extend `tests/control_flow.rs` for each command's Response shape per contracts/control-protocol.md
- [X] T026 [P] [US2] Implement `src/mpris.rs` with mpris-server 0.10: RootInterface (identity aurlune, CanQuit false), PlayerInterface mapping to player commands, Metadata (trackid path, length, artUrl file://cover, title/artist/album), PropertiesChanged on track/state, Seeked; behind trait `Desktop` so tests use a no-op; proof: `tests/mpris_metadata.rs` builds Metadata from a fixture track and asserts keys; manual: `busctl --user introspect org.mpris.MediaPlayer2.aurlune /org/mpris/MediaPlayer2`
- [X] T027 [P] [US2] Implement `src/notify.rs` with notify-rust: cover image-path, replace-id reuse, honour `notifications` setting; proof: unit test that the builder carries summary/body/image path; manual: notification appears on `lune next`
- [X] T028 [US2] Implement `commands/play.rs`, `pause`, `toggle`, `stop`, `next`, `prev`, `now` in `crates/aurlune-cli/src/commands/` with exit code 3 when stopped; proof: `tests/cli_playback.rs` against the fake socket
- [X] T029 [US2] Implement `commands/daemon.rs` (`install|start|stop|status` via `systemctl --user` and the unit from T004) and client autostart wiring in `client.rs`; proof: `tests/cli_daemon_autostart.rs` with `AURLUNE_DAEMON_BIN` pointing at a stub script that binds the socket

**Checkpoint**: SC-003 measurable on the real desktop; Stories 1+2 usable daily

---

## Phase 5: User Story 3 — Non-Russian filter (P3)

**Goal**: toggle applied to automatic selection only; sync unaffected

**Independent Test**: 50 × `lune next --json` → all `lang == other`; `lune filter off` → Russian appears; sync still fetches Russian likes

- [X] T030 [US3] Add `filter.set`, `lang.override`, `lang.recompute` to `crates/aurlune-daemon/src/control.rs` and persist `filter_non_russian` in player_state; explicit `play {track_id}` and `queue.add` bypass the filter; proof: `tests/filter_flow.rs`: with filter on, 50 auto-advances over a mixed catalogue never yield `ru`; explicit queue of a `ru` track plays
- [X] T031 [P] [US3] Implement `commands/filter.rs` and `commands/lang.rs` in `crates/aurlune-cli/src/commands/`; `status` shows filter; proof: `tests/cli_filter.rs`
- [X] T032 [P] [US3] Add the acceptance replay `crates/aurlune-core/tests/lang_replay.rs` (`#[ignore]`) that runs the rule over `/tmp/vlad-portrait/music/tracks.jsonl` when present and asserts 804 ± 5 non-Russian; proof: passes on the owner's machine, number recorded in research.md R10

---

## Phase 6: User Story 4 — Search, queue, like, TUI (P4)

**Goal**: `search`, `add`, `queue`, `like`, `tui`

**Independent Test**: quickstart `lune search kaleo` → `lune add <ID>` → `lune queue` → `lune like` → `lune tui`

- [ ] T033 [P] [US4] Implement `crates/aurlune-core/src/yandex/likes.rs::like/unlike` (`POST /users/{uid}/likes/tracks/add-multiple`, `.../remove`, form `track-ids=id:album`), verified live first (`live_smoke.rs` extended, `--ignored`), with a pending-queue table migration `0002_pending_likes.sql` retried on next sync when offline (FR-017); proof: wiremock tests for success and offline→pending, and the live smoke on the owner's machine
- [ ] T034 [US4] Add `search`, `search.yandex`, `like`, `unlike` to `crates/aurlune-daemon/src/control.rs`; proof: extend `tests/control_flow.rs`
- [ ] T035 [P] [US4] Implement `commands/search.rs`, `commands/queue.rs` (list/add/rm/clear, `add` alias), `commands/like.rs`, `commands/history.rs` in `crates/aurlune-cli/src/commands/` with short ids and exit code 4; proof: `tests/cli_library.rs`
- [ ] T036 [US4] Implement `crates/aurlune-cli/src/tui/` (ratatui app: now-playing pane, queue pane, search box; keys space/n/p/l/enter/q; live via `subscribe`); proof: `tests/tui_render.rs` renders one frame with `ratatui::backend::TestBackend` from a fake state and asserts the three panes and the playing title

---

## Phase 7: User Story 6 — Remember what I listened to (P6, pulled before US5 because US5 reads it)

**Goal**: journal complete and queryable; nothing sent to Yandex

**Independent Test**: play 3, skip 1 → `lune history` shows outcomes

- [ ] T037 [US6] Add `history` command to `crates/aurlune-daemon/src/control.rs` and confirm every source string (cli, media-key, mpris, mcp:<session>, auto) reaches play_events; proof: `tests/journal_sources.rs` drives one action per source and asserts rows; grep test in `crates/aurlune-core/tests/no_scrobble.rs` asserts the Yandex client has no method touching `/play-audio` or `/plays`

---

## Phase 8: User Story 5 — Let Claude be the DJ (P5)

**Goal**: MCP server with facets, profile, feedback, shared-daemon etiquette

**Independent Test**: quickstart Claude session: state → facets → queue_add → play within 5 s; second session sees `can_autostart false`

- [ ] T038 [P] [US5] Implement `crates/aurlune-core/src/select.rs`: `facets(query) -> (candidates with play/feedback stats, facet_counts)`, `profile(days)` (genres, artists, decades, recent, feedback summary); proof: unit tests over a seeded catalogue with journal + feedback rows assert counts and exclusion by `exclude_recent_hours`
- [ ] T039 [US5] Add `facets`, `profile`, `feedback.add`, `download` (by id or query, `source='claude'`, never liked) to `crates/aurlune-daemon/src/control.rs`; `state` gains `started_by` and `can_autostart` (stopped, or paused > `autostart_idle_minutes`); proof: `tests/mcp_etiquette.rs`: start from client `mcp:A`, then `state` from `mcp:B` shows `can_autostart false` and `started_by mcp:A`; download over budget returns `over_budget`
- [ ] T040 [US5] Implement `crates/aurlune-mcp/src/main.rs` + `tools.rs` with rmcp `#[tool_router(server_handler)]`: the 17 tools from contracts/mcp-tools.md, each a one-call proxy through the core client, `client = "mcp:<AURLUNE_SESSION or name+pid>"`, tool descriptions carrying the etiquette rules verbatim; proof: `tests/mcp_tools.rs` lists tools via an rmcp in-process client and calls `player_state` against the fake socket
- [ ] T041 [P] [US5] Implement `commands/mcp.rs` (`lune mcp install`: add `mcpServers.aurlune` to `~/.claude.json` idempotently, or print the `claude mcp add aurlune aurlune-mcp` line); proof: unit test on a temp JSON file (absent, present, already installed)
- [ ] T042 [US5] Implement `crates/aurlune-daemon/src/scheduler.rs`: next `sync_hour_local` via chrono, re-arm after run, skip+log when offline (FR-003); proof: unit test with an injected clock computes the next run across a day boundary and DST; integration: `tests/scheduler_fires.rs` with `sync_hour_local` = now+2 s

**Checkpoint**: all six stories implemented

---

## Phase 9: Polish & Cross-Cutting

- [ ] T043 [P] Run quickstart.md end to end on the owner's machine; record SC-001..SC-006 values in `specs/001-yandex-music-player/quickstart.md` under "Measured"
- [ ] T044 [P] Write `README.md` usage (install, sync, CLI table from contracts/cli.md, MCP install, privacy statement FR-026/027)
- [ ] T045 Clippy clean-up to `-D warnings` across the workspace and `cargo fmt`; proof: CI green on main
- [ ] T046 [P] Add `lune status --json` schema test `crates/aurlune-cli/tests/status_json.rs` so MCP `status` and CLI stay in sync with contracts

---

## Dependencies & Execution Order

- Phase 1 → Phase 2 → US1 (Phase 3) → US2 (Phase 4) → US3 (Phase 5) → US4 (Phase 6) → US6 (Phase 7) → US5 (Phase 8) → Polish
- US1 needs only Phase 2 (+ T020 daemon skeleton which US2 extends)
- US2 needs T020 (skeleton) from US1; otherwise independent of sync
- US3 needs T024 (player selection) and T011 (classifier)
- US4 needs T025 (control commands) and T009 (search_local)
- US6 needs T024 journal writes
- US5 needs US4 (search/like), US6 (journal) and T013 (client)

### Parallel opportunities

- Phase 1: T002, T003, T004 together
- Phase 2: T006, T007, T008 together after T005; then T010, T011, T012 together after T009
- US1: T014, T015, T016 together; T017 → T018 → T019 → T020 → T021; T022 anytime after T016
- US2: T023 and T026, T027 together; T024 → T025 → T028; T029 after T021
- US5: T038 and T041 together; T039 → T040; T042 anytime after T019

### Parallel example: US1

```text
Agent A: T014 yandex/client.rs + models.rs
Agent B: T015 yandex/likes.rs (wiremock)
Agent C: T016 yandex/download.rs (md5 url)
then one agent: T017 → T018 → T019 → T020 → T021
```

## Implementation Strategy

1. MVP = Phase 1 + 2 + US1: after T022 the owner runs `lune sync` for real and the collection exists (value delivered even without playback).
2. US2 turns it into a player; stop and use it daily for a few days before US3+.
3. US3, US4, US6 are small increments on the daemon and CLI.
4. US5 last: it stands on everything and is the only piece with cross-session etiquette that needs two live Claude sessions to verify.

Every task ends with its named test green under `node ~/workSpace/project/ulika/scripts/verify-run.mjs cargo test -p <crate> <test>` when the ulika hook is active, and a small commit; no attribution lines in commits.
