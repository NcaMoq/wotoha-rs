# Privacy

Wotoha does not store voice audio or message bodies.

## Always, regardless of telemetry setting

To operate playback, the Bot processes Discord identifiers, requested track URLs and metadata, and voice-membership state in memory. Its reconnect state file (`reconnect.json` by default) stores guild and voice channel IDs, player-panel text channel and message IDs, current and queued source URLs, playback position, and loop, shuffle, and AutoMix settings. The `update-notices.json` file stores guild IDs and release versions used to track update summaries. For Discord attachments, it keeps the signed attachment URL in `reconnect.json` until the track leaves the queue so playback can resume; the attachment file name is used as its track title. Logs can include guild IDs, guild names, track titles, and artists, but do not include signed attachment URLs, message text, or attachment file names with their URLs.

When someone requests a track, the Bot stores a small copy of that person's global avatar as an emoji of its Discord application. The emoji name contains the person's Discord user ID so the Bot can show the avatar in the player panel after a restart. It removes the emoji after 30 days or when the avatar is replaced and no live panel uses the old one.

When Cloudflare bridge settings are configured, the Bot sends live room state to that environment's Worker even when telemetry is disabled. The snapshot includes the guild ID, current and queued tracks, requester IDs, current voice member IDs, playback position, and mode settings.

## When playback telemetry is enabled

Playback telemetry is off by default. An operator can enable it by setting `WOTOHA_TELEMETRY_ENABLED=true` for the Bot. The Bot then records playback and per-listener data in its local `telemetry.sqlite3`; when Cloudflare bridge settings are configured, it also syncs these records to that environment's Worker D1 database.

Each playback record can include Discord guild and requester IDs, actual and requested source identifiers, normalized page URLs, track title, artist, artwork URL, duration, ISRC, start and end times, played duration, end reason, and enqueue type. Listener records are per playback and per listener: each entry stores that listener's Discord user ID and estimated listening time for the playback. Temporary signed stream URLs and credentials are not stored. Listening time is estimated from playback and voice-membership events and does not prove that a person heard the audio. See the [telemetry data description](crates/wotoha-telemetry/README.md) for event fields and limitations.

The Web Worker stores account-linked Likes and other web records in the D1 database for that environment. Production and development data are separate. Discord and media providers receive requests needed for login, Bot operation, and playback.

Operators control local Bot data and logs. The project currently has no user-facing opt-out or automatic retention policy for playback records. Do not include tokens, private media URLs, or personal data in public issues. For a deployment-specific data request, contact that deployment's operator.
