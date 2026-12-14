PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS playback_history (
    playback_id TEXT PRIMARY KEY NOT NULL,
    guild_id TEXT NOT NULL,
    source TEXT NOT NULL,
    source_id TEXT,
    request_source TEXT,
    request_source_id TEXT,
    title TEXT,
    artist TEXT,
    duration_ms INTEGER CHECK (duration_ms IS NULL OR duration_ms >= 0),
    isrc TEXT,
    requested_by TEXT,
    started_at_ms INTEGER NOT NULL,
    ended_at_ms INTEGER NOT NULL,
    played_ms INTEGER NOT NULL CHECK (played_ms >= 0),
    end_reason TEXT NOT NULL,
    enqueue_type TEXT NOT NULL,
    played_ms_quality TEXT NOT NULL,
    CHECK (ended_at_ms >= started_at_ms)
);

CREATE INDEX IF NOT EXISTS idx_playback_guild_time
    ON playback_history (guild_id, started_at_ms DESC);

CREATE TABLE IF NOT EXISTS listening_history (
    playback_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    listened_ms INTEGER NOT NULL CHECK (listened_ms >= 0),
    PRIMARY KEY (playback_id, user_id),
    FOREIGN KEY (playback_id) REFERENCES playback_history(playback_id)
        ON DELETE CASCADE
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_listening_user
    ON listening_history (user_id, playback_id);

CREATE TABLE IF NOT EXISTS guild_recaps (
    guild_id TEXT NOT NULL,
    year INTEGER NOT NULL,
    schema_version INTEGER NOT NULL,
    generated_at_ms INTEGER NOT NULL,
    period_start_ms INTEGER NOT NULL,
    period_end_ms INTEGER NOT NULL,
    summary_json TEXT NOT NULL CHECK (json_valid(summary_json)),
    PRIMARY KEY (guild_id, year)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS user_recaps (
    guild_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    year INTEGER NOT NULL,
    schema_version INTEGER NOT NULL,
    generated_at_ms INTEGER NOT NULL,
    period_start_ms INTEGER NOT NULL,
    period_end_ms INTEGER NOT NULL,
    summary_json TEXT NOT NULL CHECK (json_valid(summary_json)),
    PRIMARY KEY (guild_id, user_id, year)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS telemetry_outbox (
    event_id TEXT PRIMARY KEY NOT NULL,
    schema_version INTEGER NOT NULL,
    payload_json TEXT NOT NULL CHECK (json_valid(payload_json)),
    created_at_ms INTEGER NOT NULL,
    attempt_count INTEGER NOT NULL DEFAULT 0,
    next_attempt_at_ms INTEGER,
    last_error TEXT
);

CREATE INDEX IF NOT EXISTS idx_outbox_created
    ON telemetry_outbox (created_at_ms, event_id);

CREATE TABLE IF NOT EXISTS telemetry_active_playbacks (
    playback_id TEXT PRIMARY KEY NOT NULL,
    guild_id TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    checkpoint_at_ms INTEGER NOT NULL,
    payload_json TEXT NOT NULL CHECK (json_valid(payload_json)),
    played_nanos INTEGER NOT NULL CHECK (played_nanos >= 0),
    listeners_json TEXT NOT NULL CHECK (json_valid(listeners_json))
);

CREATE TABLE IF NOT EXISTS telemetry_import_sources (
    source_id TEXT PRIMARY KEY NOT NULL,
    imported_at_ms INTEGER NOT NULL,
    imported_rows INTEGER NOT NULL
);
