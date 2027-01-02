# Bot Docker deployment

The production Bot runs as a Docker Compose service. The container workflow is
the only release path: pushes to `main` and `v*` tags publish a digest-addressed
image to GHCR. Publishing an image does not update the host. The currently
running Bot is production; do not reuse its token or data directory for
development.

## First setup

Create the Compose and runtime environment files:

~~~sh
cp .env.example .env
cp runtime.env.example runtime.env
chmod 0600 runtime.env
~~~

Set `DISCORD_TOKEN` in `runtime.env` and either `WOTOHA_IMAGE_REF` in `.env` to
a published GHCR image digest or `WOTOHA_IMAGE_TAG` to an image tag. If both
image settings are set, `WOTOHA_IMAGE_REF` takes precedence. Initialize the
persistent data directory and run the offline check:

~~~sh
export WOTOHA_IMAGE_REF=ghcr.io/ncamoq/wotoha-rs@sha256:<image-digest>
sudo bash deploy/prepare-docker-data.sh "${WOTOHA_DATA_DIR:-./data}" ./runtime.env

docker run --rm --read-only --tmpfs /tmp:rw,exec,mode=1777 \
  --mount "type=bind,source=${WOTOHA_DATA_DIR:-./data},destination=/wotoha" \
  --cap-drop=ALL --security-opt=no-new-privileges:true \
  "${WOTOHA_IMAGE_REF}" --self-check
~~~

Start the service:

~~~sh
docker compose pull wotoha
docker compose up -d --no-deps wotoha
docker compose logs --since=5m wotoha
~~~

Keep `runtime.env` out of Git. The service publishes no inbound ports; Discord
and media connections are outbound.

## Data and security

The host data directory is mounted at `/wotoha` and stores Bot data, optional
telemetry, reconnect state, cache, and the managed yt-dlp versions under
`tools/ytdlp`. Keep it across image upgrades. The Bot runs as UID 10001 with a
read-only root filesystem, dropped capabilities, and no-new-privileges. It
mounts `tools` read-only. The updater uses the same image and digest, mounts
only `tools` writable, and does not receive `runtime.env` or see the rest of
the data directory. Both services have bounded `/tmp` storage and rotated
stdout/stderr logs.

Playback telemetry is off by default. To collect it, set
`WOTOHA_TELEMETRY_ENABLED=true` in `runtime.env`; the Bot then creates or opens
`telemetry.sqlite3` and records playback and per-listener data. Valid Cloudflare
bridge settings also enable syncing those records to the configured Worker D1.
See [Privacy](../PRIVACY.md) for the data description and limitations.

Public session history is independently off by default. Configure
`WOTOHA_SESSION_HISTORY_URL` and `WOTOHA_SESSION_HISTORY_TOKEN` in `runtime.env`
to enable it; use the dedicated Worker `SESSION_HISTORY_TOKEN` (at least 32
characters). `WOTOHA_SESSION_HISTORY_PUBLIC_URL` is optional and defaults to the
Worker origin. The Bot writes `session-history.json` next to
`reconnect.json` and uploads a session when its queue becomes idle. History
links are public to anyone who has the URL and do not expire. Operators remove
a public page by deleting its D1 `session_histories` row using the ID in the
`/s/{id}` URL. See [Privacy](../PRIVACY.md).

## Update and rollback

After the container workflow publishes a digest, record the current digest for
rollback and set `WOTOHA_IMAGE_REF` in `.env` to the new digest. To apply it to
the host immediately:

~~~sh
docker compose pull wotoha
docker compose up -d --no-deps wotoha
docker compose ps wotoha
docker compose logs --since=5m wotoha
~~~

To roll back, restore the previous digest in `.env` and run the same commands.
Keep the data directory unchanged.

The updater installs both the CLI and Python zipapp after checking the official
release signature, both hashes, and a two-backend playback canary. It does not
restart the Bot. Run an update immediately or inspect the current, previous,
and held versions with:

~~~sh
docker compose run --rm --no-deps ytdlp-updater once
docker compose run --rm --no-deps ytdlp-updater status
~~~

Roll back to the previous verified version with:

~~~sh
docker compose run --rm --no-deps ytdlp-updater rollback
docker compose run --rm --no-deps ytdlp-updater status
~~~

Rollback holds the rejected version against reinstall. When no previous
distinct version exists, rollback removes `current`; the Bot then uses the
image version. Network failures log the asset name, curl exit code, and HTTP
status without printing the release URL. The updater retries after 15 minutes
up to three times in a row, then returns to its configured interval. To turn
off network checks, set `WOTOHA_YTDLP_UPDATE_ENABLED=false`
in `.env` and recreate or restart the updater service. The other updater
settings are `WOTOHA_YTDLP_UPDATE_CHANNEL` (`nightly` or `stable`) and
`WOTOHA_YTDLP_UPDATE_INTERVAL_SECONDS` (default `21600`, minimum `3600`).
Keep the Bot and updater on the same image digest. A missing updater or invalid
managed install only means the Bot uses the image version. The Bot can still
be started independently with `docker compose up -d --no-deps wotoha`.

For each check, release metadata requests use five curl retries and release
asset downloads use eight. Both retry all errors after one second and retain
their existing 30-second and 180-second total time limits respectively. The
updater stops its curl child on SIGTERM and removes the incomplete update.

See [YouTube extraction](youtube-extraction.md) for backend selection, update
behavior, and canary details.
