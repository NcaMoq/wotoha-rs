# YouTube extraction

Wotoha uses the pinned yt-dlp executable for YouTube metadata and playback-source resolution. The production container includes a pinned Deno runtime for yt-dlp's JavaScript challenge path. yt-dlp runs with ignore-config so host configuration does not silently change extraction.

## Executable selection

The resolver checks these paths in order:

1. Absolute path from WOTOHA_YTDLP_PATH, if explicitly configured.
2. /wotoha/tools/yt-dlp when its SHA-256 sidecar verifies.
3. The immutable image fallback at /app/tools/yt-dlp-fallback.
4. The compatibility fallback at /opt/wotoha/bin/yt-dlp when present.

A missing or invalid managed sidecar rejects that override and uses the image fallback. The container image does not update itself.

## Request behavior

The first extraction pass skips HLS and DASH manifest expansion. Wotoha makes one bounded full-format retry only when no playable source is returned or yt-dlp reports that the requested format is unavailable. Authentication, age, regional, rate-limit, timeout, and other errors do not trigger that retry.

Cookies are opt-in through WOTOHA_YTDLP_COOKIES_FILE. Use only a file the operator is authorized to use, with an absolute path and owner-only permissions. Cookie contents are not logged. Wotoha does not bypass provider access controls.

## Optional Python worker

WOTOHA_YTDLP_BACKEND=python-worker enables an opt-in resident Python worker. The default remains the CLI. The worker uses the pinned package from the production image, checks its expected version, bounds its protocol, and has a bounded pool. It is an optimization experiment and does not change the default backend.

See [Docker deployment](docker-deploy.md) for the production image layout and the official [yt-dlp documentation](https://github.com/yt-dlp/yt-dlp) for upstream behavior.
