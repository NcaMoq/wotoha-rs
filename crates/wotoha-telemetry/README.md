# Playback telemetry

The wotoha-telemetry crate records completed playback events and per-listener estimated listening times. The audio path sends bounded events to a dedicated persistence worker; database and network work do not block playback.

The Bot does not open `telemetry.sqlite3` or start telemetry workers by default. An operator can enable collection with `WOTOHA_TELEMETRY_ENABLED=true`. With telemetry enabled and no Cloudflare settings, events remain local. With valid Cloudflare bridge settings, the Bot also syncs events to that environment's D1 database. Disabling telemetry leaves any existing database untouched.

## Event data

One event represents one logical playback and includes a unique playback ID, guild and requester IDs, track metadata, start/end times, playback duration, end reason, enqueue type, and listener records. Each listener record stores one listener's Discord user ID and estimated listening time for that playback.

- Discord IDs are serialized as strings.
- source identifies the actual audio provider; request_source identifies where the request came from.
- request_url is the normalized user-supplied page URL. source_url is the normalized persistent page URL for the actual source. Temporary stream URLs and credentials are not stored.
- Unavailable metadata is null.
- played_ms uses monotonic elapsed time. The current runtime cannot exactly exclude buffering or account for every pause/seek; played_ms_quality distinguishes runtime measurements from legacy estimates.
- Listener time is estimated from playback and voice membership events. It does not prove that a person heard the audio.
- During AutoMix overlap, listener time is divided across active tracks so the total does not double count the overlap.

## Local storage and D1

When telemetry is enabled, Bot-side SQLite stores events and retryable Outbox records. Recap generation can read the Bot's local SQLite data. The Worker syncs events to the D1 database for that environment when Cloudflare settings are configured. Production and development use separate Worker, D1, Bot credentials, and Bot data directories.

D1 migrations are in migrations/d1; Bot SQLite migrations are in migrations/local. See [Worker development](../../apps/worker/README.md) and [deployment workflow](../../docs/deployment.md) for environment-specific operations.

## CLI

~~~sh
cargo run -p wotoha-telemetry -- import-legacy data/telemetry.sqlite3 /path/to/runtime.log /path/to/journal.jsonl
cargo run -p wotoha-telemetry -- import-jsonl data/telemetry.sqlite3 /path/to/events.jsonl
cargo run -p wotoha-telemetry -- export data/telemetry.sqlite3 /tmp/playbacks.jsonl
cargo run -p wotoha-telemetry -- count data/telemetry.sqlite3
~~~

Export does not delete Outbox records. Import commands are designed to be safe to repeat. Check the CLI help for current options.
