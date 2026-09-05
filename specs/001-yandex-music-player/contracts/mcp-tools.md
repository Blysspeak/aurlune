# MCP tools: `aurlune-mcp` (stdio)

Server name `aurlune`. Every tool proxies one control-protocol command with `client = "mcp:<session>"` where session = `AURLUNE_SESSION` env or the MCP client name plus PID.

| tool | input | output | control cmd |
|---|---|---|---|
| player_state | | state incl. `started_by`, `can_autostart` (true only when stopped, or paused longer than idle minutes) | state |
| player_play | `{track_id?}` | state | play |
| player_pause / player_toggle / player_stop / player_next / player_prev | | state | same |
| queue_list | | items | queue.list |
| queue_add | `{track_ids}` | items | queue.add |
| queue_clear | | | queue.clear |
| search_local | `{text, limit}` | tracks | search |
| search_yandex | `{text, limit}` | remote tracks | search.yandex |
| download | `{track_id, album_id}` or `{query}` | track | download |
| like | `{track_id?}` | | like |
| facets | filters as in control protocol | candidates + counts | facets |
| taste_profile | `{days?}` | profile | profile |
| history | `{limit?}` | events | history |
| feedback | `{track_id?, verdict, note?}` | row | feedback.add |
| filter_set | `{non_russian_only}` | state | filter.set |
| sync_now | | run id | sync.run |
| status | | status | status |

Rules encoded in tool descriptions (the model reads them):
- Call `player_state` first; if `status == playing` and `started_by` is not you, do not start/stop/replace music unless the user explicitly asks in this session.
- Autonomous start is allowed only when `can_autostart` is true.
- The player does not understand moods: use `facets` and `taste_profile`, choose yourself, explain the choice, and after a while ask the user for feedback and record it with `feedback`.
- Downloaded tracks are not liked in Yandex; call `like` only on the user's word.
