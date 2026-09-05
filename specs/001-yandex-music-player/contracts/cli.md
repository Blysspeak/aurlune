# CLI contract: `lune`

Global flags: `--json` (machine output), `--socket <path>`.

| command | behaviour | exit |
|---|---|---|
| `lune play [ID or query]` | resume, or start shuffle, or play a specific/queued track | 0 |
| `lune pause` / `lune toggle` / `lune stop` | | 0 |
| `lune next` / `lune prev` | | 0 |
| `lune now` | title, artists, album, mm:ss / mm:ss, source | 0; 3 if stopped |
| `lune like [ID]` / `lune unlike [ID]` | local + Yandex; prints `pending` if offline | 0 |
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

Exit codes: 0 ok, 1 generic, 2 bad args, 3 nothing playing, 4 not found, 5 budget, 6 token, 7 daemon unavailable.
