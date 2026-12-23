# Development environment

Run the Rust Bot only in Docker. The currently running Bot is production; local development must use a separate Discord Application, Bot token, and data volume. Worker and Web development use their own Node.js tools and local Wrangler bindings.

## Toolchain

- Linux x86_64 is the tested host platform.
- Rust is pinned by rust-toolchain.toml to 1.95.0 with rustfmt, clippy, and the x86_64-unknown-linux-musl target.
- Node.js 22.23.4 matches the Worker/Web CI workflow.
- A C compiler and linker, cmake, and pkg-config are required by native build dependencies.
- Python 3 is used by repository CI checks.
- Docker Engine, Buildx, and Compose are required to run the Bot.

The application uses Rustls for reqwest, Symphonia for audio decoding, and embedded RTEN model assets. A system FFmpeg or system ONNX Runtime is not required for the workspace build.

## Rust workspace

~~~sh
cargo fmt --all -- --check
cargo check --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked --no-deps -- -D warnings
~~~

For the same full checks used by the container workflow, inspect .github/workflows/container.yml. Analysis-lab outputs, test audio, external observations, and corpora belong outside Git.

## Local Worker and D1

Install dependencies and start the integrated local backend:

~~~sh
cd apps/worker
npm ci
npm --prefix ../web ci
cp .dev.vars.example .dev.vars
npm run dev
~~~

The Worker applies migrations to local D1 and serves the integrated static Web build at http://127.0.0.1:8787. Local D1 and Durable Object state are held below ignored Wrangler state. The local development auth values in .dev.vars.example are for local use only.

To run the hot-reload Web server, keep the Worker running and use another terminal:

~~~sh
cd apps/web
npm run dev
~~~

Open http://localhost:4321. Its API and WebSocket proxy defaults to the local Worker. Do not set WOTOHA_LOCAL_API_TARGET to the production origin during normal development.

## Development Bot (Docker)

The active Bot on the Linux host is production. Do not stop it or reuse its token/data directory for development. Invite a separate development Bot only to a test guild.

Build the development image from the repository root:

~~~sh
docker buildx build --platform linux/amd64 --load \
  --build-arg SOURCE_COMMIT="$(git rev-parse HEAD)" \
  --build-arg IMAGE_VERSION=development \
  --tag wotoha-rs:development .
~~~

Configure the local OAuth values in ignored `apps/worker/.dev.vars`. Set `INTERNAL_BOT_TOKEN` to the same development-only value in `.dev.vars` and `.local-bot.env`, and put the dedicated Bot token in `.local-bot.env`. Then start the Compose service:

~~~sh
cd apps/worker
cp .local-bot.env.example .local-bot.env
docker compose --env-file .local-bot.env -f compose.dev-bot.yaml up -d
docker compose --env-file .local-bot.env -f compose.dev-bot.yaml logs -f wotoha-dev
~~~

The Compose file uses the local Worker at `127.0.0.1:8787`, a dedicated Docker volume, and disabled Outbox acknowledgement. Do not run it with the production Bot token.

## Worker checks

~~~sh
cd apps/worker
npm run typecheck
npm test
npm run db:migrate:local
npm run preflight:production
~~~

The production preflight performs a build and Wrangler dry-run. It does not deploy or modify remote Cloudflare resources. Production deployment and remote migrations go through GitHub Actions, not a local development command.

The Bot image runs as UID 10001, uses a read-only root filesystem, and stores persistent data below `/wotoha`.

## Secret and data hygiene

Keep `.dev.vars`, `.local-bot.env`, Worker state, SQLite databases, exports, and credentials out of Git. Do not copy production D1 or Bot data into development as normal setup. Never print secret values or put them in command-line arguments. See [deployment](deployment.md) for the environment boundary and [Docker operations](docker-deploy.md) for production Bot operations.
