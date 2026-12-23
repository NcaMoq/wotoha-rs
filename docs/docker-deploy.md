# Bot Docker deployment

This is the production runbook for the Linux/amd64 Discord Bot. The currently running Bot is production. Do not use its Discord token, data directory, or volume for development.

GitHub Actions builds and publishes a digest-addressed image to GHCR after checks pass. Publishing the image does not restart the production host. Host rollout is a separate operation.

## First setup

Create the Compose and runtime environment files:

~~~sh
cp .env.example .env
cp runtime.env.example runtime.env
chmod 0600 runtime.env
~~~

Set DISCORD_TOKEN in runtime.env. Set WOTOHA_IMAGE_REF to the full GHCR digest published by the container workflow. Initialize the persistent data directory and run the offline check:

~~~sh
export WOTOHA_IMAGE_REF=ghcr.io/ncamoq/wotoha-rs@sha256:<image-digest>
sudo bash deploy/prepare-docker-data.sh "\${WOTOHA_DATA_DIR:-./data}" ./runtime.env

docker run --rm --read-only --tmpfs /tmp:rw,exec,mode=1777 \
  --mount "type=bind,source=\${WOTOHA_DATA_DIR:-./data},destination=/wotoha" \
  --cap-drop=ALL --security-opt=no-new-privileges:true \
  "\${WOTOHA_IMAGE_REF}" --self-check
~~~

Start or update the service:

~~~sh
docker compose pull
docker compose up -d
docker compose logs --since=5m wotoha
~~~

Keep runtime.env out of Git. The service has no published inbound port; Discord and media connections are outbound.

## Data and security

The host data directory is mounted at /wotoha and is the persistent boundary for Bot data, telemetry, reconnect state, cache, and optional tool overrides. Keep it across image upgrades. The container runs as UID 10001 with a read-only root filesystem, dropped capabilities, and no-new-privileges.

Set Docker log rotation on the host. Logs use stdout/stderr by default. The image does not update its application binary.

For the optional verified yt-dlp override, see [YouTube extraction](youtube-extraction.md). Do not put signed media URLs or provider credentials in the data directory manually.

## Upgrade and rollback

1. Confirm the new image digest was published by the successful container workflow.
2. Update WOTOHA_IMAGE_REF in .env to the new digest.
3. Run docker compose pull and docker compose up -d.
4. Check container startup logs, Discord Gateway connection, and expected guild presence.

To roll back, restore the previous digest in .env and repeat the pull/up commands. Keep the data directory unchanged.

Do not run the old native systemd service alongside the container. For migration from a legacy install, see [ubuntu-deploy.md](ubuntu-deploy.md).
