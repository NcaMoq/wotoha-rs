# Wotoha RS — Agent Guide

Last reviewed: 2026-12-15

Read this guide, then inspect the relevant source code and package instructions before changing the repository. Code, configuration, migrations, and GitHub Actions define current behavior; prose is not evidence that a service is deployed or healthy.

## Source of truth

- Rust Bot responsibilities and crate boundaries are in the Cargo workspace and crates.
- Worker routes and runtime behavior are in apps/worker/src; the API contract is apps/worker/openapi.json.
- Web behavior is in apps/web/src.
- D1 schema is the forward-only SQL history in crates/wotoha-telemetry/migrations/d1.
- Local and production Worker bindings are separate in apps/worker/wrangler.toml and apps/worker/wrangler.production.toml.
- CI and delivery behavior is defined by .github/workflows.
- Read architecture, development, and deployment for maintained explanations.

When documentation conflicts with implementation, verify the implementation and update the owning document in the same change.

## Project map

- crates/wotoha-app: application startup and composition.
- crates/wotoha-contracts: shared interfaces and domain-facing contracts.
- crates/wotoha-control: playback and guild control services.
- crates/wotoha-core: playback/session state and core behavior.
- crates/wotoha-media: source resolution and media providers.
- crates/wotoha-runtime: Discord gateway integration and runtime events.
- crates/wotoha-voice: audio playback and voice processing.
- crates/wotoha-telemetry: playback history, SQLite outbox, Recap generation, and local/D1 migrations.
- crates/wotoha-analysis-lab: NeneEngine clean-room research and evaluation. NeneEngine is in development; keep it out of production playback paths unless requested.
- apps/worker: TypeScript Cloudflare Worker, OAuth/API, Static Assets, and GuildRoom Durable Object.
- apps/web: Astro + SolidJS frontend.

The Rust Bot owns live playback and voice state and runs in Docker Compose for both development and production. Bot-side SQLite telemetry is off by default and is enabled with `WOTOHA_TELEMETRY_ENABLED=true`; when enabled it supports Outbox retry and Recap generation. Worker D1 serves durable web data, including Likes. Durable Objects relay live room state and commands; they do not own audio playback state.

The Compose `ytdlp-updater` service uses the same image as the Bot and manages both yt-dlp backends under the persistent `tools/ytdlp` directory. The Bot mounts `tools` read-only; the updater can write only that directory and does not load `runtime.env`. If managed verification or the updater is unavailable, the Bot uses the image-pinned yt-dlp versions.

## Environment and production safety

- Development uses local Wrangler, local D1, and local Durable Object state. Run a development Bot only through Docker Compose with a separate Discord Application and token.
- Production uses the deployed Worker and production D1. The currently running Discord Bot is the production Bot.
- Never use the production Bot token or production data for local development. Keep Bot data directories, bridge tokens, OAuth credentials, and D1 state separate.
- Local Wrangler commands must use local bindings. Do not use remote bindings during development.
- Production Worker deployment goes through .github/workflows/web-deploy.yml on main. Never run a local production Wrangler deploy.
- The main-branch container workflow publishes a GHCR image; it does not update the Linux host. Host rollout is a separate operation described in docs/docker-deploy.md.
- Do not commit, push, deploy, or change production resources unless the user explicitly requests that action. A request to prepare or review a deployment is not authorization to deploy.

## Working rules

- Keep changes focused and preserve Cargo workspace and module boundaries.
- Keep audio processing independent of network, database, and telemetry latency. Never add synchronous DB or HTTP work to audio loops.
- Keep telemetry bounded and privacy-conscious. Do not store message bodies, voice audio/PCM, credentials, or signed media URLs. Keep Discord Snowflakes as strings across JSON and SQL boundaries.
- Add D1 changes as forward-only migrations. Preserve existing local data and migration history. Prefer backward-compatible expand/migrate/contract changes so a Worker deployment can run against both schema versions during rollout.
- Preserve unrelated worktree changes. Never reset, discard, reformat, or overwrite unrelated work.
- Keep secrets in ignored local files or secret stores. Never print or commit token values.
- Preserve the established Web UI when a task asks for backend or data changes; change layout only when requested.
- Update the owning documentation when behavior, configuration, schema, security, or operating procedures change.

## Useful commands

Use the repository-pinned toolchains.

~~~sh
# Rust workspace
cargo fmt --all -- --check
cargo check --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked --no-deps -- -D warnings

# Local Worker and D1
cd apps/worker
npm ci
npm --prefix ../web ci
cp .dev.vars.example .dev.vars
npm run dev
npm run typecheck
npm test

# Web-only development, after the local Worker is available
cd apps/web
npm ci
npm run dev

# Production configuration check only; this does not deploy
cd apps/worker
npm run preflight:production
~~~

The Node version used by CI is 22.23.4. Rust is pinned by rust-toolchain.toml. Do not treat a local build or dry-run as a production deployment.

## Keeping this guide current

Update this file when package responsibilities, data flow, security boundaries, local setup, or deployment rules change. Review it at least monthly against the workspace, package scripts, migrations, and workflows. Change Last reviewed only after that review.
