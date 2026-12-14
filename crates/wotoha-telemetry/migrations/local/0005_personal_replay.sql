CREATE INDEX IF NOT EXISTS idx_playback_requester_time
    ON playback_history (requested_by, started_at_ms DESC)
    WHERE requested_by IS NOT NULL;
