# Worker development

This package contains the TypeScript Cloudflare Worker, OAuth/API handlers, the GuildRoom Durable Object, and the static asset binding for the Web application.

See the [deployment guide](../../docs/deployment.md) for production policy and environment boundaries. The current Worker and production D1 are separate from the local development Worker and D1.

## Local setup

Use Node.js 22.23.4, matching GitHub Actions.

~~~sh
cd apps/worker
npm ci
npm --prefix ../web ci
cp .dev.vars.example .dev.vars
npm run dev
~~~

The local command applies D1 migrations with local mode, builds the Web static output, and starts Wrangler on http://127.0.0.1:8787. It does not deploy or connect to production D1.

The Astro development server is optional. Start it in a second terminal after the Worker is running:

~~~sh
cd apps/web
npm run dev
~~~

Open http://localhost:4321. Astro proxies API and WebSocket requests to the local Worker. The integrated Worker/Web build is served at http://127.0.0.1:8787.

The example .dev.vars enables local development authentication. Keep it local and do not use production values. Local D1 and Durable Object state are stored under ignored Wrangler state in this package. Schema migrations are shared with production and live under crates/wotoha-telemetry/migrations/d1.

## Local Discord OAuth

To test Discord OAuth locally, configure the dedicated development Discord Application values in .dev.vars:

- DISCORD_CLIENT_ID
- DISCORD_CLIENT_SECRET
- SESSION_ENCRYPTION_KEY
- DISCORD_REDIRECT_URI=http://localhost:8787/api/auth/discord/callback

Register the callback URI exactly in the development Discord Application. Use a separate application and Bot from production. The session key must be a random 32-byte value encoded as base64url. Never put secret values in Git, issue comments, logs, or browser code.

## Development Bot (Docker)

The currently running Discord Bot is production. Never reuse its token or data for development. Run the development Bot only in the Compose service, with a separate test Bot and bridge token.

Build the image from the repository root, configure `.dev.vars` for the local Worker, and set the same development-only `INTERNAL_BOT_TOKEN` in `.dev.vars` and `.local-bot.env`. Set `LOCAL_DISCORD_BOT_TOKEN` in `.local-bot.env`:

~~~sh
docker buildx build --platform linux/amd64 --load \
  --build-arg SOURCE_COMMIT="$(git rev-parse HEAD)" \
  --build-arg IMAGE_VERSION=development \
  --tag wotoha-rs:development .

cd apps/worker
cp .local-bot.env.example .local-bot.env
docker compose --env-file .local-bot.env -f compose.dev-bot.yaml up -d
~~~

The service connects only to the local Worker at `127.0.0.1:8787`, uses a dedicated Docker volume, and keeps Outbox acknowledgement disabled.

The development Compose service explicitly sets `WOTOHA_TELEMETRY_ENABLED=true` so local playback and per-listener events are recorded in its isolated data volume and synced to local D1. Bot telemetry is otherwise off by default; deployments enable it by setting `WOTOHA_TELEMETRY_ENABLED=true` in the Bot environment. See [Privacy](../../PRIVACY.md) for the data description.

Session history is separate from telemetry. The development Worker example has a dedicated `SESSION_HISTORY_TOKEN`; use that same local-only token as `WOTOHA_SESSION_HISTORY_TOKEN` for the Bot. Set `WOTOHA_SESSION_HISTORY_URL` to the local Worker origin; `WOTOHA_SESSION_HISTORY_PUBLIC_URL` is optional and defaults to it. Empty or invalid required settings leave recording off. Local session uploads are stored in local D1 table `session_histories`, and the public page is available at `/s/{id}` without login or expiry.

## Commands

~~~sh
npm run typecheck
npm test
npm run db:migrate:local
npm run build:web
npm run preflight:production
~~~

The production preflight builds the Web assets and performs configuration and Wrangler dry-run checks. It does not deploy or modify Cloudflare resources. Do not run production D1 commands from the local development flow.

## API and data

The machine-readable HTTP API contract is openapi.json. Worker implementation is in src/index.ts and the Durable Object is in src/durable-room.ts.

The D1 schema is maintained as forward-only SQL migrations in [crates/wotoha-telemetry/migrations/d1](../../crates/wotoha-telemetry/migrations/d1). Local development applies them to local D1. Production applies them through the Web and Worker GitHub Actions deployment workflow.

Production D1 stores synced playback and listening history, public session histories, Recap documents, Likes, guild settings, sessions, and Worker-owned records. When Bot telemetry is enabled, Bot-side SQLite is the source for local telemetry collection, retryable Outbox state, and on-prem Recap generation. D1 is not the real-time playback state store. Production sets `WEB_APP_ENABLED=false`; `/api/*` and other old application routes are parked while `/`, `/s/{id}`, and the authenticated internal history upload remain available.

## Production configuration

The production Worker uses the canonical origin https://wotoha.ncamoq.com and the Worker name wotoha-web. Production OAuth callback is https://wotoha.ncamoq.com/api/auth/discord/callback. These values are configured in wrangler.production.toml.

Production deploys must go through [.github/workflows/web-deploy.yml](../../.github/workflows/web-deploy.yml). The workflow reads secrets from the GitHub production Environment. See the [deployment guide](../../docs/deployment.md) for required secret names, validation order, D1 migration behavior, and rollback policy.
