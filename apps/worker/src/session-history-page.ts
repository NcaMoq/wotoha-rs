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

const PAGE_STYLES = [
  ":root { color-scheme: dark; font-family: Inter, 'Noto Sans JP', system-ui, -apple-system, sans-serif; background: #53596a; color: #fff; }",
  "* { box-sizing: border-box; }",
  "html, body { min-height: 100%; margin: 0; background: #53596a; }",
  "body { overflow-x: clip; }",
  ".session-history-page { position: relative; isolation: isolate; width: 100%; min-height: 100svh; overflow-x: clip; padding: 20px clamp(16px, 4vw, 54px) 22px; color: #fff; background: transparent; }",
  ".session-history-page::before { position: fixed; z-index: -1; inset: -14%; background: radial-gradient(ellipse at 18% 22%, #36506b 0%, transparent 46%), radial-gradient(ellipse at 82% 18%, #53596a 0%, transparent 48%), radial-gradient(ellipse at 64% 86%, #755d64 0%, transparent 48%), conic-gradient(from 145deg at 52% 48%, #36506b 0deg, #53596a 130deg, #755d64 250deg, #36506b 360deg); background-size: 125% 135%, 130% 120%, 120% 130%, 112% 112%; background-position: 0% 0%, 100% 10%, 90% 100%, 50% 50%; background-repeat: no-repeat; content: ''; filter: blur(48px); opacity: 1; pointer-events: none; animation: activity-marble-drift 26s ease-in-out infinite alternate; }",
  ".session-history-page::after { position: fixed; z-index: -1; inset: -18%; background: radial-gradient(ellipse at 28% 72%, #53596a 0%, transparent 42%), radial-gradient(ellipse at 76% 32%, #755d64 0%, transparent 44%), radial-gradient(ellipse at 52% 16%, #36506b 0%, transparent 40%); background-size: 145% 125%, 130% 150%, 140% 120%; background-position: 100% 0%, 0% 100%, 65% 35%; background-repeat: no-repeat; content: ''; filter: blur(72px); opacity: .32; pointer-events: none; animation: activity-marble-flow 34s ease-in-out infinite alternate; }",
  ".session-history-content { width: min(100%, 1080px); min-width: 0; margin: 0 auto; }",
  ".page-header { display: flex; min-height: 42px; align-items: center; justify-content: space-between; gap: 16px; }",
  ".brand { display: inline-flex; min-width: 0; flex: 0 1 auto; align-items: center; gap: 10px; color: #fff; font-size: 16px; font-weight: 760; letter-spacing: .02em; text-decoration: none; }",
  ".brand:hover, .brand:focus-visible { text-decoration: none; }",
  ".brand:focus-visible { outline: 2px solid rgba(255, 255, 255, .9); outline-offset: 4px; border-radius: 3px; }",
  ".brand-icon { display: block; width: 40px; height: 40px; flex: 0 0 auto; border-radius: 10px; object-fit: cover; }",
  ".session-date { min-width: 0; margin: 0; color: rgba(255, 255, 255, .84); font-size: 13px; font-variant-numeric: tabular-nums; text-align: right; }",
  ".page-intro { margin: clamp(40px, 7vh, 76px) 0 25px; }",
  ".page-intro h1 { margin: 0; color: #fff; font-size: 28px; font-weight: 740; line-height: 1.25; letter-spacing: -.035em; }",
  ".summary { margin: 8px 0 0; color: rgba(255, 255, 255, .88); font-size: 14px; line-height: 1.55; }",
  ".track-list { margin: 0; padding: 0; list-style: none; }",
  ".track-row { display: grid; min-width: 0; grid-template-columns: 20px 48px minmax(0, 1fr) 270px; align-items: center; column-gap: 16px; padding: 14px 0; border-bottom: 1px solid rgba(255, 255, 255, .2); }",
  ".track-row:last-child { border-bottom: 0; }",
  ".track-number { color: rgba(255, 255, 255, .84); font-size: 13px; font-variant-numeric: tabular-nums; text-align: left; }",
  ".track-list--many .track-row { grid-template-columns: 34px 48px minmax(0, 1fr) 270px; }",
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
  ".track-meta { display: grid; min-width: 0; grid-template-columns: 48px 76px minmax(0, 1fr); align-items: center; column-gap: 10px; color: rgba(255, 255, 255, .88); font-size: 13px; font-variant-numeric: tabular-nums; }",
  ".track-repeat, .track-duration { min-width: 0; text-align: right; white-space: nowrap; }",
  ".track-start-time { min-width: 0; text-align: right; overflow-wrap: anywhere; }",
  ".dropped-count { margin: 18px 0 0; color: rgba(255, 255, 255, .84); font-size: 13px; }",
  ".page-footer { display: flex; flex-wrap: wrap; gap: 4px 18px; margin-top: 24px; color: rgba(255, 255, 255, .84); font-size: 12px; line-height: 1.55; }",
  ".page-footer p { margin: 0; }",
  "@keyframes activity-marble-drift { 0% { background-position: 0% 0%, 100% 10%, 90% 100%, 50% 50%; transform: translate3d(-10%, -8%, 0) rotate(-9deg) scale(1.16); } 50% { background-position: 100% 85%, 0% 100%, 10% 0%, 54% 46%; transform: translate3d(9%, 6%, 0) rotate(8deg) scale(1.27); } 100% { background-position: 18% 100%, 100% 82%, 0% 18%, 46% 56%; transform: translate3d(-7%, 10%, 0) rotate(-6deg) scale(1.19); } }",
  "@keyframes activity-marble-flow { 0% { background-position: 100% 0%, 0% 100%, 65% 35%; transform: translate3d(9%, -7%, 0) rotate(8deg) scale(1.08); } 48% { background-position: 0% 100%, 100% 0%, 20% 80%; transform: translate3d(-8%, 7%, 0) rotate(-11deg) scale(1.2); } 100% { background-position: 78% 18%, 18% 82%, 100% 22%; transform: translate3d(6%, 10%, 0) rotate(6deg) scale(1.13); } }",
  "@media (max-width: 600px) { .track-row { grid-template-columns: 20px 48px minmax(0, 1fr); column-gap: 12px; row-gap: 5px; align-items: start; } .track-list--many .track-row { grid-template-columns: 32px 48px minmax(0, 1fr); } .track-list--many .track-number { text-align: right; } .track-number { padding-top: 15px; } .track-copy { grid-column: 3; grid-row: 1; align-self: center; } .track-meta { display: flex; grid-column: 3; grid-row: 2; align-items: center; gap: 8px; font-size: 12px; } .track-meta .track-repeat:empty, .track-meta .track-duration:empty { display: none; } .track-start-time { margin-left: auto; text-align: right; } }",
  "@media (prefers-reduced-motion: reduce) { .session-history-page::before, .session-history-page::after { animation: none; } }",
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

function renderHeader(sessionTime: string | null, sessionDate: string | null): string {
  const date = sessionTime && sessionDate
    ? '<p class="session-date"><time datetime="' + escapeHtml(sessionTime) + '">' + escapeHtml(sessionDate) + "</time></p>"
    : "";
  return '<header class="page-header"><a class="brand" href="/"><img class="brand-icon" src="/wotoha-icon.webp" alt=""><span>音葉</span></a>' + date + "</header>";
}

function renderDocument(request: Request, nonce: string, title: string, content: string, allowRemoteImages: boolean, script = "", status = 200, socialMetadata = false): Response {
  const html = '<!doctype html><html lang="ja" class="session-history-document"><head>' +
    '<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">' +
    '<meta name="theme-color" content="#53596a"><meta name="robots" content="noindex">' +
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

export function sessionHistoryNotFound(request: Request): Response {
  const nonce = createNonce();
  const content = renderHeader(null, null) +
    '<section class="page-intro"><h1>セッション履歴</h1><p class="summary">このセッション履歴は見つかりません</p></section>';
  return renderDocument(request, nonce, "履歴が見つかりません | 音葉", content, false, "", 404);
}

export function renderSessionHistoryPage(request: Request, history: SessionHistoryPayload): Response {
  const nonce = createNonce();
  const sessionTime = formatTokyoDateTime(history.created_at_ms);
  const sessionDate = new Intl.DateTimeFormat("ja-JP", {
    timeZone: "Asia/Tokyo", dateStyle: "long",
  }).format(history.created_at_ms);
  let previousTrackDate = sessionDate;
  const tracks = history.entries.map((entry, index) => {
    const safeTitle = escapeHtml(entry.title);
    const title = entry.page_url
      ? '<a href="' + escapeHtml(entry.page_url) + '" title="' + safeTitle + '" rel="noopener noreferrer"><bdi dir="auto">' + safeTitle + "</bdi></a>"
      : '<span title="' + safeTitle + '"><bdi dir="auto">' + safeTitle + "</bdi></span>";
    const art = entry.artwork_url
      ? '<span class="track-artwork">' + musicNotePlaceholder() + '<img class="track-image' + (entry.provider_id === "youtube" ? " youtube-art" : "") + '" src="' + escapeHtml(entry.artwork_url) + '" alt="" loading="lazy"></span>'
      : '<span class="track-artwork">' + musicNotePlaceholder() + "</span>";
    const artist = entry.artist
      ? '<p class="track-artist" title="' + escapeHtml(entry.artist) + '"><bdi dir="auto">' + escapeHtml(entry.artist) + "</bdi></p>"
      : "";
    const length = entry.duration_ms === null ? "" : formatTrackDuration(entry.duration_ms);
    const repeated = entry.play_count > 1 ? "×" + entry.play_count : "";
    const time = formatTokyoDateTime(entry.started_at_ms);
    const date = new Intl.DateTimeFormat("ja-JP", { timeZone: "Asia/Tokyo", dateStyle: "long" }).format(entry.started_at_ms);
    const clock = new Intl.DateTimeFormat("ja-JP", { timeZone: "Asia/Tokyo", hour: "2-digit", minute: "2-digit", hourCycle: "h23" }).format(entry.started_at_ms);
    const dateChanged = date !== previousTrackDate;
    previousTrackDate = date;
    const startTime = (dateChanged ? date + " " : "") + clock;
    return '<li class="track-row"><span class="track-number">' + (index + 1) + '</span>' + art +
      '<div class="track-copy"><h2 class="track-title" dir="auto">' + title + "</h2>" + artist + "</div>" +
      '<div class="track-meta"><span class="track-repeat">' + escapeHtml(repeated) + '</span><span class="track-duration">' +
      escapeHtml(length) + '</span><time datetime="' + escapeHtml(time) + '" class="track-start-time">' +
      escapeHtml(startTime) + "</time></div></li>";
  }).join("");
  const trackListClass = history.entries.length >= 100 ? "track-list track-list--many" : "track-list";
  const content = renderHeader(sessionTime, sessionDate) +
    '<section class="page-intro"><h1>セッション履歴</h1><p class="summary">' +
    escapeHtml(formatSessionSummary(history.play_count, history.total_played_ms)) + "</p></section>" +
    '<ol class="' + trackListClass + '">' + tracks + "</ol>" +
    (history.dropped_count ? '<p class="dropped-count">古い曲 ' + history.dropped_count + " 件は表示上限のため省略しました。</p>" : "") +
    '<footer class="page-footer"><p>時刻は日本時間です。</p><p>このページは、リンクを知っている人なら誰でも見られます。</p></footer>';
  const script = 'document.querySelectorAll("img.track-image").forEach((image) => { const hideBroken = () => { if (image instanceof HTMLImageElement && image.complete && image.naturalWidth === 0) image.hidden = true; }; image.addEventListener("error", hideBroken); hideBroken(); });';
  return renderDocument(request, nonce, "セッション履歴 | 音葉", content, true, script, 200, true);
}
