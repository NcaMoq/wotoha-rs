CREATE TABLE user_favorites (
    user_id TEXT NOT NULL,
    favorite_key TEXT NOT NULL,
    source TEXT NOT NULL,
    source_id TEXT,
    isrc TEXT,
    title TEXT NOT NULL,
    artist TEXT,
    artwork_url TEXT,
    source_url TEXT,
    duration_ms INTEGER CHECK (duration_ms IS NULL OR duration_ms >= 0),
    liked_at_ms INTEGER NOT NULL,
    PRIMARY KEY (user_id, favorite_key)
) WITHOUT ROWID;

CREATE INDEX idx_user_favorites_recent
    ON user_favorites (user_id, liked_at_ms DESC, favorite_key);
