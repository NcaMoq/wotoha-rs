# WOTOHA Web

The Astro + SolidJS front end for Wotoha RS. It is a static, room-first music dashboard prototype with local sample data for search, favourites, playback controls, and the queue.

## Run locally

```sh
cd apps/web
npm install
npm run dev
```

Create a production build with `npm run build`; serve that output with `npm run preview`.

## Structure

- `src/pages/index.astro` provides the document shell.
- `src/components/MusicDashboard.tsx` is the interactive Solid island.
- `src/data/catalog.ts` contains placeholder music data and artwork keys.
- `src/lib/music-service.ts` defines the typed UI boundary for a future bot service.

The current Rust bot exposes Discord playback commands and control contracts, but no authenticated web API. The dashboard therefore uses local demo state and does not assume API routes or connect to Discord yet. When a web service is added, implement `MusicService` as the transport adapter and keep bot credentials on the server; never expose a bot token to the browser.
