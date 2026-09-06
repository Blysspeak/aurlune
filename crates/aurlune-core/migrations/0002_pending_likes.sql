-- Pending like/unlike remote calls (spec FR-017): a live `yandex::likes`
-- like/unlike call that failed to reach Yandex (offline or an API error)
-- is recorded here instead of being lost. `sync/runner.rs` drains this
-- table once a sync run's likes fetch proves the machine is back online.

CREATE TABLE pending_likes (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    track_id    INTEGER NOT NULL REFERENCES tracks (id),
    album_id    INTEGER NOT NULL,
    action      TEXT NOT NULL CHECK (action IN ('like', 'unlike')),
    created_at  TEXT NOT NULL,
    attempts    INTEGER NOT NULL DEFAULT 0,
    last_error  TEXT
);

CREATE INDEX idx_pending_likes_track_id ON pending_likes (track_id);
