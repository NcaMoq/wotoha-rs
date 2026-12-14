CREATE TABLE IF NOT EXISTS telemetry_sync_status (
    target TEXT NOT NULL,
    event_id TEXT NOT NULL,
    delivery_state TEXT NOT NULL CHECK (delivery_state IN ('pending', 'delivered', 'dead_letter')),
    attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    delivered_at_ms INTEGER,
    next_attempt_at_ms INTEGER,
    last_error TEXT,
    PRIMARY KEY (target, event_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_telemetry_sync_retry
    ON telemetry_sync_status (target, delivery_state, next_attempt_at_ms);
