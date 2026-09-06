-- Catalogue schema for aurlune-core (data-model.md).
-- SQLite, WAL journal mode is set by the pool opener (src/catalogue/db.rs),
-- not here: journal_mode is a per-connection pragma, not schema DDL.

CREATE TABLE tracks (
    id              INTEGER PRIMARY KEY,
    album_id        INTEGER NOT NULL DEFAULT 0,
    title           TEXT NOT NULL,
    artists         TEXT NOT NULL,
    album           TEXT,
    genre           TEXT,
    year            INTEGER,
    duration_ms     INTEGER,
    explicit        INTEGER NOT NULL DEFAULT 0,
    has_lyrics      INTEGER NOT NULL DEFAULT 0,
    lyrics_lang     TEXT,
    cover_uri       TEXT,
    lang_class      TEXT NOT NULL CHECK (lang_class IN ('ru', 'other')),
    lang_override   TEXT CHECK (lang_override IN ('ru', 'other')),
    liked           INTEGER NOT NULL DEFAULT 1,
    liked_at        TEXT,
    unliked_at      TEXT,
    source          TEXT NOT NULL CHECK (source IN ('sync', 'claude', 'manual')),
    added_at        TEXT NOT NULL,
    file_path       TEXT UNIQUE,
    codec           TEXT,
    bitrate_kbps    INTEGER,
    size_bytes      INTEGER,
    downloaded_at   TEXT,
    raw_json        TEXT
);

CREATE INDEX idx_tracks_liked ON tracks (liked);
CREATE INDEX idx_tracks_lang_class ON tracks (lang_class);

CREATE TABLE queue (
    position    INTEGER PRIMARY KEY,
    track_id    INTEGER NOT NULL REFERENCES tracks (id),
    added_by    TEXT NOT NULL,
    added_at    TEXT NOT NULL
);

-- Single-row table: `id` is pinned to 1 so the app can always address the
-- row by primary key, and the CHECK makes a second row impossible to insert.
CREATE TABLE player_state (
    id                      INTEGER PRIMARY KEY CHECK (id = 1),
    current_track_id        INTEGER REFERENCES tracks (id),
    current_position_ms     INTEGER NOT NULL DEFAULT 0,
    status                  TEXT NOT NULL DEFAULT 'stopped'
                                CHECK (status IN ('playing', 'paused', 'stopped')),
    started_by              TEXT,
    paused_at               TEXT,
    filter_non_russian      INTEGER NOT NULL DEFAULT 0 CHECK (filter_non_russian IN (0, 1)),
    volume                  INTEGER NOT NULL DEFAULT 100 CHECK (volume BETWEEN 0 AND 100)
);

INSERT INTO player_state (id) VALUES (1);

CREATE TABLE play_events (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    track_id    INTEGER NOT NULL REFERENCES tracks (id),
    started_at  TEXT NOT NULL,
    ended_at    TEXT,
    outcome     TEXT CHECK (outcome IN ('completed', 'skipped', 'stopped')),
    elapsed_ms  INTEGER,
    source      TEXT NOT NULL
);

CREATE INDEX idx_play_events_started_at ON play_events (started_at);

CREATE TABLE feedback (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    track_id    INTEGER REFERENCES tracks (id),
    session_key TEXT,
    verdict     TEXT NOT NULL CHECK (verdict IN ('up', 'down')),
    note        TEXT,
    asked_by    TEXT NOT NULL,
    recorded_at TEXT NOT NULL
);

CREATE TABLE sync_runs (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at      TEXT,
    finished_at     TEXT,
    "trigger"       TEXT NOT NULL,
    outcome         TEXT,
    new_count       INTEGER,
    unliked_count   INTEGER,
    failed_count    INTEGER,
    bytes_added     INTEGER,
    error           TEXT
);

CREATE TABLE settings (
    key     TEXT PRIMARY KEY,
    value   TEXT
);
