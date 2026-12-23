# Development environment

Use this guide for local Rust, Worker, Web, and optional development Bot work. Local Worker bindings and D1 are separate from production. The currently running Bot is the production Bot and must not be used for local work.

## Toolchain

- Linux x86_64 is the tested host platform.
- Rust is pinned by rust-toolchain.toml to 1.95.0 with rustfmt, clippy, and the x86_64-unknown-linux-musl target.
- Node.js 22.23.4 matches the Worker/Web CI workflow.
- A C compiler and linker, cmake, and pkg-config are required by native build dependencies.
- Python 3 is used by repository CI checks.
- Docker Engine, Buildx, and Compose are needed only for container parity and Bot host work.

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

## Dedicated development Bot

The active Bot on the Linux host is production. Never stop, replace, or reuse its token/data directory as part of development. A local Bot must use a separate Discord Application/Bot invited only to a test guild.

Configure the local OAuth/bridge values in ignored apps/worker/.dev.vars and put the dedicated token in ignored apps/worker/.local-bot.env. The runner checks the local Worker and rejects the ambient production Discord token:

~~~sh
cd apps/worker
npm run bot:local -- --check
npm run bot:local
~~~

It connects only to http://127.0.0.1:8787, uses sync target local-dev, leaves Outbox acknowledgement off, and isolates Bot data below apps/worker/.wrangler/local-bot-data.

For a separate Linux development container, follow apps/worker/compose.dev-bot.yaml and use a dedicated data volume. Never use the production Bot token for simultaneous Bot instances.

## Worker checks

~~~sh
cd apps/worker
npm run typecheck
npm test
npm run db:migrate:local
npm run preflight:production
~~~

The production preflight performs a build and Wrangler dry-run. It does not deploy or modify remote Cloudflare resources. Production deployment and remote migrations go through GitHub Actions, not a local development command.

## Container parity

Build a local Linux/amd64 image without publishing:

~~~sh
docker buildx build --platform linux/amd64 --load \
  --build-arg SOURCE_COMMIT="$(git rev-parse HEAD)" \
  --build-arg IMAGE_VERSION=local \
  --tag wotoha-local:dev .
~~~

Run the offline check with isolated writable data:

~~~sh
docker run --rm --read-only --tmpfs /tmp:rw,exec,mode=1777 \
  --mount type=tmpfs,destination=/wotoha,tmpfs-mode=0777 \
  --cap-drop=ALL --security-opt=no-new-privileges:true \
  wotoha-local:dev --self-check
~~~

The production image runs as UID 10001, uses a read-only root filesystem, and stores persistent data below /wotoha.

## Secret and data hygiene

Keep .dev.vars, .local-bot.env, Worker state, SQLite databases, exports, and credentials out of Git. Do not copy production D1 or Bot data into development as normal setup. Never print secret values or put them in command-line arguments. See docs/deployment.md for the environment boundary and docs/docker-deploy.md for production Bot operations.
