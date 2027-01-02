# Environment and deployment workflow

This guide defines how development and production are separated and how a code change reaches each production service. For [Worker setup](../apps/worker/README.md), see its package guide. For [Bot host operations](docker-deploy.md), see the Docker runbook.

## Environments

Use two environments for now. A shared remote staging environment is not required.

| Area | Development | Production |
| --- | --- | --- |
| Web backend | Local Wrangler Worker | Cloudflare Worker wotoha-web |
| D1 | Local Wrangler D1 named wotoha-local | Cloudflare D1 named wotoha-production |
| Durable Object | Local Wrangler state | Production Worker namespace |
| Discord Bot | Docker Compose with a dedicated development Discord Application and Bot | Docker Compose with the production Bot |
| Bot data | Separate ignored Docker volume | Existing production data directory |
| Credentials | Local .dev.vars and .local-bot.env | GitHub production Environment and production Bot host |
| Public origin | Localhost or developer LAN | https://wotoha.ncamoq.com |

Development never reads or writes production D1. Do not copy production data into local D1 as a routine setup step. If a production read is needed for diagnosis, use a separately reviewed, read-only operation and keep any export outside Git.

The production Worker and production Bot use the production bridge credential. The development Bot uses its own Bot token and a different bridge credential, connects only to local Worker, and writes to its own data directory. Session-history uploads use the separate `SESSION_HISTORY_TOKEN` credential. Never run both processes with the same Discord Bot token.

Bot playback telemetry is off by default. Set `WOTOHA_TELEMETRY_ENABLED=true` in the Bot's runtime environment to record playback and per-listener data. Cloudflare sync also requires valid bridge settings; the live room bridge remains available when telemetry is disabled. The development Bot Compose file enables telemetry for its isolated data volume. See [Privacy](../PRIVACY.md) for the data description.

Public session history is independently off unless `WOTOHA_SESSION_HISTORY_URL` and `WOTOHA_SESSION_HISTORY_TOKEN` are valid. `WOTOHA_SESSION_HISTORY_PUBLIC_URL` is optional and defaults to the Worker origin. Uploads use the separate `SESSION_HISTORY_TOKEN`; history does not depend on playback telemetry. Session links are public and do not expire. To remove one page, take the opaque ID from the `/s/{id}` URL and run this SQL against that environment's D1 database:

```sql
DELETE FROM session_histories WHERE id = 'ID_FROM_THE_SESSION_URL';
```

If the Bot still has that ended session in its local `session-history.json`, remove that local record as well so it cannot publish the row again.

## Data ownership

- The Bot's in-memory session is authoritative for current playback, voice occupancy, and queue state.
- When `WOTOHA_TELEMETRY_ENABLED=true`, Bot-side SQLite records playback and per-listener data, maintains retryable Outbox data, and supplies input for on-prem Recap generation. Telemetry is off by default; enabling it is an operator choice.
- Production D1 is the web-facing store for synced playback/listening history, published Recaps, Likes, guild settings, and Worker-owned records.
- Public session history is stored in the `session_histories` D1 table with no guild identifier. Its opaque `/s/{id}` URL is the access control; the page is public, login-free, and has no expiry.
- Local D1 is isolated from production. Existing local data may include migrated history, so preserve it unless its contents have been reviewed and cleanup is explicitly requested. Use synthetic data for new tests.
- D1 schema history is shared source code under crates/wotoha-telemetry/migrations/d1. Each environment applies those migrations to its own database.

Do not describe a one-time database import as the ongoing source of truth. The optional local D1 snapshot import in web-deploy.yml is a manual migration path; leave it disabled for normal deploys.

## Development workflow

1. Start the local Worker and local D1 by following apps/worker/README.md.
2. Run the Web dev server if UI hot reload is needed.
3. Start the dedicated development Bot in Docker Compose only after local Worker is ready and its separate token is configured.
4. Verify playback, Worker API, D1 writes, and Bot-to-Worker sync using development resources only.
5. Keep production Bot process, token, data volume, and production D1 untouched.

Wrangler local mode is the default. Production commands require an explicit remote target or production configuration and must not be used from the normal development flow.

## Change-to-deployment flow

~~~text
Issue or request
  -> inspect current code, worktree, AGENTS.md, and package docs
  -> create a focused branch and implement the change
  -> run checks for affected packages and update their owning docs
  -> commit and push only when requested
  -> open or update pull request
  -> GitHub Actions validation succeeds
  -> merge to main
       -> Web/Worker: production D1 migration, Worker deploy, OAuth smoke check
       -> Rust Bot: validated container published to GHCR by digest
  -> apply the selected Bot image digest to the production Linux host
  -> verify production logs and service behavior; retain the previous digest for rollback
~~~

A request to prepare a deployment does not authorize a production rollout. Do not bypass GitHub Actions with local production Wrangler commands.

## GitHub Actions

### Web and Worker

.github/workflows/web-deploy.yml:

- Pull requests run Worker typecheck, Web build, local D1 migrations, and Worker tests. Pull requests do not deploy.
- A push to main that changes configured Worker/Web/migration/workflow paths runs validation, production preflight, production D1 migrations, Worker deployment, and a parked-mode smoke check for the canonical host.
- workflow_dispatch can redeploy main. Keep import_local_d1 false for routine deployments.
- The manual local-D1 snapshot import input is reserved for an explicitly reviewed, one-time data migration. It must not be used for normal code deployment.

The GitHub production Environment requires these secrets:

- CLOUDFLARE_API_TOKEN
- INTERNAL_BOT_TOKEN
- SESSION_HISTORY_TOKEN (at least 32 characters; separate from INTERNAL_BOT_TOKEN)
- DISCORD_CLIENT_SECRET
- SESSION_ENCRYPTION_KEY
- DISCORD_BOT_TOKEN

DISCORD_CLIENT_ID and public origins are non-secret configuration. SESSION_ENCRYPTION_KEY must be 32 random bytes encoded as base64url. Production keeps `WEB_APP_ENABLED=false`; only the root intro page, public session pages, and the session-history upload route remain available. Secret values must never be placed in source, build artifacts, logs, or chat. The workflow writes a temporary secret file and removes it at job end.

The Worker deploy applies D1 migrations before deploying the Worker code. Keep each migration backward compatible with the currently deployed code and the new code. Prefer additive schema changes followed by a later cleanup migration. Do not rely on destructive rollback of a production D1 migration.

### Rust Bot container

.github/workflows/container.yml runs quality checks and image smoke tests on pull requests. On a push to main, it publishes a source-correlated image and digest to GHCR after those checks. Version tags also publish a versioned image. This is artifact publication only; it does not update the production host.

The production host uses a digest-pinned WOTOHA_IMAGE_REF. Apply a published digest using docs/docker-deploy.md. Verify container logs and Discord connection, and retain the previous digest to roll back.

### General CI

.github/workflows/ci.yml runs Rust workspace checks on pull requests and pushes to main. A merge should proceed only after required checks for the changed components pass.

## Production verification and recovery

- Confirm the relevant GitHub Actions run completed successfully.
- For Worker changes, open https://wotoha.ncamoq.com, confirm the login flow and affected API/UI behavior, and inspect the deployment job's OAuth smoke result.
- For Bot changes, confirm the selected image digest, container status, startup logs, Discord Gateway connection, and expected guild presence.
- Roll back Bot code by restoring the prior image digest as documented in docs/docker-deploy.md.
- Roll back Worker code through a reviewed revert and the GitHub deployment workflow. For D1 changes, make a forward corrective migration; do not assume the old Worker can run against a destructive schema rollback.

## Before adding a staging environment

Add a remote staging Worker and D1 only when local integration testing cannot cover a requirement or when multiple developers need a shared pre-production backend. Give staging separate Worker name, D1 database, Discord Application/Bot, bridge token, OAuth redirect URI, and GitHub Environment. Never point staging bindings at production D1.
