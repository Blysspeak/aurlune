# Control protocol (daemon ⇄ lune / aurlune-mcp / tui)

Transport: Unix stream socket `$XDG_RUNTIME_DIR/aurlune/control.sock`, one JSON object per line, UTF-8.

Request: `{"id": <int>, "cmd": "<name>", "args": {...}, "client": "cli" | "mcp:<session>" | "tui"}`
Response: `{"id": <int>, "ok": true, "data": {...}}` or `{"id": <int>, "ok": false, "error": {"code": "<snake>", "message": "<one sentence>"}}`
Event (after `subscribe`): `{"event": "<name>", "data": {...}}`

Every request carries `client`; the daemon writes it into `started_by`, `added_by`, `source`.

| cmd | args | data |
|---|---|---|
| ping | | `{version, uptime_s}` |
| state | | `{status, track, position_ms, duration_ms, started_by, filter_non_russian, queue_len, volume, can_autostart, wave}` |
| play | `{track_id?}` | state; no arg = resume or start shuffle if stopped |
| pause / toggle / stop | | state |
| next / prev | | state |
| seek | `{position_ms}` | state |
| volume | `{level: 0..100}` | state; `level` is loudness as heard (50 = half as loud as 100), mpv gets `100 * (level/100)^(5/9)` |
| queue.list | | `{items: [{position, track}]}` |
| queue.add | `{track_ids: []}` | queue.list |
| queue.remove | `{position}` | queue.list |
| queue.clear | | `{}` |
| search | `{text, limit?}` | `{items: [track]}` (local catalogue) |
| search.yandex | `{text, limit?}` | `{items: [track_remote]}` |
| like / unlike | `{track_id?}` | `{track_id, liked, remote: "ok" or "pending"}` |
| likes.list | | `{tracks: [track], live}`; Yandex order, newest like first; `live: false` = Yandex unreachable, catalogue order |
| likes.play | `{track_id}` | state; plays it, queue = the likes after it that have a file |
| wave.start | | state; My Wave picks every next track until `play {track_id}`, `likes.play` or `stop`; clears the queue |
| download | `{track_id, album_id?}` or `{yandex_query}` | `{track, bytes}` |
| sync.run | | `{run_id}`; progress via events |
| sync.status | | last sync_runs row |
| filter.set | `{non_russian_only: bool}` | state |
| lang.override | `{track_id, lang: "ru" or "other" or null}` | track |
| lang.recompute | | `{changed}` |
| facets | `{genre?, lang?, has_lyrics?, decade?, artist?, min_ms?, max_ms?, exclude_recent_hours?, limit?}` | `{items: [track_with_stats], facet_counts}` |
| profile | `{days?}` | `{genres, artists, decades, recent, feedback_summary, totals}` |
| history | `{limit?, since?}` | `{items: [play_event_with_track]}` |
| feedback.add | `{track_id?, session_key?, verdict, note?}` | feedback row |
| status | | `{daemon, mpv, filter, disk: {used, budget}, last_sync, token_ok}` |
| subscribe | `{events: ["track", "state", "sync", "queue"]}` | stream of events |

`track` object: `{id, album_id, title, artists, album, genre, year, duration_ms, explicit, has_lyrics, lang, liked, source, file_present, cover_path}`.

Errors: `daemon_busy`, `not_found`, `no_file`, `over_budget {need, free}`, `token_invalid`, `offline`, `mpv_dead`, `bad_args`.

Autostart contract for clients: if connect fails → spawn `aurluned` detached → retry connect every 200 ms up to 3 s → else error `daemon_unavailable`.
