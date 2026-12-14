CREATE INDEX idx_sessions_user_expiry
ON sessions (user_id, expires_at_ms DESC, created_at_ms DESC);
