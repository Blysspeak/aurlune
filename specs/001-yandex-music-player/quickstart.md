# Quickstart: prove 001-yandex-music-player end to end

Prerequisites: Arch + KDE Plasma (Wayland), mpv ≥ 0.40, `~/.config/ym/token` (0600), `/Музыка` writable, Rust 1.98.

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
