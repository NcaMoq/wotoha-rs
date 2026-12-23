# Wotoha Web

Astro + SolidJS frontend for the Wotoha music room. Production static assets are bundled with the Worker and share its origin for API, OAuth, and room communication.

## Local development

Use Node.js 22.23.4. Start the local Worker first by following the [Worker guide](../worker/README.md). Then start Astro:

~~~sh
cd apps/web
npm ci
npm run dev
~~~

Open http://localhost:4321. Astro proxies /api and WebSocket requests to the local Worker at http://127.0.0.1:8787. WOTOHA_LOCAL_API_TARGET can override the proxy target for an explicitly chosen development backend. Keep the default local; do not point normal development at the production Worker.

For an integrated preview that serves the built Web assets and Worker API from one local origin, run npm run dev in apps/worker and open http://127.0.0.1:8787.

## Build and API

~~~sh
npm run build
~~~

The static output is written to dist and included by the Worker deployment. Production uses the current origin; do not set a public API URL or place secrets in the browser bundle.

The Worker contract is [apps/worker/openapi.json](../worker/openapi.json). Web API client code is in src/lib/music-service.ts and the main dashboard is in src/components/MusicDashboard.tsx.

## Persistence and authentication

Likes are saved through the authenticated Worker API in D1, keyed to the signed-in Discord user. Older browser-local Likes may be migrated when their corresponding playback history can be resolved. Theme preference stays in the browser.

Discord session cookies are HttpOnly. State-changing API requests include the session CSRF token. The Discord Activity at /activity/ uses its guild-scoped Activity session and does not use the normal Web login flow inside Discord. See the [Worker guide](../worker/README.md) for local auth setup and [architecture guide](../../docs/architecture.md) for service boundaries.
