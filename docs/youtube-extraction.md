# YouTube extraction

The Bot image ships a pinned yt-dlp CLI and Python environment plus Deno.
yt-dlp runs with ignore-config so host configuration does not silently change
extraction. A separate Compose updater verifies official releases and installs
both yt-dlp backends into the shared managed-version directory.

## Executable selection

The CLI resolver checks these paths in order:

1. Absolute path from `WOTOHA_YTDLP_PATH`, if explicitly configured.
2. `/wotoha/tools/ytdlp/current/yt-dlp_linux` when the managed manifest and
   both artifact hashes verify and the version is newer than the image pin.
3. The immutable image fallback at `/app/tools/yt-dlp-fallback`.

The Python worker uses the managed `yt-dlp` zipapp at the same current version
when it verifies and is newer than the image package. Otherwise it uses the
image's pinned Python package. The optional Python worker is enabled with
`WOTOHA_YTDLP_BACKEND=python-worker`; the CLI remains the default. Its bounded
protocol carries the selected YouTube extraction pass. A missing updater,
invalid managed version, or worker startup failure leaves the image version in
use. The resolver pins a resolved version directory for each extraction, so a
concurrent updater switch cannot change an extraction already in flight.

## Updating yt-dlp

The `ytdlp-updater` Compose service checks the selected official channel every
six hours by default. It verifies the signed SHA2-256SUMS file using the
bundled yt-dlp public key, checks both the CLI and Python zipapp hashes, and
runs the Bot's two-backend canary before changing `current`. Each canary uses
the prepared source's initial range: `bytes=0-<end>`, where `<end>` is the
smaller of the known length and range chunk size, minus one; if there is no
chunk size it uses the full known length, and if length is unknown it uses
`bytes=0-`. It reads only the first 1024 bytes. A 401,
403, or 410 response gets one retry using default YouTube clients and a new
Python worker session; the check waits for a future `available_at` on the new
source. Successful retries include `recovery=default-clients-new-session` in
the stable canary output. It retains
`current` and `previous`; older version directories are cleaned after a
successful update. The Bot mounts this directory read-only, while only the
updater can write it.

If release metadata or an artifact download fails, the updater logs the asset
name, curl exit code, and HTTP status without printing a URL. It retries after
15 minutes up to three consecutive times, then returns to the configured
interval.

Each release asset download uses eight curl retries, and the release metadata
request uses five. Both retry all errors after a one-second delay, with the
existing per-request total time limits unchanged. SIGTERM cancels the active
curl child and removes the incomplete update.

Settings in `.env` are:

- `WOTOHA_YTDLP_UPDATE_ENABLED=true` enables updates. Set it to `false` to
  leave the image or current managed version in use without updater network
  requests.
- `WOTOHA_YTDLP_UPDATE_CHANNEL=nightly` selects the nightly repository. Use
  `stable` for the stable repository.
- `WOTOHA_YTDLP_UPDATE_INTERVAL_SECONDS=21600` sets the interval; values below
  3600 seconds are rejected. Each interval adds up to 30 minutes of jitter.

Run an immediate check, inspect state, or roll back with:

~~~sh
docker compose run --rm --no-deps ytdlp-updater once
docker compose run --rm --no-deps ytdlp-updater status
docker compose run --rm --no-deps ytdlp-updater rollback
~~~

Rollback swaps to `previous` and holds the rejected version so the next check
does not immediately reinstall it. A newer release can still install. If no
previous version exists, rollback removes `current` and the Bot uses its image
version. To stop automatic updates, set the setting to `false` in `.env` and
recreate the updater service.

The image pins remain the offline fallback. To update those pins, change these
values together:

- In `deploy/third-party-versions.env`, update `YTDLP_VERSION`,
  `PYTHON_YTDLP_MODULE_VERSION`, and `PYTHON_YTDLP_VERSION`. The Python
  distribution version must be the PEP 440 normalized module version with
  `.dev0` appended.
- In `Dockerfile`, update the `YTDLP_VERSION` build argument and
  `WOTOHA_YTDLP_PYTHON_EXPECTED_VERSION` environment value to match the version
  pins. If changing between the official yt-dlp repositories, update
  `YTDLP_REPOSITORY` in both the env file and Dockerfile build argument too.
- In `deploy/python-worker-requirements.txt`, update the `yt-dlp==` distribution
  pin and the SHA-256 hash for its wheel.

The Dockerfile compares its yt-dlp and Deno build arguments against
`deploy/third-party-versions.env`, then the Python worker build checks the
module, Requests, and distribution versions from that file. Keep the Python
requirements' `requests==` pin and wheel hash aligned with
`REQUESTS_VERSION` when changing Requests. The container compliance test checks
these cross-file values before an image is published.

After the checks pass, merge the change so the container workflow can publish
a tested image digest. To apply a published digest to the host immediately,
set `WOTOHA_IMAGE_REF` in `.env` and run:

~~~sh
docker compose pull wotoha
docker compose up -d --no-deps wotoha
docker compose logs --since=5m wotoha
~~~

Record the previous digest before the update. To roll back, restore it in
`.env` and repeat those commands. Keep the persistent data directory unchanged.

The updater runs independently of the Bot and shares only the managed tools
directory. See [Docker deployment](docker-deploy.md) for the host update and
rollback procedure.

## Request behavior

YouTube extraction is bounded to three passes. The first uses the configured
`WOTOHA_YTDLP_YOUTUBE_CLIENT` (default `visionos`) and skips HLS and DASH
manifest expansion. Set the client to an empty string to disable that pass;
other values must match `[a-z0-9_]+`. After an ordinary first-pass failure,
Wotoha tries yt-dlp's default clients with HLS and DASH skipped. Rate limits,
timeouts, and transient network errors stop the client fallback. The existing
full-format retry remains the third pass and runs only for the existing
missing-format conditions.

When yt-dlp reports a future `available_at`, playback waits immediately before
opening the source for up to 15 seconds. Skip, disconnect, session replacement,
and Bot shutdown cancel the wait. Queueing and audio processing never wait on
this timestamp.

The playback retry refresh runs after any retryable start failure, including
media HTTP 401, 403, 408, 410, 425, 429, and 5xx responses, as well as failed
restored starts. It skips the configured client and uses yt-dlp's default
clients, with the existing full-format retry only under its usual missing-format
conditions. It also advances the Python worker pool's session generation. Each
worker is replaced lazily at its next lease, so busy extractions can finish
before that worker is replaced. Ordinary extraction and expired-source
refreshes continue to start with the configured client. The playback retry
waits for the refreshed source's `available_at` before opening it. The updater
canary's second way remains limited to media 401, 403, and 410 responses.

Cookies are opt-in through `WOTOHA_YTDLP_COOKIES_FILE`. Use only a file the
operator is authorized to use, with an absolute path and owner-only
permissions. Cookie contents are not logged. Wotoha does not bypass provider
access controls.

YouTube, X, SoundCloud, NicoNico, Bandcamp tracks, and Twitch channels and VODs
share the same bounded yt-dlp resolver and provider-specific playback URL
validation. The CLI and Python worker both return extraction metadata and
playback headers; Bandcamp always selects the CLI because the Python worker
environment has no curl_cffi impersonation backend. Bandcamp albums and Twitch
clips remain unsupported. X posts with multiple videos use yt-dlp's first
playable video, and posts without video keep the existing no-media error.
SoundCloud playlist and set URLs use only their first track because extraction
limits playlist items to `1`; `--no-playlist` alone does not limit set URLs.
X titles come from yt-dlp with URLs and line breaks removed. SoundCloud artwork
uses a 500 px variant for recognized `sndcdn.com` artwork paths; default
avatars are omitted. Twitch live titles use yt-dlp's `description`, falling
back to the channel name after removing its `(live) <date>` suffix; artwork
replaces size placeholders and changes a final `-0x0.` on
`static-cdn.jtvnw.net` to `-640x360.`. Bandcamp uses yt-dlp's `track` field for
the displayed title, falling back to removal of one exact `<uploader> - `
prefix from `title`.

NicoNico playback may use yt-dlp's `cookies` info field. It is one flat string
with multiple `name=value` pairs and reserved cookie attributes between them;
Wotoha splits it into individual cookies and retains only valid cookies whose
Domain matches the stream host. The HLS reader accepts child URIs on hosts in
the NicoNico playback policy, keeps Cookie on same-origin requests only, and
refuses cross-origin HTTP redirects. Cookie values are redacted in Debug
output and are not copied into metadata, telemetry, or reconnect state.
Extracted cookies are ignored for all other sites.

Twitch HLS playlists and segments can use a CloudFront hostname only when its
single label is `d` followed by 11–14 lowercase letters or digits. The
exception applies to prepared Twitch playback URLs only. Twitch TS segments
are demuxed to AAC ADTS in the runtime; other HLS segment formats pass through
unchanged. Incomplete TS tails and isolated corrupt packets are ignored, and a
demux-failed segment is skipped; five consecutive demux failures end the
stream. Encrypted TS and unsupported audio end it immediately. Twitch may
deliver about 30 seconds of ads before a live stream; the Bot plays them as
delivered.

Transient extraction connection errors get two retries for SoundCloud, X, and
Bandcamp, and three for NicoNico and Twitch. Site error classification strips
the yt-dlp extractor and media identifier before matching, checks connection
errors before permanent site errors, and recognizes `http error 404` rather
than any bare `404`. YouTube, X, and SoundCloud keep their existing error
classification. NicoNico and Twitch login guidance omits yt-dlp cookie and
username command-line hints. NicoNico maintenance is classified as temporary;
Twitch offline channels use a dedicated not-live failure message. Offline
channels, access restrictions, and other listed permanent errors are not
retried. Expired sources are refreshed immediately before playback using their
existing provider identity and canonical keys.

After a retryable playback-source failure, the Bot can request up to three
fresh sources: immediately, after 0.5 seconds, and after 1.5 seconds. Skip,
disconnect, session replacement, and Bot shutdown cancel a pending retry wait.

The official [yt-dlp documentation](https://github.com/yt-dlp/yt-dlp) describes
upstream behavior.
