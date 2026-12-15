# Wotoha RS — Agent Guide

Last reviewed: 2026-12-14

This file is the repository-wide guide for coding agents. Read it before making
changes, then read the relevant package documentation and inspect the current
implementation. Repository state takes precedence over assumptions in this
summary.

## Project map

- `crates/wotoha-app`: application startup and composition.
- `crates/wotoha-contracts`: shared interfaces and domain-facing contracts.
- `crates/wotoha-control`: playback and guild control services.
- `crates/wotoha-core`: playback/session state and core behavior.
- `crates/wotoha-media`: source resolution and media providers.
- `crates/wotoha-runtime`: Discord gateway integration and runtime events.
- `crates/wotoha-voice`: audio playback and voice processing.
- `crates/wotoha-telemetry`: playback history, SQLite outbox, recap generation,
  import/export, and local/D1 SQL migrations.
- `crates/wotoha-analysis-lab`: isolated analysis research tools; keep its
  experiments out of production playback paths unless explicitly requested.
- `apps/worker`: TypeScript Cloudflare Worker API/authentication, Workers Static
  Assets deployment, and `GuildRoom` Durable Object. Its README is the source
  for local backend and the single production deployment setup.
- `apps/web`: Astro + SolidJS frontend. It builds static assets bundled with
  the Worker; its README describes local UI development and the same-origin
  production connection.
- `docs/`: [`architecture.md`](docs/architecture.md) shows the current system
  boundaries and data paths; other files cover development, deployment, and
  research procedures.

The Rust Bot owns live playback and voice state. The local-first web backend
uses Workers for HTTP APIs and authentication, D1 for durable records, and a
Durable Object for real-time room state and command relay. The Worker also
serves the Astro static build so production UI and API share one origin.
Telemetry is collected on the Bot side and persisted through the local SQLite
outbox before it is synchronized. Recap aggregation belongs on the on-prem side.
Confirm these boundaries in the code before changing them.

Some top-level product documentation may lag behind the current web/backend
integration. When sources disagree, inspect the implementation and the
subproject README; update user-facing documentation when behavior changes.

## Working rules

- Keep changes focused and preserve the existing Cargo workspace and module
  boundaries. Avoid broad refactors unless the task requires them.
- Keep audio processing independent of network, database, and telemetry
  latency. Do not add synchronous database or HTTP work to audio loops.
- Keep telemetry bounded and privacy-conscious. Do not store message bodies,
  voice audio/PCM, credentials, or signed media URLs. Keep Discord Snowflake
  identifiers as strings across JSON and SQL boundaries.
- Add D1 schema changes as forward-only migrations under
  `crates/wotoha-telemetry/migrations/d1`; preserve existing local data and
  migration history. Local Wrangler work must use `--local` unless the user
  explicitly requests a remote operation.
- Keep secrets in ignored local files or secret stores. Never print, commit, or
  place tokens in browser code, logs, examples, or generated artifacts.
- Preserve unrelated worktree changes. Do not reset, discard, reformat, or
  overwrite changes outside the requested scope.
- Do not commit, push, deploy, or alter production resources unless the user
  explicitly requests that action.
- Deploy the production Worker only through the GitHub Actions workflow
  [`.github/workflows/web-deploy.yml`](.github/workflows/web-deploy.yml) on
  `main`. Never run a local `wrangler deploy` against production. For a
  redeploy without source changes, use `workflow_dispatch` on `main` with
  `import_local_d1=false`, then verify the `validate` and `deploy-production`
  jobs succeeded. Enable local D1 snapshot import only when explicitly
  requested.
- Preserve the established Web UI when a task asks for backend or data changes;
  change layout only when requested.
- Update the relevant README, API contract, migration notes, or examples when a
  change alters behavior, configuration, data shape, or operating procedures.

## Useful commands

Run commands from the relevant package directory and use the repository-pinned
toolchain where available.

```sh
# Rust workspace
cargo fmt --all -- --check
cargo check --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked --no-deps -- -D warnings

# Local Workers backend (Node.js 22.12+)
cd apps/worker
npm ci
npm run dev
npm run dev:integrated  # serve built Astro assets and API on one local Worker origin
npm run typecheck
npm test

# Deployment checks only; no Cloudflare resource is changed by these commands
npm run preflight:production

# Web frontend (Node.js 22+)
cd apps/web
npm ci
npm run dev
npm run build
```

For host packages, container parity, deployment, or OAuth details, use
`docs/development.md`, `docs/docker-deploy.md`, and `apps/worker/README.md`.
Do not infer that a local run is a production deployment.

## Keeping this guide current

Treat this file as maintained project documentation:

1. Update it in the same change when package responsibilities, data flow,
   security boundaries, local setup, or key commands change.
2. At least once per month, review the project map and useful commands against
   the Cargo workspace, package scripts, migrations, and subproject READMEs.
   The first agent doing repository work after a month boundary should perform
   this review before finishing its task.
3. Change `Last reviewed` only after checking the file against those sources;
   do not advance the date as a routine edit.
4. Keep details here short and link to the maintained source document instead
   of copying long procedures that would drift independently.
