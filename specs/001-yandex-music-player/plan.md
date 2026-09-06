# Implementation Plan: Local-first Yandex Music player and sync daemon

**Branch**: `001-yandex-music-player` | **Date**: 2026-09-05 | **Spec**: [spec.md](spec.md)

**Input**: Feature specification from `/specs/001-yandex-music-player/spec.md`

## Summary

Nightly sync of the owner's Yandex Music likes into `/Музыка` (AAC 192, SQLite catalogue), a background daemon that plays them through mpv with MPRIS and KDE notifications, a thin CLI/TUI, and an MCP server so Claude sessions share one player. One daemon owns all state; CLI and MCP are clients over a local JSON socket. Details in [research.md](research.md).

## Technical Context

**Language/Version**: Rust 1.98, edition 2024, Cargo workspace

**Primary Dependencies**: tokio, reqwest (rustls), sqlx (sqlite), mpris-server 0.10, notify-rust 4, rmcp 3, clap 4, ratatui 0.30, quick-xml, md-5, chrono, tracing

**Storage**: SQLite (WAL) at `$XDG_DATA_HOME/aurlune/aurlune.db`; audio files under `~/Музыка` (XDG music directory); covers under `$XDG_CACHE_HOME/aurlune/covers`

**Testing**: `cargo test --workspace`: unit + recorded Yandex fixtures + fake mpv IPC socket + fake control socket; one `--ignored` live smoke outside CI

**Target Platform**: Arch Linux, KDE Plasma on Wayland, mpv 0.41, systemd user session

**Project Type**: desktop daemon + CLI + MCP server (4 crates)

**Performance Goals**: control actions visible within 1 s; local search < 1 s over ~2k tracks; first sync of ~1490 tracks in one night with 4 parallel downloads

**Constraints**: offline playback must work without Yandex; no listening data leaves the machine; disk budget 25 GiB enforced before writes; one daemon per user

**Scale/Scope**: 1 user, ~1.5–3k tracks, 4 binaries, ~20 control commands, ~17 MCP tools

## Constitution Check

*GATE: Must pass before Phase 0 research. Re-check after Phase 1 design.*

`.specify/memory/constitution.md` is still the unfilled template (no ratified principles). Gate result: **no constitution → no violations to evaluate**. Recommended follow-up: run `/speckit-constitution` with the owner's standing rules (small focused PRs, verify-loop before "done", no attribution lines in commits, Rust clean-code card). Until then this plan self-imposes: library-first (`aurlune-core` has no I/O with the desktop), thin clients, tests without network.

Post-design re-check: unchanged, still no constitution; design keeps the self-imposed rules (core is pure, daemon is the only place that touches mpv/D-Bus, both clients are stateless).

## Project Structure

### Documentation (this feature)

```text
specs/001-yandex-music-player/
├── plan.md
├── research.md
├── data-model.md
├── quickstart.md
├── contracts/
│   ├── control-protocol.md
│   ├── cli.md
│   └── mcp-tools.md
└── tasks.md            # /speckit-tasks output
```

### Source Code (repository root)

```text
Cargo.toml                      # workspace, shared deps
crates/
├── aurlune-core/               # lib, no desktop I/O
│   ├── src/
│   │   ├── lib.rs
│   │   ├── yandex/             # client.rs (reqwest), models.rs, download.rs (download-info + md5 url), likes.rs, search.rs
│   │   ├── catalogue/          # db.rs (sqlx pool + migrations), tracks.rs, queue.rs, journal.rs, feedback.rs, settings.rs
│   │   ├── sync/               # planner.rs (diff likes vs catalogue), downloader.rs (budget, layout, atomic rename), runner.rs
│   │   ├── lang.rs             # Russian classifier (FR-013)
│   │   ├── paths.rs            # sanitiser, Артист/Альбом/NN Трек.m4a
│   │   ├── select.rs           # shuffle pool with filter, facets, profile
│   │   └── protocol.rs         # control protocol types (serde), shared by daemon and clients
│   ├── migrations/             # 0001_init.sql ...
│   └── tests/                  # fixtures/*.json, classifier, paths, sync planner, budget
├── aurlune-daemon/             # bin aurluned
│   ├── src/
│   │   ├── main.rs             # lock, spawn mpv, serve socket, scheduler
│   │   ├── mpv.rs              # JSON IPC client, events
│   │   ├── player.rs           # state machine, queue, auto-advance, journal writes
│   │   ├── mpris.rs            # mpris-server impl
│   │   ├── notify.rs           # notify-rust
│   │   ├── control.rs          # socket server, dispatch to player/core
│   │   └── scheduler.rs        # nightly sync
│   └── tests/                  # fake_mpv.rs, control_flow.rs
├── aurlune-cli/                # bin lune
│   ├── src/
│   │   ├── main.rs             # clap
│   │   ├── client.rs           # socket client + autostart
│   │   ├── commands/           # one file per command group
│   │   └── tui/                # ratatui app
│   └── tests/                  # against fake control socket
└── aurlune-mcp/                # bin aurlune-mcp
    ├── src/
    │   ├── main.rs             # rmcp stdio
    │   ├── tools.rs            # #[tool_router]
    │   └── client.rs           # reuse via aurlune-core::protocol (shared client module lives in core behind feature "client")
    └── tests/
contrib/
└── aurluned.service            # systemd user unit template
```

**Structure Decision**: four crates as the owner chose (timeforged pattern). The socket client code is one module in `aurlune-core` (feature `client`) so `lune` and `aurlune-mcp` do not duplicate it.

## Complexity Tracking

No constitution violations to justify. One deliberate extra: `protocol.rs` and the client module live in core rather than a fifth crate, to keep the workspace at four members.

## Phase 0 — Research

Done: [research.md](research.md), R1–R12. Open item flagged for the first implementation task: verify like/unlike endpoints live (R1) before building `lune like`.

## Phase 1 — Design

Done: [data-model.md](data-model.md), [contracts/](contracts/), [quickstart.md](quickstart.md).

## Delivery order (input for /speckit-tasks)

1. core: catalogue + migrations + protocol types + classifier + paths (pure, fully unit-tested).
2. core: Yandex client + download URL derivation against fixtures; live smoke behind `--ignored`.
3. core: sync planner + downloader + budget; `lune sync` through a minimal daemon skeleton (socket + control) → Story 1 shippable.
4. daemon: mpv IPC + player state machine + auto-advance + journal; `lune play/pause/next/now` → Story 2 (without MPRIS).
5. daemon: MPRIS + notifications + autostart unit → Story 2 complete.
6. filter + lang override + recompute → Story 3.
7. search/queue/like/history + TUI → Story 4, 6.
8. MCP server + facets + profile + feedback + `lune mcp install` → Story 5.
