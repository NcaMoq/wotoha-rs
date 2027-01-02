# System architecture

Reviewed against the workspace, Worker/Web source, database migrations, and GitHub Actions on 2026-12-15.

## Runtime boundaries

~~~mermaid
flowchart LR
  subgraph Production["Production"]
    Browser["Browser or Discord Activity"]
    Worker["Cloudflare Worker\nStatic Web, OAuth, API"]
    Room["GuildRoom Durable Object\nLive room relay"]
    ProdD1[("Production D1")]
    ProdBot["Production Rust Bot\nDocker Compose on Linux"]
    ProdSQLite[("Bot SQLite\ntelemetry and Outbox")]
    Browser -->|"same-origin HTTP and WebSocket"| Worker
    Worker -->|"room binding"| Room
    Worker -->|"durable web data"| ProdD1
    ProdBot <-->|"outbound WebSocket bridge"| Room
    ProdBot -.->|"telemetry when WOTOHA_TELEMETRY_ENABLED=true"| ProdSQLite
    ProdBot -.->|"telemetry sync when bridge is enabled"| Worker
  end

  subgraph Development["Development"]
    DevBrowser["Browser"]
    DevWorker["Local Wrangler Worker"]
    DevRoom["Local Durable Object state"]
    DevD1[("Local D1")]
    DevBot["Development Rust Bot\nDocker Compose"]
    DevSQLite[("Isolated Bot data")]
    DevBrowser -->|"localhost"| DevWorker
    DevWorker --> DevRoom
    DevWorker --> DevD1
    DevBot <-->|"localhost bridge"| DevRoom
    DevBot -.->|"telemetry enabled in development Compose"| DevSQLite
    DevBot -.->|"telemetry sync"| DevWorker
  end

  Discord["Discord Gateway, OAuth, and Voice"]
  Media["Public media providers"]
  ProdBot <-->|"Gateway and voice"| Discord
  DevBot <-->|"test guild only"| Discord
  ProdBot <-->|"metadata and audio"| Media
  DevBot <-->|"metadata and audio"| Media
~~~

Production and development use separate Worker configuration, D1, Durable Object state, bridge credentials, and Bot data volumes. The Rust Bot runs in Docker Compose in both environments. The currently running Discord Bot is production; a development Bot must use a dedicated Discord Application and token.

## State and data ownership

| Data | Authority or durable location | Purpose |
| --- | --- | --- |
| Current playback, queue, and voice occupancy | Rust Bot memory | Live playback control |
| Playback and per-listener records, retry state, and Recap input | Bot-side SQLite when telemetry is enabled | Telemetry collection, Outbox retry, on-prem Recap generation |
| Public session-history snapshots | Bot-side `session-history.json`, then Worker D1 | Bounded playback summary, uploaded after the queue becomes idle |
| Public session-history page | Worker `GET /s/{id}` backed by D1 | Login-free, non-expiring link known only to people given the URL |
| Synced history, Recap documents, Likes, guild settings, and Worker records | D1 for that environment | Web API persistence and retrieval |
| Live room snapshot and command relay | GuildRoom Durable Object | Browser state updates and Bot command routing |
| Web interface | Astro static build served by Worker Static Assets | Same-origin production UI and API |

D1 is never used as the live audio state authority. Telemetry and D1 synchronization do not block playback. Local development data is isolated from production. Preserve any existing local history; use synthetic data for new tests.

## Playback control path

1. The browser sends an authenticated request to the Worker. Session, guild access, CSRF, and request shape are validated.
2. The Worker routes the command to the guild's Durable Object.
3. The Durable Object relays it over the Bot's outbound WebSocket.
4. The Rust Bot rechecks current playback state and voice permissions before acting.
5. The Bot reports the result and updated snapshot through the Durable Object.

Browser WebSockets receive room state. Playback commands use the HTTP API. External seek is not exposed.

Live playback observes source reads at the demuxer boundary so a read failure that Songbird reports as a normal end can be distinguished from a completed track. Seekable tracks resume from the interrupted source position within bounded retry and progress limits; if recovery is unavailable, the Bot advances and sends one red player-panel notice. A resumed section remains part of the same playback history entry.

## Telemetry and Recap path

Playback telemetry is disabled by default. Set `WOTOHA_TELEMETRY_ENABLED=true` in the Bot environment to record playback and per-listener data. Valid Cloudflare bridge settings also sync telemetry; the live room bridge works independently. The development Compose file enables telemetry for its isolated Bot. See [Privacy](../PRIVACY.md) for what the Bot processes and records.

Session history is a separate optional recorder and remains available when telemetry is off. The Bot keeps bounded state beside `reconnect.json`, writes it outside the audio path, and sends versioned revisions to the Worker only at queue idle/session end. D1 stores no guild, user, or member identity. `/s/{id}` pages are public, login-free, and non-expiring; the opaque URL is the only access control.

1. When enabled, Rust playback lifecycle events are collected outside the audio processing loop and persisted in Bot-side SQLite.
2. When Cloudflare bridge settings are also valid, the Bot sync worker sends bounded batches to the environment's Worker endpoint. The live guild state and remote command bridge works independently of telemetry.
3. The Worker idempotently records playback and listening data in that environment's D1.
4. The on-prem Recap process generates Recap data from Bot-side SQLite and publishes the result through the Worker API.

Production Bot traffic goes to production Worker and D1. Development Bot traffic goes only to local Worker and local D1. The production database is not a seed source for local development.

## Delivery path

- Pull requests run checks and local D1 integration tests. They do not deploy production.
- A qualifying main push runs the Web and Worker workflow, which validates the build, applies production D1 migrations, deploys the Worker, and checks the OAuth origin.
- The Rust container workflow publishes an image digest after its quality checks. Publishing does not restart the production Bot host; applying the image is a separate operation.

The exact process is maintained in docs/deployment.md.

## Main packages

- Rust Bot and Worker bridge: crates/wotoha-app
- Playback control and state: crates/wotoha-control and crates/wotoha-core
- Media providers and voice processing: crates/wotoha-media and crates/wotoha-voice
- Telemetry and migrations: crates/wotoha-telemetry
- Worker API and Durable Object: apps/worker/src
- Web API client and interface: apps/web/src

The media crate routes YouTube, X, SoundCloud, NicoNico, Bandcamp tracks, and
Twitch channels and VODs through its shared bounded yt-dlp backend. Provider
identity and public page URLs remain stable for caches and telemetry, and
prepared stream URLs continue through provider-specific HTTPS host policies
before playback. Bandcamp always uses the bundled CLI because the Python worker
environment does not include curl_cffi. NicoNico's flat cookie string is
split into individual domain-scoped cookies. HLS child hosts must pass the
NicoNico playback policy, and cookies are sent only to same-origin children.
Twitch playback also accepts one-label CloudFront distribution hosts matching
`d` plus 11–14 lowercase letters or digits; that exception is limited to
Twitch playback and does not apply to runtime redirects. The runtime demuxes
AAC from Twitch MPEG-TS segments before Symphonia receives them. Twitch places
about 30 seconds of ads before a live stream, and the Bot plays those ads as
delivered. NicoNico and Twitch get three retries for transient extraction
failures; SoundCloud, X, and Bandcamp get two. Retryable playback-source
failures can trigger up to three fresh-source attempts, with waits cancellable
by skip, disconnect, session replacement, and Bot shutdown.

The Docker Compose `ytdlp-updater` service verifies and canary-checks both the
yt-dlp CLI and Python zipapp before atomically switching the managed current
version. It shares only `/wotoha/tools` with the Bot; the Bot mounts that path
read-only. If the updater or managed version is unavailable, the media resolver
uses the yt-dlp version bundled in the image. Its curl requests retry all
errors after one second: release metadata gets five retries and release assets
get eight, within their existing total time limits.

Use apps/worker/openapi.json as the HTTP API contract and the SQL migration directory as the D1 schema history.
