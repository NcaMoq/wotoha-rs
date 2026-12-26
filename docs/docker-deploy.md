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
telemetry, reconnect state, cache, and optional tool overrides. Keep it across
image upgrades. The container runs as UID 10001 with a read-only root filesystem,
dropped capabilities, and no-new-privileges. The Compose service sends logs to
Docker's `json-file` driver and configures rotation with `max-size: 10m` and
`max-file: "5"`. The Bot writes logs to stdout/stderr by default.

Playback telemetry is off by default. To collect it, set
`WOTOHA_TELEMETRY_ENABLED=true` in `runtime.env`; the Bot then creates or opens
`telemetry.sqlite3` and records playback and per-listener data. Valid Cloudflare
bridge settings also enable syncing those records to the configured Worker D1.
See [Privacy](../PRIVACY.md) for the data description and limitations.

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

The image contains pinned yt-dlp and Deno executables. There is no yt-dlp
updater sidecar in the current Compose configuration. Updating yt-dlp means
updating its pins, publishing a new image through GitHub Actions, then applying
that image digest as above. The Bot image is immutable after it starts.

There is no updater sidecar to stop. Stop the Bot service only when stopping
the Bot itself:

~~~sh
docker compose stop wotoha
~~~

See [YouTube extraction](youtube-extraction.md) for executable selection and
the yt-dlp update path.
