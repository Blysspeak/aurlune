# Feature Specification: Local-first Yandex Music player and sync daemon

**Feature Branch**: `001-yandex-music-player`

**Created**: 2026-09-05

**Status**: Draft

**Input**: User description: "Local-first Yandex Music player and sync daemon for Linux (KDE Plasma, Wayland): nightly sync of the user's likes to /Музыка as AAC 192 kbps, playback through the system media controls, a non-Russian-only playback filter, a CLI, a TUI, and an MCP server so Claude can control playback, read the taste profile, pick by mood and download new tracks."

## Clarifications

### Session 2026-09-05

- Q: Кто решает, какие треки подходят под «настроение» — плеер по метаданным или Claude из кандидатов плеера? → A: B, плеер отдаёт фасеты и кандидатов, Claude выбирает; Claude периодически спрашивает у пользователя фидбэк по подборкам, плеер его хранит.
- Q: Что играет, когда очередь пуста или закончилась? → A: A, чистый shuffle по всей коллекции с учётом фильтра, без правил о повторах.
- Q: Трек, скачанный Claude из Яндекса, лайкать в Яндексе автоматически или оставить локальным? → A: A, только локально с пометкой «добавил Claude»; лайк только явной командой.
- Q: Как определять «русский» трек для фильтра? → A: по всем данным трека от Яндекса на усмотрение реализации: кириллица в названии, артисте или альбоме, жанр rus*, язык текста ru если Яндекс его отдаёт; любой признак достаточен; ручной override на трек.
- Q: Когда Claude включает музыку сам, без команды? → A: по приветствию вроде «привет, давай за работу» и только если сейчас ничего не играет; сессий много, механизм один: новая сессия видит, что музыка уже играет и другая сессия работает, подхватывает управление, но не перебивает и не мешает.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Keep a local copy of my likes (Priority: P1)

The user has about 1490 liked tracks (about 80 hours) in Yandex Music. Once a day at night, and on demand, the player fetches every liked track that is not yet on disk into the collection folder, so the whole library is playable offline and keeps growing as new likes appear. A track the user un-likes in Yandex is never deleted: it stays on disk and is marked as no longer liked.

**Why this priority**: Without a local collection nothing else works; this alone already delivers "my music is mine, on my disk".

**Independent Test**: Put a valid Yandex token in place, run a sync, and verify that every liked track appears exactly once under the collection folder with the expected layout, and that a second run downloads nothing new.

**Acceptance Scenarios**:

1. **Given** an empty collection folder and a valid token, **When** the user runs a sync, **Then** every liked track is downloaded once, placed under `Артист/Альбом/NN Трек.m4a`, and recorded in the catalogue with title, artists, album, genre, year, duration and cover.
2. **Given** a synced collection, **When** the user likes 3 new tracks in Yandex and the nightly sync runs, **Then** exactly those 3 tracks are downloaded and the rest are untouched.
3. **Given** a synced collection, **When** the user un-likes a track in Yandex and a sync runs, **Then** the file stays on disk and the catalogue marks the track as un-liked with the date.
4. **Given** a sync interrupted mid-download (network loss, machine sleep), **When** the next sync runs, **Then** partial files are discarded and re-fetched, and no track is duplicated.
5. **Given** the collection has reached the 25 GB disk budget, **When** a sync or download would exceed it, **Then** the operation stops before writing, the user is told how much is over budget, and nothing already on disk is removed.

---

### User Story 2 - Play the collection like a native desktop player (Priority: P2)

The user starts playback from the terminal and then controls it the way any Plasma media player is controlled: media keys on the keyboard, the media widget in the system tray, the lock-screen controls. Each track change shows a desktop notification with cover, title and artist. Playback is gapless and survives the terminal being closed because a background daemon owns it.

**Why this priority**: This is the daily use; it turns the local files into a player.

**Independent Test**: With a synced collection, run `lune play`, then press the keyboard media keys and use the tray widget; verify each action takes effect within a second and the notification appears on every track change.

**Acceptance Scenarios**:

1. **Given** the daemon is running and the queue is empty, **When** the user runs `lune play`, **Then** a uniformly random track from the collection (respecting the playback filter) starts within 1 second and the tray widget shows its title, artist and cover.
6. **Given** the queue has played its last track, **When** it ends, **Then** playback continues with uniformly random tracks from the filtered collection until stopped.
2. **Given** a track is playing, **When** the user presses the keyboard Play/Pause, Next or Previous media key, **Then** the corresponding action happens within 1 second.
3. **Given** a track is playing, **When** the track ends, **Then** the next one starts without an audible gap and a desktop notification with cover and title appears.
4. **Given** the daemon is not running, **When** the user runs any `lune` command, **Then** the daemon is started automatically and the command completes.
5. **Given** a track is playing, **When** the user runs `lune now`, **Then** the output names the title, artists, album, elapsed and total time.

---

### User Story 3 - Listen to non-Russian tracks only, for now (Priority: P3)

Right now the user wants to hear only non-Russian music (about 804 of the 1490 likes) while still keeping every like on disk. A single toggle switches the playback filter; sync ignores the filter and always covers all likes. The filter is on by default.

**Why this priority**: Explicit current wish of the user; cheap once the catalogue knows the language of each track.

**Independent Test**: With the filter on, play 50 tracks in shuffle and verify none is Russian-language; toggle it off and verify Russian tracks appear; run a sync and verify Russian likes are still downloaded.

**Acceptance Scenarios**:

1. **Given** the filter is on, **When** the player picks the next track automatically, **Then** the track is never one classified as Russian-language.
2. **Given** the filter is on, **When** the user explicitly queues a Russian track by name, **Then** it plays (explicit choice wins over the filter).
3. **Given** any filter state, **When** a sync runs, **Then** all likes, including Russian ones, are synced.
4. **Given** the filter is toggled, **When** the user asks `lune status`, **Then** the current filter state is shown.

---

### User Story 4 - Search, queue, like and browse in the terminal (Priority: P4)

The user finds tracks by title or artist, adds them to the queue, likes the current track (which also likes it in Yandex), and opens a full-screen terminal UI to browse the collection and the queue.

**Why this priority**: Turns a passive player into one the user steers; needed before Claude can steer it too.

**Independent Test**: Run `lune search kaleo`, add a result to the queue, run `lune queue`, like the playing track, open `lune tui` and find the same track there.

**Acceptance Scenarios**:

1. **Given** a synced collection, **When** the user runs `lune search <text>`, **Then** matching tracks by title, artist or album are listed with a stable short identifier, in under 1 second.
2. **Given** search results, **When** the user runs `lune add <id>` or `lune queue add <id>`, **Then** the track is appended to the queue and `lune queue` shows it in order.
3. **Given** a track is playing and not yet liked, **When** the user runs `lune like`, **Then** the track is marked liked locally and in Yandex, and the user sees confirmation.
4. **Given** the daemon is running, **When** the user runs `lune tui`, **Then** a full-screen terminal interface shows now-playing, the queue and a search box, and keyboard actions in it match the CLI commands.

---

### User Story 5 - Let Claude be the DJ (Priority: P5)

From any Claude Code session the user (or Claude on its own, for example "night coding, put something on") can control playback, ask what is playing, read the user's taste profile built from likes and local play history, get a mood-based selection drawn from the local collection, from Yandex recommendations, or from Claude searching Yandex and downloading new tracks into the collection.

**Why this priority**: This is the differentiator the user asked for, but it stands on everything above.

**Independent Test**: In a Claude session with the MCP server installed globally, ask Claude to "play something calm for coding" and verify a matching track starts and Claude can report what is playing; ask it to find and download a named track that is not in the collection and verify it appears on disk and in the catalogue.

**Acceptance Scenarios**:

1. **Given** the MCP server is installed globally, **When** Claude calls the playback tools (play, pause, next, previous, queue, like), **Then** the same effects as the CLI happen and the tool reports the new state.
2. **Given** a collection with play history, **When** Claude asks for the taste profile, **Then** it receives genres, top artists, decades, and recent listening broken down by count, computed from likes and the local journal.
3. **Given** a mood request ("calm, no vocals"), **When** Claude asks for candidates, **Then** it receives structured facets (genre, has lyrics, decade, artist, duration, play and feedback history) and a candidate list from the local collection first, optionally extended by Yandex recommendations; Claude, not the player, decides which fit the mood and explains why.
6. **Given** Claude has played a selection, **When** it periodically asks the user how the picks landed, **Then** the answer (per track or per session, positive/negative with an optional note) is stored by the player and shows up in the taste profile and in later candidate lists.
4. **Given** a track not in the collection, **When** Claude asks to download it by Yandex identifier or by search text, **Then** it is downloaded within the disk budget, catalogued as "added by Claude", queueable, and NOT liked in Yandex; a later sync neither removes nor marks it.
5. **Given** nothing is playing and the user opens a session with a work greeting ("привет, давай за работу"), **When** Claude decides to start music, **Then** playback starts through the same tools with no extra prompt, and the play journal records that the start came from the MCP with the session identity.
7. **Given** music is already playing because another Claude session (or the user) started it, **When** a new session starts and reads the player state, **Then** it sees that playback is active and who started it, does NOT start, stop or replace the music on its own, and can still run explicit commands the user asks for in that session.
8. **Given** two sessions issue commands, **When** they arrive, **Then** the single daemon applies them in arrival order; there is no per-session lock and no per-session queue.

---

### User Story 6 - Remember what I listened to (Priority: P6)

Every play (start, completion, skip) is written to a local journal. Nothing is sent back to Yandex. The journal feeds the taste profile and lets the user see what they listened to recently.

**Why this priority**: Cheap, and it is the data source for the taste profile in Story 5.

**Independent Test**: Play three tracks, skip one, then query history and verify the three entries with correct outcome per track.

**Acceptance Scenarios**:

1. **Given** a track plays to the end, **When** history is queried, **Then** it is recorded as completed with timestamp and source (CLI, media key, MCP, auto-advance).
2. **Given** a track is skipped after 20 seconds, **When** history is queried, **Then** it is recorded as skipped with elapsed time.
3. **Given** any listening, **When** the user checks their Yandex listening history, **Then** nothing from the local player appears there.

---

### Edge Cases

- Yandex token expired or revoked: sync and downloads fail with a clear message naming the token file; playback of the existing collection keeps working.
- No network at night: the nightly sync is skipped, logged, and retried at the next scheduled time or on demand; no error notification storms.
- Track available in Yandex only below the requested quality: fetch the best available and record the actual bitrate in the catalogue.
- Two tracks with identical artist, album and title: both kept, distinguished by the Yandex identifier; file names get a suffix so nothing is overwritten.
- Title or artist contains characters illegal in file names (`/`, `:`, control characters): sanitised deterministically, original kept in the catalogue.
- Language classification unsure (Latin title, Russian artist, or vice versa): treated as Russian when any signal fires (Cyrillic in title, artist or album; rus* genre; lyrics language ru); user can override per track.
- Daemon crashes mid-track: on next command the daemon restarts, the queue is restored, playback resumes from the beginning of the interrupted track.
- The collection folder is missing or not writable: sync refuses to start and says which path and why; playback of catalogued files still works.
- Machine sleeps during playback: on wake the daemon is paused, not playing; nothing is auto-resumed.
- MCP call while the daemon is down: the tool starts the daemon and continues, or reports the failure in one sentence.
- Several Claude sessions open at once: all talk to the same daemon; only a session that finds silence may start music on its own; the others see "playing, started by session X" and leave it alone unless the user asks.

## Requirements *(mandatory)*

### Functional Requirements

Collection and sync

- **FR-001**: System MUST download every track from the user's Yandex "liked" list into the collection folder at 192 kbps AAC (or the best available lower quality) and record its metadata and cover in a local catalogue.
- **FR-002**: System MUST place files as `Артист/Альбом/NN Трек.m4a` under the collection root, sanitising illegal characters deterministically and never overwriting an existing different track.
- **FR-003**: System MUST run the sync once per day at a configurable night-time hour and on explicit command; a failed or skipped run MUST be logged and retried on the next occasion.
- **FR-004**: System MUST keep files of un-liked tracks on disk and mark them un-liked with a date in the catalogue.
- **FR-005**: System MUST enforce a disk budget (default 25 GB) for the collection: refuse writes that would exceed it, report the overage, never delete to make room.
- **FR-006**: System MUST make sync idempotent: re-running after success downloads nothing; re-running after interruption discards partial files and completes without duplicates.
- **FR-007**: System MUST store tags and covers only in the catalogue; audio files are written as fetched, no tag rewriting.

Playback and desktop integration

- **FR-008**: System MUST play tracks gaplessly from the local collection under control of a background daemon that outlives the terminal.
- **FR-009**: System MUST integrate with the desktop media controls (tray media widget, lock screen, keyboard media keys) for play, pause, next, previous, and expose title, artist, album, cover and position to them.
- **FR-010**: System MUST show a desktop notification with cover, title and artist on every track change; the notification MUST be suppressible by a setting.
- **FR-011**: System MUST start the daemon automatically when any command or tool call needs it.
- **FR-012**: System MUST restore the queue and the interrupted track after a daemon restart.
- **FR-012a**: When the queue is empty or exhausted, the system MUST continue with uniformly random tracks from the collection that pass the playback filter; no album continuation and no recent-repeat avoidance.

Filter

- **FR-013**: System MUST classify every catalogued track as Russian-language or not using all track data Yandex returns: any Cyrillic in title, artist or album, a Russian-specific Yandex genre (rus* family), or a lyrics language of `ru` when Yandex exposes it; any single signal is sufficient. A per-track manual override MUST win over the automatic class, and the classification rule MUST be re-runnable over the whole catalogue when it changes.
- **FR-014**: System MUST provide a playback filter "non-Russian only", on by default, applied to automatic track selection but not to explicit user or Claude choices, and never to sync.

CLI and TUI

- **FR-015**: Users MUST be able to run these commands: `play`, `pause`, `next`, `prev`, `like`, `queue` (list, add, clear), `add`, `search`, `now`, `sync`, `download`, `status`, `tui`.
- **FR-016**: `search` MUST match title, artist and album, case- and layout-insensitively for Cyrillic and Latin, and return stable short identifiers usable by `add` and `download`.
- **FR-017**: `like` MUST mark the current track liked in the catalogue and in Yandex; failure to reach Yandex MUST keep the local like and report the pending remote update.
- **FR-018**: `tui` MUST show now-playing, queue and search in one full-screen terminal view with keyboard control equivalent to the CLI commands.
- **FR-019**: `status` MUST report daemon state, filter state, collection size on disk versus budget, last sync time and result.

Claude integration

- **FR-020**: System MUST provide an MCP server, installable globally for the user's Claude sessions, exposing playback control, now-playing, queue management, search, download, taste profile, and mood-based candidate selection.
- **FR-021**: The taste profile MUST be computed from likes plus the local play journal and report genres, top artists, decades, and recent listening with counts.
- **FR-022**: The player MUST NOT interpret moods itself; it MUST expose structured facets (genre, has lyrics, decade, artist, duration, play history, feedback) and return candidate lists filtered by those facets from the local collection first, optionally extended with Yandex recommendations or Yandex search results, each candidate carrying title, artist, source and the facet values that matched. Mood interpretation is done by Claude.
- **FR-022a**: The player MUST accept and store user feedback on selections (per track or per session; positive/negative plus optional free-text note, who asked, when) and MUST include it in the taste profile and in candidate lists so Claude can ask the user periodically and adapt.
- **FR-023**: Download via MCP MUST respect the disk budget and catalogue the track like a synced one, flagged as "added by Claude" with the date. It MUST NOT be liked in Yandex automatically; it becomes liked only through an explicit `like` by the user or Claude on request. Sync MUST leave such tracks untouched (they are not un-liked likes).
- **FR-024**: Autonomous starts by Claude MUST be allowed by default, MUST happen only when nothing is playing (a paused or stopped player counts as not playing only if the pause is older than a configurable idle period, default 30 minutes), MUST be journaled with source "mcp" and the session identity.
- **FR-024a**: There MUST be exactly one player daemon per user shared by all Claude sessions, the CLI and the desktop controls; the MCP state tool MUST report whether playback is active and which source or session started it, so a newly opened session attaches to the running music instead of competing with it. Explicit user commands from any session are always honoured, in arrival order.

Journal and privacy

- **FR-025**: System MUST record every play start, completion and skip with timestamp, elapsed time and source (cli, media-key, mcp, auto).
- **FR-026**: System MUST NOT send any listening event to Yandex; the only outbound writes are likes the user or Claude explicitly requested.
- **FR-027**: System MUST read the Yandex token from `~/.config/ym/token` and MUST NOT copy it anywhere else, log it, or return it through any tool.

### Key Entities

- **Track**: one Yandex track: Yandex identifier, title, artists, album, genre, year, duration, cover, explicit flag, language class (auto + override), liked state with dates, source (sync, claude, manual), file path, actual bitrate, on-disk size.
- **Collection**: the set of Tracks with a file on disk under the collection root; has a disk budget and a usage figure.
- **Queue**: ordered list of Tracks to play next, with the current position; survives daemon restarts.
- **Play event**: one journal row: Track, started-at, outcome (completed, skipped, stopped), elapsed, source.
- **Feedback**: one user verdict on a selection: Track or session, positive/negative, optional note, recorded-at, asked-by (mcp); feeds the Taste profile.
- **Sync run**: one execution: started-at, finished-at, outcome, counts (new, marked un-liked, failed), error text.
- **Filter**: named playback constraint (currently "non-Russian only") with an on/off state.
- **Taste profile**: derived view over Tracks, Play events and Feedback, never stored, recomputed on request.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A first full sync of the current likes (about 1490 tracks) completes unattended in one night and a second run reports zero new downloads.
- **SC-002**: After sync, the collection occupies under 10 GB for the current likes, leaving headroom inside the 25 GB budget.
- **SC-003**: Media-key, tray-widget and CLI actions take effect within 1 second in 99% of attempts over a day of use.
- **SC-004**: Over 50 automatically chosen tracks with the filter on, zero are Russian-language.
- **SC-005**: Search over the full collection returns results in under 1 second.
- **SC-006**: From a fresh Claude session, "play something for coding" results in audible music within 5 seconds and Claude can name the track.
- **SC-007**: A week of daily use produces zero entries in the user's Yandex listening history from this player.
- **SC-008**: The user stops opening the Yandex Music app for everyday listening within the first month.

## Assumptions

- Single user, single machine: Arch Linux with KDE Plasma on Wayland; one collection root, the XDG music directory (`~/Музыка`), created and writable by the user.
- The Yandex Music subscription (Plus) stays active; the token in `~/.config/ym/token` is refreshed by the user when it expires.
- "Russian-language" is decided from Yandex metadata only (Cyrillic in title, artist or album; rus* genres such as rusrap, ruspop, rusrock; lyrics language when provided), never from audio; the user can override per track. The owner delegated the exact rule to implementation.
- The nightly sync hour defaults to 04:00 local time.
- Disk budget covers only the collection root; catalogue and covers are small and live in the user's config/data directory.
- Only the liked list is synced in this version; playlists, full albums of liked artists, Yandex recommendations as a sync source, and Yandex listening history import are out of scope.
- Out of scope, per the user: Telegram control, a custom Plasma widget, FLAC quality, scrobbling back to Yandex, writing tags into files.
- Playback engine, MPRIS transport and storage technology are decided in planning, not here.
