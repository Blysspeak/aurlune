# aurlune

Local-first player and sync daemon for Yandex Music on Linux: any desktop with
a freedesktop notification server and MPRIS (KDE Plasma, Hyprland/Omarchy).

- `aurlune-core` — library: Yandex API client, sync, SQLite catalogue
- `aurluned` — daemon: mpv over IPC, MPRIS, desktop notifications, nightly sync
- `lune` — CLI: play / pause / next / prev / like / queue / search / now / sync / status / tui
- `aurlune-mcp` — MCP server for Claude: control, taste profile, mood picks

## Install

```bash
cargo install --locked --root ~/.local --path crates/aurlune-daemon    # aurluned
cargo install --locked --root ~/.local --path crates/aurlune-cli       # lune
cargo install --locked --root ~/.local --path crates/aurlune-mcp       # aurlune-mcp
```

`--root ~/.local` puts the binaries in `~/.local/bin`, where the systemd unit
below expects `aurluned` (`%h/.local/bin/aurluned`); make sure that directory
is on `PATH`.

Copy the systemd user unit and enable the daemon:

```bash
mkdir -p ~/.config/systemd/user
cp contrib/aurluned.service ~/.config/systemd/user/
systemctl --user daemon-reload
lune daemon install && lune daemon start   # or: systemctl --user enable --now aurluned
```

`lune status` should report the daemon and mpv up, token ok, and disk usage
against the 25 GiB budget.

## First sync

1. Put your Yandex Music OAuth token in `~/.config/ym/token`:

   ```bash
   mkdir -p ~/.config/ym
   printf '%s' 'y0_...your token...' > ~/.config/ym/token
   chmod 600 ~/.config/ym/token
   ```

   The token must start with one of the known prefixes (`y0_`, `y1_`, `y2_`,
   `y3_`); anything else fails `lune status`'s token check.
2. With the daemon running (see Install above), confirm readiness:

   ```bash
   lune status   # daemon up, mpv up, token ok, disk 0 / 25 GiB
   ```
3. Run the first sync:

   ```bash
   lune sync   # streams progress: fetch likes, resolve download URLs, download
   ```

   Tracks land under `~/Музыка/Artist/Album/NN Title.m4a` (the XDG music directory; the collection root
   and the 25 GiB budget are both changeable settings). A second `lune sync`
   right after should report zero new tracks — everything already on disk is
   left alone.
4. `lune play` starts shuffling the collection; media keys, any MPRIS widget
   of the desktop shell and `lune next`/`lune prev`/`lune now` all control
   the same daemon.

## CLI

Global flags on every command: `--json` (machine-readable output),
`--socket <path>` (control-socket override).

| command | behaviour | exit |
|---|---|---|
| `lune play [ID or query]` | resume, or start shuffle, or play a specific/queued track | 0 |
| `lune pause` / `lune toggle` / `lune stop` | | 0 |
| `lune next` / `lune prev` | | 0 |
| `lune now` | title, artists, album, mm:ss / mm:ss, source | 0; 3 if stopped |
| `lune like [ID]` / `lune unlike [ID]` | local + Yandex; prints `pending` if offline | 0 |
| `lune likes` / `lune likes play <ID>` | every like, newest first; play one and carry on down the list | 0 |
| `lune wave` | start My Wave («Моя волна») | 0 |
| `lune volume [0-100]` | loudness as heard: 50 sounds half as loud as 100 | 0 |
| `lune queue` / `lune queue add <ID..>` / `lune queue rm <N>` / `lune queue clear` | | 0 |
| `lune add <ID..>` | alias of queue add | 0 |
| `lune search <text>` | local results with short ids | 0; 4 if none |
| `lune search --yandex <text>` | remote results with `y:<id>:<album>` ids | 0 |
| `lune download <ID or y:id:album or query>` | fetch into collection, source=claude when `--from mcp` | 0; 5 over budget |
| `lune sync` | run now, stream progress | 0; 5 over budget; 6 token |
| `lune status` | daemon, mpv, filter, disk used/budget, last sync | 0 |
| `lune filter on|off` | non-Russian-only toggle | 0 |
| `lune lang set <ID> ru|other|auto` / `lune lang recompute` | | 0 |
| `lune history [--limit N]` | | 0 |
| `lune tui` | full-screen | 0 |
| `lune daemon install|start|stop|status` | systemd user unit | 0 |
| `lune mcp install` | register in ~/.claude.json | 0 |

Exit codes: 0 ok, 1 generic, 2 bad args, 3 nothing playing, 4 not found,
5 budget, 6 token, 7 daemon unavailable. Full contract:
`specs/001-yandex-music-player/contracts/cli.md`.

## MCP install for Claude Code

`aurlune-mcp` is a stdio MCP server named `aurlune` that gives a Claude
session the same control surface as `lune`: `player_state`, `player_play` /
`pause` / `toggle` / `stop` / `next` / `prev`, `queue_list` / `queue_add` /
`queue_clear`, `search_local`, `search_yandex`, `download`, `like`, `facets`,
`taste_profile`, `history`, `feedback`, `filter_set`, `sync_now`, `status`
(full contract: `specs/001-yandex-music-player/contracts/mcp-tools.md`).

Register it once:

```bash
lune mcp install
```

This idempotently adds `mcpServers.aurlune = {"command": "aurlune-mcp"}` to
`~/.claude.json`, touching no other key. If that file does not exist yet it
prints the equivalent line to run instead:

```bash
claude mcp add aurlune aurlune-mcp
```

Start a new Claude Code session afterwards. Because `lune`, the MCP server
and any tray widget are all thin clients of the same `aurluned`, a session
sees `player_state.started_by` and `can_autostart` and follows the etiquette
in the tool descriptions: it will not start, stop or replace music that
another client started unless the user asks in that session, and will only
autostart when the player is stopped, or paused past the idle timeout.

## Privacy

- **FR-026**: aurlune never sends a listening event (play, pause, skip,
  position, or anything else about what is heard) to Yandex. The only
  outbound writes it ever makes are likes/unlikes the user or Claude
  explicitly requested, through `lune like`/`lune unlike` or the `like`
  MCP tool.
- **Streaming exception**: My Wave (`lune wave`) and likes not downloaded
  yet are streamed. Fetching a track's audio, and asking for the next wave
  batch, shows Yandex which tracks are requested; aurlune still sends no
  play, skip or position events and no wave feedback, so the wave does not
  learn from what aurlune plays.
- **FR-027**: the Yandex OAuth token is read once from `~/.config/ym/token`
  and is never copied anywhere else, never logged, and never returned by
  any CLI command or MCP tool.

Apart from the streaming exception above, no listening data leaves this
machine.

License: MIT.
