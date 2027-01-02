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

## Public session history

Public session history is independently off unless the Bot has a valid Worker URL and dedicated token. The public URL setting is optional and defaults to the Worker origin. When enabled, the Bot stores a bounded `session-history.json` beside `reconnect.json`. That local file contains guild IDs, session IDs, track titles and artists, provider IDs, public page IDs/links, artwork URLs, durations, start times, play counts, and played-time totals. It is saved while sessions are active so a restored voice connection can continue them. Ended sessions are removed after a successful upload; failed ended uploads are removed after the 24-hour retry period. Telemetry can stay off.

Each uploaded session contains track title, artist, provider ID, a normalized public service page link when available, safe artwork URL when available, duration, first start time, play count, and total time played while the Bot was running. Consecutive repeats are grouped. It does not contain user, requester, member, or Discord name data, signed stream URLs, or Discord CDN artwork. Guild IDs stay in the local file and are not sent to the Worker. The Worker D1 row has no guild column.

The Bot displays a link button after the upload succeeds. Anyone with that URL can view the Japanese history page without signing in. Links do not expire and there is no automatic deletion. A deployment operator can delete a page by removing the matching `session_histories` D1 row; the opaque row ID is the part after `/s/` in the URL. Do not share a link if the session's track list should remain private.
