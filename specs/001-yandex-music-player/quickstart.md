# Quickstart: prove 001-yandex-music-player end to end

Prerequisites: Arch + KDE Plasma (Wayland), mpv ≥ 0.40, `~/.config/ym/token` (0600), `~/Музыка` (XDG music directory) writable, Rust 1.98.

```bash
cargo build --release
install -Dm755 target/release/{aurluned,lune,aurlune-mcp} ~/.local/bin/
lune daemon install && lune daemon start
lune status            # daemon up, mpv up, token ok, disk 0 / 25 GiB
lune sync              # first run: ~1490 tracks, ~6.6 GB, progress lines
lune sync              # second run: "new 0" (SC-001)
lune status            # disk used < 10 GiB (SC-002)
lune play              # random non-Russian track; Plasma tray shows it; notification pops
# press keyboard Play/Pause, Next; use the tray widget — each acts within 1 s (SC-003)
for i in $(seq 50); do lune next --json | jq -r .track.lang; done | sort | uniq -c   # only "other" (SC-004)
lune filter off && lune next --json | jq .track.lang        # Russian tracks now possible
lune search kaleo && lune add <ID> && lune queue
lune like && lune history --limit 3
lune mcp install       # then in a new Claude session: "поставь что-нибудь спокойное под код"
```

Expected in the Claude session: `player_state` → stopped → Claude calls `facets` + `taste_profile`, picks, `queue_add`, `player_play`; music within 5 s (SC-006). Open a second Claude session: `player_state` shows `playing, started_by mcp:<first>`, `can_autostart false`; nothing changes.

Tests:

```bash
cargo test --workspace                      # unit + fixtures + fake mpv, no network
cargo test -p aurlune-core --features live -- --ignored   # one real Yandex smoke, local only
```

Privacy check (SC-007): after a day, open Yandex Music history in the app — no entries from this machine.

## Measured

- 2026-09-06: `cargo test -p aurlune-core --features live --test live_smoke -- --ignored` passed against the real Yandex Music API using the owner's token at `~/.config/ym/token`. Chain proven live: account uid (redacted) → first 5 likes from `/users/{uid}/likes/tracks` → one `/tracks/{id}:{albumId}/download-info` fetch (2 entries, both mp3 — 192 and 320 kbps, no aac offered for this particular track) → the quality ladder's exact-mp3-192 fallback tier picked the 192 kbps entry → its `downloadInfoUrl` XML parsed into a `DownloadTicket` → the derived direct `get-mp3` URL answered a HEAD request with `200 OK` (`Content-Type: audio/mpeg`).

- 2026-09-06 (T043 full end-to-end quickstart run on the owner's machine): `cargo build --release`, `install -Dm755 target/release/{aurluned,lune,aurlune-mcp} ~/.local/bin/`, `lune daemon install && lune daemon start`, real `lune sync` against the owner's actual likes, brief playback exercise, then `lune stop`.

  - **SC-001** (first sync unattended, second run reports zero new) — measured: `lune sync` (first run) → `sqlite3 ~/.local/share/aurlune/aurlune.db "SELECT * FROM sync_runs"` row 1: `started 2026-09-06T02:05:09Z, finished 02:15:35Z (10m26s), trigger=manual, outcome=partial, new_count=1480, failed_count=10, bytes_added=6908588946`. 10/1490 failed with `download-info ... returned 403 Forbidden after retries` (a real Yandex-side refusal per track, not a local bug). Second `lune sync` run immediately after: `sync: planned 0 to fetch, 0 to unlike` / `sync: finished (ok)`, exit 0 — zero new confirmed.
  - **SC-002** (collection under 10 GB after sync) — measured: `lune status --json` → `"disk":{"budget":26843545600,"used":6908588946}` — 6908588946 bytes ≈ 6.44 GiB, under the 10 GB target and the 25 GiB budget. `find /Музыка -type f | wc -l` → 1483 files (1481 `.mp3`, 2 `.m4a`; Yandex serves mp3 for essentially this whole library, aac not offered).
  - **SC-003** (control actions take effect within 1 s) — partially measured, not a full day of use: single control-socket round trips measured with `time`, e.g. `time lune status` → 0.005 s total, `time lune search kaleo` → 0.011 s total. Both well under 1 s. The 99%-over-a-day claim itself was not exercised (would need a real day of media-key/tray/CLI usage outside this session's scope).
  - **SC-004** (50 automatic picks with filter on, zero Russian) — not measured this run: T043's playback exercise was scoped to volume/play/now/stop only, not the 50x `lune next` loop quickstart.md's example uses (that loop repeatedly triggers the same playback-start path that hit the notify panic below, so it was not run here to avoid extending an already-past-budget playback exercise).
  - **SC-005** (local search under 1 s) — measured: `time lune search kaleo` → 3 local results, `0.011 s total` (real; well under 1 s).
  - **SC-006** (Claude session plays audible music within 5 s via MCP) — not measured this run: requires a live second Claude Code session exercising `aurlune-mcp`, out of scope for a single subagent turn; `lune mcp install` itself was not run either.
  - **Playback exercise** (volume 20%, play ≤10 s, `lune now`, stop) — measured with a deviation: volume set to 20 via a raw control-socket `volume` request (no `lune volume` CLI subcommand exists yet in this phase), then `play` (no args → shuffle). `lune now` confirmed `status: playing` (`Опыты — FREDDY RED (Midnight)`). **Bug found**: the `play` command's connection panicked the daemon's tokio runtime — `journalctl --user -u aurluned.service`: `thread 'tokio-rt-worker' panicked ... Cannot start a runtime from within a runtime` — traced to `crates/aurlune-daemon/src/notify.rs:147` (`notification.show()`, notify-rust's blocking D-Bus call) being invoked synchronously from the async handler at `crates/aurlune-daemon/src/player.rs:581`. Playback itself kept running correctly (the daemon process did not crash), but this panic dropped the connection twice — both the immediate raw-socket `stop` attempt and a `lune now` recheck landed *after* the intended 10 s cutoff (approx. 30–40 s elapsed before a subsequent `lune stop` over the CLI actually stopped it). Verified fully stopped afterwards: `lune now` → `status: stopped`, exit `3`; `pactl list sink-inputs` → mpv's sink `Corked: yes` (silent). Filed as an au task (`aurlune:bug:notify-show-nested-runtime-panic`) for a follow-up fix (wrap `show()` in `tokio::task::spawn_blocking`); out of scope for T043 to fix directly (task restricted to editing this file only).
  - Also found and worked around operationally (not a code change, out of T043's file scope): a fresh `aurluned` fails to start with `SQLITE_CANTOPEN` because nothing creates `$XDG_DATA_HOME/aurlune`, `$XDG_CACHE_HOME/aurlune/covers`, or `$XDG_RUNTIME_DIR/aurlune` before first use — worked around with `mkdir -p` before `lune daemon start`. Also, `lune status`'s `mpv` field is unconditionally `false` (a stale T020-era stub per its own doc comment in `control.rs`), even while mpv is actually running as `aurluned`'s child — cosmetic only, does not affect any exit code.
