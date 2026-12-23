# WOTOHA Web

Astro + SolidJS frontend for Wotoha. It keeps the existing music room layout and loads the signed-in Discord user, bot-enabled servers, playback history, room state, and Server Recap from the Worker API.

## Run locally

Use Node.js 22.23.4 or newer. Start the local Workers backend and dedicated development Bot using the instructions in [`../worker/README.md`](../worker/README.md), then run:

```sh
cd apps/web
npm ci
npm run dev
```

Open `http://localhost:4321`. In local dev and preview, Astro proxies `/api` (including WebSockets) to `http://127.0.0.1:8787`; LAN clients therefore only need to reach the web port. Set `WOTOHA_LOCAL_API_TARGET` to change Astro's server-side proxy target. The production build is bundled as Workers Static Assets and served by the same Worker as the API. Leave `PUBLIC_WOTOHA_API_URL` unset for production so the browser uses the current origin; never put secrets in this public build variable.

To point local pages such as `/activity/` at the production Worker, put `WOTOHA_LOCAL_API_TARGET=https://wotoha.ncamoq.com` in the ignored `apps/web/.env.local` and restart Astro. API and WebSocket requests are proxied server-side. This does not enable a signed-in local UI: production OAuth callbacks return to `wotoha.ncamoq.com` and its secure session cookie is bound to that hostname. Use the deployed site for authenticated controls until a separate local callback flow is configured.

The Discord sign-in button starts OAuth at `/api/auth/discord`. The callback returns to the configured `WEB_ORIGIN`; use the same hostname for the frontend and OAuth flow so the browser retains the session cookie. In local development, both `localhost` and `127.0.0.1` frontend origins are accepted by the Worker.

Create a static production artifact with `npm run build`; it outputs `dist/`. `apps/worker` bundles this directory with its Worker deployment. For an integrated local preview that serves these assets and the API from the same host, run `npm run dev:integrated` in `apps/worker` and open `http://127.0.0.1:8787`.

## Connected behavior

- Discord identity and bot-enabled servers come from the authenticated Worker API.
- Room state updates arrive over the guild WebSocket; the UI refreshes the current snapshot and reconnects after a disconnect. Home shows the connected voice members and circular requester avatars; the Worker resolves profiles only for IDs present in that room snapshot.
- Playback history and the available Server Recap are loaded for the selected server.
- Home, Discover, Likes, Replay, and Servers use separate URLs (`/`, `/discover/`, `/likes/`, `/replay/`, and `/servers/?guild_id=…`). Server URLs can be shared; the recipient must be signed in and have access to a server where Wotoha is installed. Browser Back/Forward follows section and server navigation, and direct loads/reloads restore the URL's page.
- The shared-session screen is available at `/activity/` and is intentionally omitted from the sidebar. In Discord it initializes the Embedded App SDK, binds to the launching guild/channel, and uses a short-lived guild-scoped Activity token, so it does not require a Wotoha web login. It requests only Discord's `identify` scope: an existing grant is attempted silently first, and Discord's own consent UI appears only if the user has not granted it yet. Opening `/activity/` in a normal browser continues to use the regular Wotoha web session. The Activity polls room state because its requests use a scoped bearer token rather than the browser login WebSocket.
- Sections and cards fade and slide into view as they enter the main scroll area, including when the operating system's reduced-motion preference is enabled.
- Home Replay aggregates the signed-in user's listening and request history across all guilds, including their most-played server; its share image uses the user's Discord avatar.
- Music provider labels use canonical brand casing in cards, the player, the queue, and Likes (for example, `SoundCloud` and `YouTube`); stored provider IDs remain unchanged.
- The Top listeners panel displays the top three requesters by playback count as `Plays`, including measured and estimated loop replay rows. The count identifies who requested tracks, not who was in voice chat; historical logs cannot reconstruct listeners.
- Queue buttons submit the recorded `source_url`; entries without a safe page URL cannot be queued from history.
- Server playback history cards show the requester's circular Discord avatar beside the artist line when a requester was recorded; the Worker returns an avatar URL without exposing requester IDs to ordinary guild members.
- Home's `プレイ中` heading has a URL add button. It submits HTTP(S) media URLs to the authenticated Worker queue API, trying the user's bot-enabled servers in order to find the guild where they are currently in voice. The Bot resolves their voice channel from its Discord Gateway cache and joins it if it is not already connected; it will not move from another active voice channel. The Bot validates whether the provider URL is playable.
- Skip, loop, and shuffle are sent to the Bot with the current room revision and CSRF token; playback controls require the signed-in user to be in the Bot's voice channel.
- Likes and theme preference remain local to the browser.
- Pause/resume and previous-track controls are visibly retained but disabled because the backend does not expose those operations yet.

No Bot credential is included in the browser bundle. OAuth session cookies are HttpOnly; state-changing requests include the session CSRF token.
