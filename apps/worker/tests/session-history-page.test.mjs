import assert from "node:assert/strict";
import test from "node:test";

import {
  DEFAULT_MARBLE_PALETTE,
  paletteArtworkSource,
  paletteFromPixels,
  renderSessionHistoryPage,
  sessionHistoryNotFound,
} from "../src/session-history-page.ts";

const WIDTH = 48;
const HEIGHT = 48;

function solidPixels(red, green, blue) {
  const pixels = new Uint8ClampedArray(WIDTH * HEIGHT * 4);
  for (let offset = 0; offset < pixels.length; offset += 4) {
    pixels[offset] = red;
    pixels[offset + 1] = green;
    pixels[offset + 2] = blue;
    pixels[offset + 3] = 255;
  }
  return pixels;
}

function paintRect(pixels, x, y, width, height, [red, green, blue]) {
  for (let row = y; row < y + height; row += 1) {
    for (let column = x; column < x + width; column += 1) {
      const offset = (row * WIDTH + column) * 4;
      pixels[offset] = red;
      pixels[offset + 1] = green;
      pixels[offset + 2] = blue;
      pixels[offset + 3] = 255;
    }
  }
}

function hueOf(hex) {
  const red = Number.parseInt(hex.slice(1, 3), 16) / 255;
  const green = Number.parseInt(hex.slice(3, 5), 16) / 255;
  const blue = Number.parseInt(hex.slice(5, 7), 16) / 255;
  const maximum = Math.max(red, green, blue);
  const minimum = Math.min(red, green, blue);
  const delta = maximum - minimum;
  if (delta === 0) return null;
  let hue;
  if (maximum === red) hue = 60 * (((green - blue) / delta) % 6);
  else if (maximum === green) hue = 60 * ((blue - red) / delta + 2);
  else hue = 60 * ((red - green) / delta + 4);
  return hue < 0 ? hue + 360 : hue;
}

function relativeLuminance(hex) {
  const channels = [1, 3, 5].map((offset) => Number.parseInt(hex.slice(offset, offset + 2), 16) / 255);
  const linear = channels.map((channel) => channel <= 0.04045
    ? channel / 12.92
    : ((channel + 0.055) / 1.055) ** 2.4);
  return 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2];
}

function entry(title, artworkUrl) {
  return {
    title,
    artist: null,
    provider_id: "test",
    page_url: null,
    artwork_url: artworkUrl,
    duration_ms: null,
    started_at_ms: 1_735_689_600_000,
    play_count: 1,
    played_ms: 10_000,
  };
}

async function render(entries, { createdAtMs = 1_735_689_600_000, playedMs = 10_000, playCount = entries.length } = {}) {
  return renderSessionHistoryPage(new Request("https://wotoha.example/s/test"), {
    schema_version: 1,
    revision: 1,
    created_at_ms: createdAtMs,
    updated_at_ms: createdAtMs + playedMs,
    total_played_ms: playedMs,
    play_count: playCount,
    dropped_count: 0,
    entries,
  });
}

test("session history page links the shared favicon and apple touch icon", async () => {
  const historyHtml = await (await render([entry("Track", null)])).text();

  assert.match(historyHtml, /<link rel="icon" type="image\/png" sizes="96x96" href="\/favicon-96\.png" \/>/u);
  assert.match(historyHtml, /<link rel="apple-touch-icon" href="\/apple-touch-icon\.png" \/>/u);
});

test("session history not-found page links the shared favicon and apple touch icon", async () => {
  const html = await (await sessionHistoryNotFound(
    new Request("https://wotoha.example/s/missing"),
  )).text();

  assert.match(html, /<link rel="icon" type="image\/png" sizes="96x96" href="\/favicon-96\.png" \/>/u);
  assert.match(html, /<link rel="apple-touch-icon" href="\/apple-touch-icon\.png" \/>/u);
});

test("palette groups a mostly gray cover and its purple area by weighted hue", () => {
  const pixels = solidPixels(140, 140, 140);
  paintRect(pixels, 4, 4, 10, 10, [128, 64, 192]);

  const palette = paletteFromPixels(pixels, WIDTH, HEIGHT);

  assert.ok(palette[0] !== DEFAULT_MARBLE_PALETTE[0]);
  assert.ok(hueOf(palette[1]) >= 260 && hueOf(palette[1]) <= 290);
  assert.equal(palette[2], palette[0]);
});

test("palette ignores black letterbox bars", () => {
  const pixels = solidPixels(0, 0, 0);
  paintRect(pixels, 0, 8, WIDTH, 32, [32, 96, 220]);

  const palette = paletteFromPixels(pixels, WIDTH, HEIGHT);

  assert.equal(palette[0], palette[1]);
  assert.equal(palette[1], palette[2]);
  assert.ok(hueOf(palette[0]) >= 210 && hueOf(palette[0]) <= 235);
});

test("palette keeps defaults when there are no colored pixels", () => {
  assert.deepEqual(paletteFromPixels(solidPixels(160, 160, 160), WIDTH, HEIGHT), DEFAULT_MARBLE_PALETTE);
  assert.deepEqual(paletteFromPixels(solidPixels(0, 0, 0), WIDTH, HEIGHT), DEFAULT_MARBLE_PALETTE);
});

test("bright colors are limited to the white-text luminance ceiling", () => {
  const palette = paletteFromPixels(solidPixels(255, 255, 0), WIDTH, HEIGHT);

  assert.ok(relativeLuminance(palette[0]) <= 0.161);
});

test("only the first listed track with artwork gets the sampling marker", async () => {
  const cases = [
    { entries: [entry("first", "https://cover.example/one.jpg"), entry("second", "https://cover.example/two.jpg")], expected: [true, false] },
    { entries: [entry("first", null), entry("second", "https://cover.example/two.jpg")], expected: [false, true] },
    { entries: [entry("first", null), entry("second", null)], expected: [false, false] },
  ];

  for (const { entries, expected } of cases) {
    const html = await (await render(entries)).text();
    const rows = html.match(/<li class="track-row">[\s\S]*?<\/li>/gu) ?? [];
    assert.deepEqual(
      rows.map((row) => row.includes("data-marble-source")),
      expected,
    );
    const markedImages = html.match(/<img\b[^>]*\bdata-marble-source(?=[="\s>])/gu) ?? [];
    assert.equal(markedImages.length, expected.filter(Boolean).length);
  }
});

test("YouTube palette sources use the CORS-enabled medium thumbnail", () => {
  const cases = [
    [
      "https://i.ytimg.com/vi_webp/abcdefghijk/hqdefault.webp",
      "https://i.ytimg.com/vi/abcdefghijk/mqdefault.jpg",
    ],
    [
      "https://i.ytimg.com/vi/abcdefghijk/hqdefault.jpg?width=480&cache=1#cover",
      "https://i.ytimg.com/vi/abcdefghijk/mqdefault.jpg",
    ],
    [
      "https://img.youtube.com/vi/abcdefghijk/hqdefault.jpg",
      "https://img.youtube.com/vi/abcdefghijk/hqdefault.jpg",
    ],
    [
      "https://i.ytimg.com/vi/abcdefghij/hqdefault.jpg",
      "https://i.ytimg.com/vi/abcdefghij/hqdefault.jpg",
    ],
    [
      "https://cover.example/cover.jpg?size=large",
      "https://cover.example/cover.jpg?size=large",
    ],
  ];

  for (const [source, expected] of cases) {
    assert.equal(paletteArtworkSource(source), expected);
  }
});

test("rendering maps only the first artwork source and keeps visible artwork URLs", async () => {
  const visibleYoutubeUrl = "https://i.ytimg.com/vi_webp/abcdefghijk/hqdefault.webp?width=480&cache=1#cover";
  const html = await (await render([
    entry("YouTube", visibleYoutubeUrl),
    entry("Other art", "https://cover.example/cover.jpg?size=large&format=jpg"),
  ])).text();
  const rows = html.match(/<li class="track-row">[\s\S]*?<\/li>/gu) ?? [];
  const firstImage = rows[0]?.match(/<img\b[^>]*>/u)?.[0] ?? "";
  const secondImage = rows[1]?.match(/<img\b[^>]*>/u)?.[0] ?? "";

  assert.match(firstImage, /data-marble-source="https:\/\/i\.ytimg\.com\/vi\/abcdefghijk\/mqdefault\.jpg"/u);
  assert.match(firstImage, /src="https:\/\/i\.ytimg\.com\/vi_webp\/abcdefghijk\/hqdefault\.webp\?width=480&amp;cache=1#cover"/u);
  assert.match(secondImage, /src="https:\/\/cover\.example\/cover\.jpg\?size=large&amp;format=jpg"/u);
  assert.doesNotMatch(secondImage, /data-marble-source/u);
});

test("session date shares a flexible line with the summary below the heading", async () => {
  const html = await (await render(
    [entry("Track", null)],
    { createdAtMs: Date.UTC(2027, 0, 1, 15), playedMs: 7 * 60_000, playCount: 3 },
  )).text();
  const header = html.match(/<header class="page-header">[\s\S]*?<\/header>/u)?.[0] ?? "";

  assert.match(header, /<a class="brand" href="\/">/u);
  assert.doesNotMatch(header, /session-date|<time\b/u);
  assert.match(
    html,
    /<h1>セッション履歴<\/h1><p class="page-summary-line"><time class="session-date" datetime="2027-01-02T00:00:00\+09:00">2027年1月2日<\/time> <span class="summary">3曲を7分再生しました<\/span><\/p>/u,
  );

  const styles = html.match(/<style nonce="[^"]+">([\s\S]*?)<\/style>/u)?.[1] ?? "";
  assert.match(styles, /\.page-summary-line \{[^}]*flex-wrap: wrap;[^}]*column-gap: 14px; row-gap: 2px;/u);
  assert.match(styles, /\.session-date \{[^}]*white-space: nowrap;/u);
  assert.match(styles, /\.summary \{ min-width: 0; flex: 1 1 auto; margin: 8px 0 0;/u);
  assert.match(styles, /\.page-summary-line \.summary \{ margin: 0; \}/u);
});

test("inline palette sampling uses the shared function, nonce, and unchanged CSP", async () => {
  const response = await render([entry("first", "https://cover.example/one.jpg")]);
  const html = await response.text();
  const styleNonce = html.match(/<style nonce="([^"]+)">/u)?.[1];
  const scriptMatch = html.match(/<script nonce="([^"]+)">([\s\S]*?)<\/script>/u);
  assert.ok(styleNonce);
  assert.ok(scriptMatch);
  assert.equal(scriptMatch[1], styleNonce);

  const csp = response.headers.get("content-security-policy");
  assert.equal(
    csp,
    "default-src 'none'; img-src 'self' https:; style-src 'nonce-" + styleNonce + "'; script-src 'nonce-" + styleNonce + "'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none'",
  );
  const script = scriptMatch[2];
  assert.ok(script.includes(paletteFromPixels.toString()));
  assert.match(script, /image\.crossOrigin = "anonymous"/u);
  assert.match(script, /image\.referrerPolicy = "no-referrer"/u);
  assert.match(script, /image\.decode\(\)/u);
  assert.match(script, /catch \{\}/u);
  assert.doesNotMatch(script, /console\./u);
  assert.doesNotMatch(paletteFromPixels.toString(), /\b__name\b/u);
});

test("marble gradients use registered colors with reduced-motion support", async () => {
  const html = await (await render([entry("first", null)])).text();
  const styles = html.match(/<style nonce="[^"]+">([\s\S]*?)<\/style>/u)?.[1] ?? "";

  for (const [name, color] of [
    ["--marble-a", "#36506b"],
    ["--marble-b", "#53596a"],
    ["--marble-c", "#755d64"],
  ]) {
    assert.match(styles, new RegExp(`@property ${name} \\{[^}]*initial-value: ${color};`, "u"));
    assert.match(styles, new RegExp(`var\\(${name}\\)`, "u"));
  }
  assert.match(styles, /--marble-a 2s cubic-bezier\(\.22, 1, \.36, 1\)/u);
  assert.match(styles, /@media \(prefers-reduced-motion: reduce\) \{[^}]*transition: none;/u);
});
