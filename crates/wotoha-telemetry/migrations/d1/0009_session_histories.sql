CREATE TABLE IF NOT EXISTS session_histories (
  id TEXT PRIMARY KEY NOT NULL,
  revision INTEGER NOT NULL,
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL,
  payload_json TEXT NOT NULL
);
