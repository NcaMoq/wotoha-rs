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

## Public pages

The home page, the guide and the Q&A page are the pages that search engines list. Their titles, descriptions, dates and share images are in src/lib/public-pages.ts; the head tags, structured data and sitemap.xml are built from that file.

- To add a page, add an entry there and pass it to the ArticlePage layout. Change modified when the visible content changes.
- Put screenshots in src/assets and show them with the Screenshot component, which creates the smaller sizes. Share images keep a fixed address under public.
- npm run build also runs scripts/check-public-pages.mjs. It stops the build when a listed page has a missing title, a broken link or image, or a character that is not in the font subset.
- public/_headers and public/_redirects set the cache times and the permanent redirects to the address with a trailing slash. Unknown addresses get src/pages/404.astro with status 404.

## Persistence and authentication

Likes are saved through the authenticated Worker API in D1, keyed to the signed-in Discord user. Older browser-local Likes may be migrated when their corresponding playback history can be resolved. Theme preference stays in the browser.

Discord session cookies are HttpOnly. State-changing API requests include the session CSRF token. The Discord Activity at /activity/ uses its guild-scoped Activity session and does not use the normal Web login flow inside Discord. See the [Worker guide](../worker/README.md) for local auth setup and [architecture guide](../../docs/architecture.md) for service boundaries.
