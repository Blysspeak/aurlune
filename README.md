# aurlune

Local-first player and sync daemon for Yandex Music on Linux (KDE Plasma, Wayland).

- `aurlune-core` — library: Yandex API client, sync, SQLite catalogue
- `aurluned` — daemon: mpv over IPC, MPRIS, KDE notifications, nightly sync
- `lune` — CLI: play / pause / next / prev / like / queue / search / now / sync / status / tui
- `aurlune-mcp` — MCP server for Claude: control, taste profile, mood picks

## Install

```bash
cargo install --path crates/aurlune-daemon    # aurluned
cargo install --path crates/aurlune-cli       # lune
cargo install --path crates/aurlune-mcp       # aurlune-mcp
```

`cargo install` places binaries in `~/.cargo/bin`; make sure it is on `PATH`
(or symlink each binary into `~/.local/bin` — the systemd unit below expects
`aurluned` at `%h/.local/bin/aurluned`).

Copy the systemd user unit and enable the daemon:

```bash
mkdir -p ~/.config/systemd/user
cp contrib/aurluned.service ~/.config/systemd/user/
systemctl --user daemon-reload
lune daemon install && lune daemon start   # or: systemctl --user enable --now aurluned
```

`lune status` should report the daemon and mpv up, token ok, and disk usage
against the 25 GiB budget.

License: MIT.
