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
runs the Bot's two-backend canary before changing `current`. It retains
`current` and `previous`; older version directories are cleaned after a
successful update. The Bot mounts this directory read-only, while only the
updater can write it.

If release metadata or an artifact download fails, the updater logs the asset
name, curl exit code, and HTTP status without printing a URL. It retries after
15 minutes up to three consecutive times, then returns to the configured
interval.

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

Cookies are opt-in through `WOTOHA_YTDLP_COOKIES_FILE`. Use only a file the
operator is authorized to use, with an absolute path and owner-only
permissions. Cookie contents are not logged. Wotoha does not bypass provider
access controls.

YouTube, X, and SoundCloud share the same bounded yt-dlp CLI/Python-worker
resolver and playback URL validation. X posts with multiple videos use yt-dlp's
first playable video, and posts without video keep the existing no-media error.
SoundCloud playlist and set URLs use only their first track because extraction
limits playlist items to `1`; `--no-playlist` alone does not limit set URLs.
X titles come from yt-dlp with URLs and line breaks removed. SoundCloud artwork
uses a 500 px variant for recognized `sndcdn.com` artwork paths; default
avatars are omitted.

After a retryable playback-source failure, the Bot can request up to three
fresh sources: immediately, after 0.5 seconds, and after 1.5 seconds. Skip,
disconnect, session replacement, and Bot shutdown cancel a pending retry wait.

The official [yt-dlp documentation](https://github.com/yt-dlp/yt-dlp) describes
upstream behavior.
