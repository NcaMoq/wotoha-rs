export interface SessionHistoryEntry {
  title: string;
  artist: string | null;
  provider_id: string;
  page_url: string | null;
  artwork_url: string | null;
  duration_ms: number | null;
  started_at_ms: number;
  play_count: number;
  played_ms: number;
}

export interface SessionHistoryPayload {
  schema_version: number;
  revision: number;
  created_at_ms: number;
  updated_at_ms: number;
  total_played_ms: number;
  play_count: number;
  dropped_count: number;
  entries: SessionHistoryEntry[];
}

export type MarblePalette = readonly [string, string, string];

export const DEFAULT_MARBLE_PALETTE: MarblePalette = ["#36506b", "#53596a", "#755d64"];

export function paletteArtworkSource(artworkUrl: string): string {
  try {
    const url = new URL(artworkUrl);
    if (url.host !== "i.ytimg.com") return artworkUrl;
    const match = url.pathname.match(/^\/vi(?:_webp)?\/([A-Za-z0-9_-]{11})\/[^/]+$/u);
    return match ? `https://i.ytimg.com/vi/${match[1]}/mqdefault.jpg` : artworkUrl;
  } catch {
    return artworkUrl;
  }
}

export function paletteFromPixels(
  data: Uint8ClampedArray,
  width: number,
  height: number,
): MarblePalette {
  const binWeights = new Array<number>(13).fill(0);
  const redSums = new Array<number>(13).fill(0);
  const greenSums = new Array<number>(13).fill(0);
  const blueSums = new Array<number>(13).fill(0);
  let hasColoredPixel = false;
  const pixelCount = Math.min(width * height, Math.floor(data.length / 4));

  for (let pixel = 0; pixel < pixelCount; pixel += 1) {
    const offset = pixel * 4;
    const red = (data[offset] ?? 0) / 255;
    const green = (data[offset + 1] ?? 0) / 255;
    const blue = (data[offset + 2] ?? 0) / 255;
    const maximum = Math.max(red, green, blue);
    if (maximum * 255 < 30) continue;

    const minimum = Math.min(red, green, blue);
    const delta = maximum - minimum;
    const saturation = maximum === 0 ? 0 : delta / maximum;
    let bin = 12;
    let weight = 0.06;
    if (saturation >= 0.15) {
      let hue = 0;
      if (delta > 0) {
        if (maximum === red) hue = 60 * (((green - blue) / delta) % 6);
        else if (maximum === green) hue = 60 * ((blue - red) / delta + 2);
        else hue = 60 * ((red - green) / delta + 4);
      }
      if (hue < 0) hue += 360;
      bin = Math.min(11, Math.floor(hue / 30));
      weight = saturation * maximum;
      hasColoredPixel = true;
    }

    binWeights[bin] = (binWeights[bin] ?? 0) + weight;
    redSums[bin] = (redSums[bin] ?? 0) + red * weight;
    greenSums[bin] = (greenSums[bin] ?? 0) + green * weight;
    blueSums[bin] = (blueSums[bin] ?? 0) + blue * weight;
  }

  if (!hasColoredPixel) return ["#36506b", "#53596a", "#755d64"];

  const rankedBins: number[] = [];
  for (let bin = 0; bin < 13; bin += 1) {
    if ((binWeights[bin] ?? 0) <= 0) continue;
    let position = rankedBins.length;
    while (
      position > 0 &&
      (binWeights[bin] ?? 0) > (binWeights[rankedBins[position - 1]!] ?? 0)
    ) {
      position -= 1;
    }
    rankedBins.splice(position, 0, bin);
  }

  const colors: string[] = [];
  for (let index = 0; index < 3; index += 1) {
    const bin = rankedBins[index] ?? rankedBins[0]!;
    const weight = binWeights[bin] ?? 0;
    const red = (redSums[bin] ?? 0) / weight;
    const green = (greenSums[bin] ?? 0) / weight;
    const blue = (blueSums[bin] ?? 0) / weight;
    const maximum = Math.max(red, green, blue);
    const minimum = Math.min(red, green, blue);
    const delta = maximum - minimum;
    let hue = 0;
    if (delta > 0) {
      if (maximum === red) hue = 60 * (((green - blue) / delta) % 6);
      else if (maximum === green) hue = 60 * ((blue - red) / delta + 2);
      else hue = 60 * ((red - green) / delta + 4);
    }
    if (hue < 0) hue += 360;

    const originalLightness = (maximum + minimum) / 2;
    const originalSaturation = delta === 0
      ? 0
      : delta / (1 - Math.abs(2 * originalLightness - 1));
    const adjustedSaturation = Math.min(0.84, originalSaturation * 1.1);
    const lightness = Math.min(0.68, Math.max(0.1, 0.42 + (originalLightness - 0.42) * 1.08));
    const chroma = (1 - Math.abs(2 * lightness - 1)) * adjustedSaturation;
    const secondary = chroma * (1 - Math.abs((hue / 60) % 2 - 1));
    const lightnessOffset = lightness - chroma / 2;
    let adjustedRed = 0;
    let adjustedGreen = 0;
    let adjustedBlue = 0;
    if (hue < 60) {
      adjustedRed = chroma;
      adjustedGreen = secondary;
    } else if (hue < 120) {
      adjustedRed = secondary;
      adjustedGreen = chroma;
    } else if (hue < 180) {
      adjustedGreen = chroma;
      adjustedBlue = secondary;
    } else if (hue < 240) {
      adjustedGreen = secondary;
      adjustedBlue = chroma;
    } else if (hue < 300) {
      adjustedRed = secondary;
      adjustedBlue = chroma;
    } else {
      adjustedRed = chroma;
      adjustedBlue = secondary;
    }
    adjustedRed += lightnessOffset;
    adjustedGreen += lightnessOffset;
    adjustedBlue += lightnessOffset;

    let linearRed = adjustedRed <= 0.04045
      ? adjustedRed / 12.92
      : ((adjustedRed + 0.055) / 1.055) ** 2.4;
    let linearGreen = adjustedGreen <= 0.04045
      ? adjustedGreen / 12.92
      : ((adjustedGreen + 0.055) / 1.055) ** 2.4;
    let linearBlue = adjustedBlue <= 0.04045
      ? adjustedBlue / 12.92
      : ((adjustedBlue + 0.055) / 1.055) ** 2.4;
    const luminance = 0.2126 * linearRed + 0.7152 * linearGreen + 0.0722 * linearBlue;
    const luminanceScale = luminance > 0.16 ? 0.16 / luminance : 1;
    linearRed *= luminanceScale;
    linearGreen *= luminanceScale;
    linearBlue *= luminanceScale;
    adjustedRed = linearRed <= 0.0031308
      ? linearRed * 12.92
      : 1.055 * linearRed ** (1 / 2.4) - 0.055;
    adjustedGreen = linearGreen <= 0.0031308
      ? linearGreen * 12.92
      : 1.055 * linearGreen ** (1 / 2.4) - 0.055;
    adjustedBlue = linearBlue <= 0.0031308
      ? linearBlue * 12.92
      : 1.055 * linearBlue ** (1 / 2.4) - 0.055;

    const redHex = Math.round(Math.min(1, Math.max(0, adjustedRed)) * 255)
      .toString(16)
      .padStart(2, "0");
    const greenHex = Math.round(Math.min(1, Math.max(0, adjustedGreen)) * 255)
      .toString(16)
      .padStart(2, "0");
    const blueHex = Math.round(Math.min(1, Math.max(0, adjustedBlue)) * 255)
      .toString(16)
      .padStart(2, "0");
    colors.push("#" + redHex + greenHex + blueHex);
  }

  return [colors[0]!, colors[1]!, colors[2]!];
}

const PAGE_STYLES = [
  "@property --marble-a { syntax: '<color>'; inherits: true; initial-value: #36506b; }",
  "@property --marble-b { syntax: '<color>'; inherits: true; initial-value: #53596a; }",
  "@property --marble-c { syntax: '<color>'; inherits: true; initial-value: #755d64; }",
  ":root { color-scheme: dark; font-family: Inter, 'Noto Sans JP', system-ui, -apple-system, sans-serif; background: #53596a; color: #fff; }",
  "* { box-sizing: border-box; }",
  "html, body { min-height: 100%; margin: 0; background: #53596a; }",
  "body { overflow-x: clip; }",
  ".session-history-page { position: relative; isolation: isolate; width: 100%; min-height: 100svh; overflow-x: clip; padding: 20px clamp(16px, 4vw, 54px) 22px; color: #fff; background: transparent; transition: --marble-a 2s cubic-bezier(.22, 1, .36, 1), --marble-b 2s cubic-bezier(.22, 1, .36, 1), --marble-c 2s cubic-bezier(.22, 1, .36, 1); }",
  ".session-history-page::before { position: fixed; z-index: -1; inset: -14%; background: radial-gradient(ellipse at 18% 22%, var(--marble-a) 0%, transparent 46%), radial-gradient(ellipse at 82% 18%, var(--marble-b) 0%, transparent 48%), radial-gradient(ellipse at 64% 86%, var(--marble-c) 0%, transparent 48%), conic-gradient(from 145deg at 52% 48%, var(--marble-a) 0deg, var(--marble-b) 130deg, var(--marble-c) 250deg, var(--marble-a) 360deg); background-size: 125% 135%, 130% 120%, 120% 130%, 112% 112%; background-position: 0% 0%, 100% 10%, 90% 100%, 50% 50%; background-repeat: no-repeat; content: ''; filter: blur(48px); opacity: 1; pointer-events: none; animation: activity-marble-drift 26s ease-in-out infinite alternate; }",
  ".session-history-page::after { position: fixed; z-index: -1; inset: -18%; background: radial-gradient(ellipse at 28% 72%, var(--marble-b) 0%, transparent 42%), radial-gradient(ellipse at 76% 32%, var(--marble-c) 0%, transparent 44%), radial-gradient(ellipse at 52% 16%, var(--marble-a) 0%, transparent 40%); background-size: 145% 125%, 130% 150%, 140% 120%; background-position: 100% 0%, 0% 100%, 65% 35%; background-repeat: no-repeat; content: ''; filter: blur(72px); opacity: .32; pointer-events: none; animation: activity-marble-flow 34s ease-in-out infinite alternate; }",
  ".session-history-content { width: min(100%, 1080px); min-width: 0; margin: 0 auto; }",
  ".page-header { display: flex; min-height: 42px; align-items: center; }",
  ".brand { display: inline-flex; min-width: 0; flex: 0 1 auto; align-items: center; gap: 10px; color: #fff; font-size: 16px; font-weight: 760; letter-spacing: .02em; text-decoration: none; }",
  ".brand:hover, .brand:focus-visible { text-decoration: none; }",
  ".brand:focus-visible { outline: 2px solid rgba(255, 255, 255, .9); outline-offset: 4px; border-radius: 3px; }",
  ".brand-icon { display: block; width: 40px; height: 40px; flex: 0 0 auto; border-radius: 10px; object-fit: cover; }",
  ".page-summary-line { display: flex; min-width: 0; flex-wrap: wrap; align-items: baseline; column-gap: 14px; row-gap: 2px; margin: 8px 0 0; }",
  ".session-date { flex: 0 0 auto; margin: 0; color: rgba(255, 255, 255, .88); font-size: 14px; font-variant-numeric: tabular-nums; white-space: nowrap; }",
  ".page-intro { margin: clamp(40px, 7vh, 76px) 0 25px; }",
  ".page-intro h1 { margin: 0; color: #fff; font-size: 28px; font-weight: 740; line-height: 1.25; letter-spacing: -.035em; }",
  ".summary { min-width: 0; flex: 1 1 auto; margin: 8px 0 0; color: rgba(255, 255, 255, .88); font-size: 14px; line-height: 1.55; overflow-wrap: anywhere; }",
  ".page-summary-line .summary { margin: 0; }",
  ".track-list { margin: 0; padding: 0; list-style: none; }",
  ".track-row { display: grid; min-width: 0; grid-template-columns: 20px 48px minmax(0, 1fr) 134px; align-items: center; column-gap: 16px; padding: 14px 0; border-bottom: 1px solid rgba(255, 255, 255, .2); }",
  ".track-row:last-child { border-bottom: 0; }",
  ".track-number { color: rgba(255, 255, 255, .84); font-size: 13px; font-variant-numeric: tabular-nums; text-align: left; }",
  ".track-list--many .track-row { grid-template-columns: 34px 48px minmax(0, 1fr) 134px; }",
  ".track-list--many .track-number { text-align: right; }",
  ".track-artwork { position: relative; display: block; width: 48px; height: 48px; flex: 0 0 auto; overflow: hidden; border-radius: 11px; background: #a3b2b8; }",
  ".track-art-placeholder { position: absolute; inset: 0; display: grid; place-items: center; color: #fff; background: #a3b2b8; }",
  ".track-art-placeholder svg { display: block; width: 23px; height: 23px; fill: none; stroke: currentColor; stroke-width: 2; stroke-linecap: round; stroke-linejoin: round; }",
  ".track-artwork img { position: absolute; z-index: 1; inset: 0; display: block; width: 100%; height: 100%; object-fit: cover; }",
  ".track-artwork img[hidden] { display: none !important; }",
  ".youtube-art { transform: scale(1.34); }",
  ".track-copy { min-width: 0; }",
  ".track-title { display: -webkit-box; max-height: 2.56em; margin: 0; overflow: hidden; color: #fff; font-size: 15px; font-weight: 650; line-height: 1.28; overflow-wrap: anywhere; text-overflow: ellipsis; -webkit-box-orient: vertical; -webkit-line-clamp: 2; line-clamp: 2; }",
  ".track-title a { color: inherit; text-decoration: none; }",
  ".track-title a:hover, .track-title a:focus-visible { text-decoration: underline; text-underline-offset: 3px; }",
  ".track-title:has(a:focus-visible) { outline: 2px solid rgba(255, 255, 255, .92); outline-offset: 3px; border-radius: 2px; }",
  ".track-artist { min-width: 0; margin: 4px 0 0; overflow: hidden; color: rgba(255, 255, 255, .84); font-size: 13px; line-height: 1.35; text-overflow: ellipsis; white-space: nowrap; }",
  ".track-meta { display: grid; min-width: 0; grid-template-columns: 48px 76px; align-items: center; column-gap: 10px; color: rgba(255, 255, 255, .88); font-size: 13px; font-variant-numeric: tabular-nums; }",
  ".track-repeat, .track-duration { min-width: 0; text-align: right; white-space: nowrap; }",
  ".dropped-count { margin: 18px 0 0; color: rgba(255, 255, 255, .84); font-size: 13px; }",
  "@keyframes activity-marble-drift { 0% { background-position: 0% 0%, 100% 10%, 90% 100%, 50% 50%; transform: translate3d(-10%, -8%, 0) rotate(-9deg) scale(1.16); } 50% { background-position: 100% 85%, 0% 100%, 10% 0%, 54% 46%; transform: translate3d(9%, 6%, 0) rotate(8deg) scale(1.27); } 100% { background-position: 18% 100%, 100% 82%, 0% 18%, 46% 56%; transform: translate3d(-7%, 10%, 0) rotate(-6deg) scale(1.19); } }",
  "@keyframes activity-marble-flow { 0% { background-position: 100% 0%, 0% 100%, 65% 35%; transform: translate3d(9%, -7%, 0) rotate(8deg) scale(1.08); } 48% { background-position: 0% 100%, 100% 0%, 20% 80%; transform: translate3d(-8%, 7%, 0) rotate(-11deg) scale(1.2); } 100% { background-position: 78% 18%, 18% 82%, 100% 22%; transform: translate3d(6%, 10%, 0) rotate(6deg) scale(1.13); } }",
  "@media (max-width: 600px) { .track-row { grid-template-columns: 20px 48px minmax(0, 1fr); column-gap: 12px; row-gap: 5px; align-items: start; } .track-list--many .track-row { grid-template-columns: 32px 48px minmax(0, 1fr); } .track-list--many .track-number { text-align: right; } .track-number { padding-top: 15px; } .track-copy { grid-column: 3; grid-row: 1; align-self: center; } .track-meta { display: flex; grid-column: 3; grid-row: 2; align-items: center; gap: 8px; font-size: 12px; } .track-meta .track-repeat:empty, .track-meta .track-duration:empty { display: none; } .track-meta--empty { display: none; } }",
  "@media (prefers-reduced-motion: reduce) { .session-history-page { transition: none; } .session-history-page::before, .session-history-page::after { animation: none; } }",
].join("\n");

function escapeHtml(value: string): string {
  return value.replace(/[&<>"']/gu, (character) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[character]!);
}

function formatPlayedDuration(milliseconds: number): string {
  const minutes = Math.floor(milliseconds / 60_000);
  if (minutes < 60) return minutes + "分";
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  return rest ? hours + "時間" + rest + "分" : hours + "時間";
}

function formatTrackDuration(milliseconds: number): string {
  const totalSeconds = Math.floor(milliseconds / 1000);
  const seconds = totalSeconds % 60;
  const totalMinutes = Math.floor(totalSeconds / 60);
  const minutes = totalMinutes % 60;
  const hours = Math.floor(totalMinutes / 60);
  return hours > 0
    ? hours + ":" + String(minutes).padStart(2, "0") + ":" + String(seconds).padStart(2, "0")
    : totalMinutes + ":" + String(seconds).padStart(2, "0");
}

function formatSessionSummary(count: number, milliseconds: number): string {
  return milliseconds < 60_000
    ? count + "曲を再生しました"
    : count + "曲を" + formatPlayedDuration(milliseconds) + "再生しました";
}

function formatTokyoDateTime(milliseconds: number): string {
  const local = new Intl.DateTimeFormat("sv-SE", {
    timeZone: "Asia/Tokyo", year: "numeric", month: "2-digit", day: "2-digit",
    hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23",
  }).format(milliseconds).replace(" ", "T");
  return local + "+09:00";
}

function createNonce(): string {
  const nonceBytes = crypto.getRandomValues(new Uint8Array(18));
  return btoa(String.fromCharCode(...nonceBytes)).replace(/\+/gu, "-").replace(/\//gu, "_").replace(/=+$/u, "");
}

function renderHeader(): string {
  return '<header class="page-header"><a class="brand" href="/"><img class="brand-icon" src="/wotoha-icon.webp" alt=""><span>音葉</span></a></header>';
}

function renderDocument(request: Request, nonce: string, title: string, content: string, allowRemoteImages: boolean, script = "", status = 200, socialMetadata = false): Response {
  const html = '<!doctype html><html lang="ja" class="session-history-document"><head>' +
    '<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">' +
    '<meta name="theme-color" content="#53596a"><meta name="robots" content="noindex">' +
    '<link rel="icon" type="image/png" sizes="96x96" href="/favicon-96.png" /><link rel="apple-touch-icon" href="/apple-touch-icon.png" />' +
    (socialMetadata ? '<meta property="og:title" content="音葉のセッション履歴"><meta property="og:description" content="音葉で再生した曲のセッション履歴です。">' : "") +
    '<title>' + escapeHtml(title) + "</title><style nonce=\"" + nonce + "\">" + PAGE_STYLES + "</style></head>" +
    '<body><main class="session-history-page"><div class="session-history-content">' + content + "</div></main>" +
    (script ? '<script nonce="' + nonce + '">' + script + "</script>" : "") + "</body></html>";
  const imageSources = allowRemoteImages ? "'self' https:" : "'self'";
  const scriptPolicy = script ? "; script-src 'nonce-" + nonce + "'" : "";
  return new Response(request.method === "HEAD" ? null : html, {
    status,
    headers: {
      "Content-Type": "text/html; charset=utf-8",
      "Cache-Control": "private, no-store",
      "Content-Security-Policy": "default-src 'none'; img-src " + imageSources + "; style-src 'nonce-" + nonce + "'" + scriptPolicy + "; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none'",
      "X-Content-Type-Options": "nosniff",
      "Referrer-Policy": "no-referrer",
      "X-Robots-Tag": "noindex",
    },
  });
}

function musicNotePlaceholder(): string {
  return '<span class="track-art-placeholder" aria-hidden="true"><svg viewBox="0 0 24 24" focusable="false"><path d="M9 18V5l12-2v13"></path><circle cx="6" cy="18" r="3"></circle><circle cx="18" cy="16" r="3"></circle></svg></span>';
}

function sessionHistoryScript(): string {
  // Keep this function self-contained so its runtime source remains safe when
  // the Worker bundle renames or minifies module symbols.
  const paletteFunction = paletteFromPixels.toString();
  return 'document.querySelectorAll("img.track-image").forEach((image) => { const hideBroken = () => { if (image instanceof HTMLImageElement && image.complete && image.naturalWidth === 0) image.hidden = true; }; image.addEventListener("error", hideBroken); hideBroken(); });' +
    'void (async () => { const source = document.querySelector("img[data-marble-source]"); if (!source) return; try { const image = new Image(); image.crossOrigin = "anonymous"; image.referrerPolicy = "no-referrer"; image.src = source.getAttribute("data-marble-source") || ""; await image.decode(); const canvas = document.createElement("canvas"); canvas.width = 48; canvas.height = 48; const context = canvas.getContext("2d", { willReadFrequently: true }); if (!context) return; context.drawImage(image, 0, 0, 48, 48); const colors = (' +
    paletteFunction +
    ')(context.getImageData(0, 0, 48, 48).data, 48, 48); const main = document.querySelector("main.session-history-page"); if (!main) return; main.style.setProperty("--marble-a", colors[0]); main.style.setProperty("--marble-b", colors[1]); main.style.setProperty("--marble-c", colors[2]); } catch {} })();';
}

export function sessionHistoryNotFound(request: Request): Response {
  const nonce = createNonce();
  const content = renderHeader() +
    '<section class="page-intro"><h1>セッション履歴</h1><p class="summary">このセッション履歴は見つかりません</p></section>';
  return renderDocument(request, nonce, "履歴が見つかりません | 音葉", content, false, "", 404);
}

export function renderSessionHistoryPage(request: Request, history: SessionHistoryPayload): Response {
  const nonce = createNonce();
  const sessionTime = formatTokyoDateTime(history.created_at_ms);
  const sessionDate = new Intl.DateTimeFormat("ja-JP", {
    timeZone: "Asia/Tokyo", dateStyle: "long",
  }).format(history.created_at_ms);
  let paletteSourceMarked = false;
  const tracks = history.entries.map((entry, index) => {
    const safeTitle = escapeHtml(entry.title);
    const title = entry.page_url
      ? '<a href="' + escapeHtml(entry.page_url) + '" title="' + safeTitle + '" rel="noopener noreferrer"><bdi dir="auto">' + safeTitle + "</bdi></a>"
      : '<span title="' + safeTitle + '"><bdi dir="auto">' + safeTitle + "</bdi></span>";
    const markForPalette = Boolean(entry.artwork_url) && !paletteSourceMarked;
    if (markForPalette) paletteSourceMarked = true;
    const paletteSource = markForPalette && entry.artwork_url
      ? ' data-marble-source="' + escapeHtml(paletteArtworkSource(entry.artwork_url)) + '"'
      : "";
    const art = entry.artwork_url
      ? '<span class="track-artwork">' + musicNotePlaceholder() + '<img class="track-image' + (entry.provider_id === "youtube" ? " youtube-art" : "") + '"' + paletteSource + ' src="' + escapeHtml(entry.artwork_url) + '" alt="" loading="lazy"></span>'
      : '<span class="track-artwork">' + musicNotePlaceholder() + "</span>";
    const artist = entry.artist
      ? '<p class="track-artist" title="' + escapeHtml(entry.artist) + '"><bdi dir="auto">' + escapeHtml(entry.artist) + "</bdi></p>"
      : "";
    const length = entry.duration_ms === null ? "" : formatTrackDuration(entry.duration_ms);
    const repeated = entry.play_count > 1 ? "×" + entry.play_count : "";
    const trackMetaClass = repeated || length ? "track-meta" : "track-meta track-meta--empty";
    return '<li class="track-row"><span class="track-number">' + (index + 1) + '</span>' + art +
      '<div class="track-copy"><h2 class="track-title" dir="auto">' + title + "</h2>" + artist + "</div>" +
      '<div class="' + trackMetaClass + '"><span class="track-repeat">' + escapeHtml(repeated) + '</span><span class="track-duration">' +
      escapeHtml(length) + "</span></div></li>";
  }).join("");
  const trackListClass = history.entries.length >= 100 ? "track-list track-list--many" : "track-list";
  const content = renderHeader() +
    '<section class="page-intro"><h1>セッション履歴</h1><p class="page-summary-line"><time class="session-date" datetime="' +
    escapeHtml(sessionTime) + '">' + escapeHtml(sessionDate) + '</time> <span class="summary">' +
    escapeHtml(formatSessionSummary(history.play_count, history.total_played_ms)) + "</span></p></section>" +
    '<ol class="' + trackListClass + '">' + tracks + "</ol>" +
    (history.dropped_count ? '<p class="dropped-count">古い曲 ' + history.dropped_count + " 件は表示上限のため省略しました。</p>" : "");
  const script = sessionHistoryScript();
  return renderDocument(request, nonce, "セッション履歴 | 音葉", content, true, script, 200, true);
}
