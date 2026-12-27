# YouTube extraction

The Bot container ships pinned yt-dlp and Deno executables. yt-dlp runs with
ignore-config so host configuration does not silently change extraction. The
container is immutable at runtime; yt-dlp updates arrive through a new Bot
image.

## Executable selection

The resolver checks these paths in order:

1. Absolute path from `WOTOHA_YTDLP_PATH`, if explicitly configured.
2. `/wotoha/tools/yt-dlp` when its SHA-256 sidecar verifies.
3. The immutable image fallback at `/app/tools/yt-dlp-fallback`.

A missing or invalid managed override rejects that file and uses the image
fallback. The optional Python worker is enabled with
`WOTOHA_YTDLP_BACKEND=python-worker`; the CLI remains the default. The worker
uses pinned packages from the image and has a bounded protocol and pool.

## Updating yt-dlp

Keep the executable and Python worker pins in sync. For a yt-dlp release
update, change these values together:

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

The current Compose file has no yt-dlp updater sidecar: no independent process
changes the executable while the Bot is running, and there is no updater
container to stop. Stop the Bot only when you intend to stop playback:

~~~sh
docker compose stop wotoha
~~~

See [Docker deployment](docker-deploy.md) for the complete host update and
rollback procedure.

## Request behavior

The first extraction pass skips HLS and DASH manifest expansion. Wotoha makes
one bounded full-format retry only when no playable source is returned or
yt-dlp reports that the requested format is unavailable. Authentication, age,
regional, rate-limit, timeout, and other errors do not trigger that retry.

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
