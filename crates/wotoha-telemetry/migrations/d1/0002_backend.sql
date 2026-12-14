ALTER TABLE playback_history ADD COLUMN artwork_url TEXT;
ALTER TABLE playback_history ADD COLUMN payload_hash TEXT;

CREATE TRIGGER reject_playback_payload_change
BEFORE UPDATE OF payload_hash ON playback_history
WHEN OLD.payload_hash IS NOT NULL AND NEW.payload_hash IS NOT OLD.payload_hash
BEGIN
    SELECT RAISE(ABORT, 'playback_id_payload_mismatch');
END;
ALTER TABLE guild_recaps ADD COLUMN algorithm_version TEXT NOT NULL DEFAULT 'v1';
ALTER TABLE guild_recaps ADD COLUMN data_available_from_ms INTEGER;
ALTER TABLE guild_recaps ADD COLUMN is_final INTEGER NOT NULL DEFAULT 0 CHECK (is_final IN (0, 1));
ALTER TABLE user_recaps ADD COLUMN algorithm_version TEXT NOT NULL DEFAULT 'v1';
ALTER TABLE user_recaps ADD COLUMN data_available_from_ms INTEGER;
ALTER TABLE user_recaps ADD COLUMN is_final INTEGER NOT NULL DEFAULT 0 CHECK (is_final IN (0, 1));

DROP INDEX IF EXISTS idx_playback_guild_time;
CREATE INDEX idx_playback_guild_cursor
    ON playback_history (guild_id, started_at_ms DESC, playback_id DESC);

CREATE TABLE guild_settings (
    guild_id TEXT PRIMARY KEY NOT NULL,
    bot_installed INTEGER NOT NULL DEFAULT 1 CHECK (bot_installed IN (0, 1)),
    first_seen_at_ms INTEGER NOT NULL,
    last_seen_at_ms INTEGER NOT NULL
);

CREATE TABLE sessions (
    session_id_hash TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL,
    username TEXT NOT NULL,
    avatar TEXT,
    csrf_token TEXT NOT NULL,
    access_token_ciphertext TEXT,
    access_token_iv TEXT,
    dev_guild_ids_json TEXT,
    auth_mode TEXT NOT NULL CHECK (auth_mode IN ('discord', 'development')),
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL
);

CREATE INDEX idx_sessions_expiry ON sessions (expires_at_ms);
