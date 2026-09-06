# Data model: 001-yandex-music-player

SQLite, WAL. All timestamps UTC RFC 3339 text. Money-free, so integers and text only.

## tracks
| column | type | notes |
|---|---|---|
| id | INTEGER PK | Yandex track id |
| album_id | INTEGER | Yandex album id used in `id:album` pairs; 0 if unknown |
| title | TEXT NOT NULL | |
| artists | TEXT NOT NULL | JSON array of names |
| album | TEXT | |
| genre | TEXT | Yandex genre slug |
| year | INTEGER | |
| duration_ms | INTEGER | |
| explicit | INTEGER NOT NULL DEFAULT 0 | from contentWarning |
| has_lyrics | INTEGER NOT NULL DEFAULT 0 | |
| lyrics_lang | TEXT | when Yandex exposes it |
| cover_uri | TEXT | Yandex template with %% |
| lang_class | TEXT NOT NULL CHECK(lang_class IN ('ru','other')) | automatic |
| lang_override | TEXT CHECK(lang_override IN ('ru','other')) | manual, wins |
| liked | INTEGER NOT NULL DEFAULT 1 | |
| liked_at | TEXT | first seen liked |
| unliked_at | TEXT | set when a sync no longer sees it in likes |
| source | TEXT NOT NULL CHECK(source IN ('sync','claude','manual')) | |
| added_at | TEXT NOT NULL | |
| file_path | TEXT UNIQUE | relative to collection root; NULL until downloaded |
| codec | TEXT | aac / mp3 |
| bitrate_kbps | INTEGER | actual |
| size_bytes | INTEGER | |
| downloaded_at | TEXT | |
| raw_json | TEXT | last full Yandex track object |

Derived: `effective_lang = COALESCE(lang_override, lang_class)`. Filter "non-Russian only" = `effective_lang = 'other'`.

## queue
| column | type | notes |
|---|---|---|
| position | INTEGER PK | dense, 0-based |
| track_id | INTEGER NOT NULL REFERENCES tracks | |
| added_by | TEXT NOT NULL | cli / mcp:<session> / auto |
| added_at | TEXT NOT NULL | |

`player_state` (single row): `current_track_id`, `current_position_ms`, `status` (playing/paused/stopped), `started_by` (cli / media-key / mpris / mcp:<session> / auto), `paused_at`, `filter_non_russian` (0/1), `volume`.

## play_events
| column | type | notes |
|---|---|---|
| id | INTEGER PK AUTOINCREMENT | |
| track_id | INTEGER NOT NULL | |
| started_at | TEXT NOT NULL | |
| ended_at | TEXT | |
| outcome | TEXT CHECK(outcome IN ('completed','skipped','stopped')) | NULL while playing |
| elapsed_ms | INTEGER | |
| source | TEXT NOT NULL | cli / media-key / mpris / mcp:<session> / auto |

## feedback
| column | type | notes |
|---|---|---|
| id | INTEGER PK AUTOINCREMENT | |
| track_id | INTEGER | NULL for a session-level verdict |
| session_key | TEXT | Claude session identity when known |
| verdict | TEXT NOT NULL CHECK(verdict IN ('up','down')) | |
| note | TEXT | free text |
| asked_by | TEXT NOT NULL | mcp:<session> / cli |
| recorded_at | TEXT NOT NULL | |

## sync_runs
| column | type | notes |
|---|---|---|
| id | INTEGER PK AUTOINCREMENT | |
| started_at, finished_at | TEXT | |
| trigger | TEXT NOT NULL | nightly / manual / mcp |
| outcome | TEXT | ok / partial / failed / skipped-offline / over-budget |
| new_count, unliked_count, failed_count | INTEGER | |
| bytes_added | INTEGER | |
| error | TEXT | |

## settings (key/value)
`collection_root` (XDG music directory via `dirs::audio_dir()`, `~/Музыка` on this machine; fallback `$HOME/Музыка`), `budget_bytes` (25 GiB), `sync_hour_local` (4), `notifications` (1), `autostart_idle_minutes` (30), `quality` (aac192), `lang_rule_version`.

## Invariants
- `SUM(size_bytes) <= budget_bytes` after every write; the check happens before download using the download-info size when available, else the running total plus 8 MB.
- A track with `file_path` NULL never enters the queue or shuffle pool.
- `source='claude'` tracks are never touched by unlike-marking.
- Exactly one row in `player_state`.

## State transitions
Track: `wanted` (in likes, no file) → `downloaded` → (`unliked` flag, file kept). Claude-added: `downloaded` from the start, `liked=0` until an explicit like.
Playback: `stopped` → `playing` ↔ `paused` → `stopped`. Auto-advance on `eof` = new play_event, previous marked `completed`. `next` marks `skipped`.
