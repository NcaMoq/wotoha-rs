import { For, Show, createEffect, createMemo, createSignal, onCleanup, onMount, type JSX } from "solid-js";
import { Portal } from "solid-js/web";
import {
  ArrowUpRight,
  Check,
  Compass,
  Download,
  History,
  Heart,
  House,
  Menu,
  Pause,
  Play,
  Plus,
  Repeat2,
  Shuffle,
  SkipBack,
  SkipForward,
  X,
} from "lucide-solid";
import type { MusicTrack, QueueEntry } from "../lib/music";
import {
  ApiError,
  discordAvatarUrl,
  discordGuildIconUrl,
  deleteFavorite,
  enqueueTrack,
  getCurrentUser,
  getFavorites,
  getGuildRecap,
  getGuilds,
  getHistoryPage,
  getMyHistoryPage,
  getMyRecap,
  getRoomProfiles,
  getRoomSnapshot,
  logout,
  saveFavorite,
  skipTrack,
  subscribeToRoom,
  toMusicTrack,
  toFavoriteTrack,
  toQueueEntries,
  toRoomTrack,
  toggleLoop,
  toggleShuffle,
  type CurrentUser,
  type DiscordGuild,
  type FavoriteRecord,
  type GuildRecap,
  type MusicRoomSnapshot,
  type PlaybackRecord,
  type RoomUserProfile,
  type UserRecap,
} from "../lib/music-service";

type Section = "home" | "discover" | "library" | "history" | "server" | "replay";
type Theme = "dark" | "light";
const TOP_LISTENER_DISPLAY_LIMIT = 3;
const HOME_RECENT_DISPLAY_COUNT = 12;
const SERVER_LIST_CACHE_KEY = "wotoha-server-list-v1";
const SERVER_LIST_CACHE_TTL_MS = 3 * 60_000;
const NAVIGATION_STATE_KEY = "wotoha-navigation-v1";

interface SavedNavigationState {
  section: Section;
  server_id: string | null;
}

type GuildPlaybackRecord = PlaybackRecord & { guild_id: string };

function parseNavigationHash(hash: string): SavedNavigationState | null {
  const route = hash.startsWith("#") ? hash.slice(1) : hash;
  if (route === "home" || route === "discover" || route === "likes" || route === "history" || route === "replay") {
    return {
      section: route === "likes" ? "library" : route,
      server_id: null,
    };
  }
  const serverRoute = /^server\/(\d{1,20})$/u.exec(route);
  return serverRoute ? { section: "server", server_id: serverRoute[1]! } : null;
}

function parseNavigationLocation(): SavedNavigationState | null {
  if (typeof window === "undefined") return null;
  const pathname = window.location.pathname.replace(/\/+$/u, "") || "/";
  if (pathname === "/") return parseNavigationHash(window.location.hash) ?? { section: "home", server_id: null };
  if (pathname === "/discover") return { section: "discover", server_id: null };
  if (pathname === "/likes") return { section: "library", server_id: null };
  if (pathname === "/history") return { section: "history", server_id: null };
  if (pathname === "/replay") return { section: "replay", server_id: null };
  if (pathname === "/servers") {
    const guildId = new URLSearchParams(window.location.search).get("guild_id");
    if (guildId && /^\d{1,20}$/u.test(guildId)) return { section: "server", server_id: guildId };
    return { section: "home", server_id: null };
  }
  return null;
}

function navigationPath(state: SavedNavigationState): string {
  if (state.section === "server") {
    const url = new URL("/servers/", window.location.origin);
    if (state.server_id) url.searchParams.set("guild_id", state.server_id);
    return `${url.pathname}${url.search}`;
  }
  if (state.section === "library") return "/likes/";
  if (state.section === "home") return "/";
  return `/${state.section}/`;
}

function writeNavigationHistory(state: SavedNavigationState, replace = false) {
  saveNavigationState(state.section, state.server_id);
  const url = new URL(navigationPath(state), window.location.origin);
  const current = new URL(window.location.href);
  if (current.pathname === url.pathname && current.search === url.search && current.hash === url.hash) return;
  if (replace) window.history.replaceState({ wotohaNavigation: state }, "", url);
  else window.history.pushState({ wotohaNavigation: state }, "", url);
}

function readSavedNavigationState(): SavedNavigationState | null {
  if (typeof window === "undefined") return null;
  const routeNavigation = parseNavigationLocation();
  if (routeNavigation) return routeNavigation;
  try {
    const value = JSON.parse(window.sessionStorage.getItem(NAVIGATION_STATE_KEY) ?? "null") as unknown;
    if (!value || typeof value !== "object" || Array.isArray(value)) return null;
    const record = value as Record<string, unknown>;
    const sections: Section[] = ["home", "discover", "library", "history", "server", "replay"];
    if (typeof record.section !== "string" || !sections.includes(record.section as Section)) return null;
    if (record.section === "server" && (typeof record.server_id !== "string" || !/^\d{1,20}$/u.test(record.server_id))) return null;
    return {
      section: record.section as Section,
      server_id: record.section === "server" ? record.server_id as string : null,
    };
  } catch {
    return null;
  }
}

function saveNavigationState(section: Section, serverId: string | null = null) {
  try {
    window.sessionStorage.setItem(NAVIGATION_STATE_KEY, JSON.stringify({ section, server_id: section === "server" ? serverId : null }));
  } catch { /* Navigation persistence is optional when browser storage is unavailable. */ }
}

function clearSavedNavigationState() {
  try { window.sessionStorage.removeItem(NAVIGATION_STATE_KEY); } catch { /* Browser storage is optional. */ }
}

interface CachedServerList {
  user_id: string;
  guilds: DiscordGuild[];
  cached_at_ms: number;
}

function readCachedServerList(): CachedServerList | null {
  try {
    const value = JSON.parse(window.sessionStorage.getItem(SERVER_LIST_CACHE_KEY) ?? "null") as unknown;
    if (!value || typeof value !== "object" || Array.isArray(value)) return null;
    const record = value as Record<string, unknown>;
    if (
      typeof record.user_id !== "string" ||
      !/^\d{1,20}$/u.test(record.user_id) ||
      typeof record.cached_at_ms !== "number" ||
      !Number.isFinite(record.cached_at_ms) ||
      Date.now() - record.cached_at_ms < 0 ||
      Date.now() - record.cached_at_ms > SERVER_LIST_CACHE_TTL_MS ||
      !Array.isArray(record.guilds)
    ) return null;
    const guilds = record.guilds.filter((guild): guild is DiscordGuild => {
      if (!guild || typeof guild !== "object" || Array.isArray(guild)) return false;
      const entry = guild as Record<string, unknown>;
      return typeof entry.id === "string" && /^\d{1,20}$/u.test(entry.id) &&
        typeof entry.name === "string" &&
        (entry.icon === null || (typeof entry.icon === "string" && /^[a-zA-Z0-9_-]+$/u.test(entry.icon)));
    });
    return { user_id: record.user_id, guilds, cached_at_ms: record.cached_at_ms };
  } catch {
    return null;
  }
}

function cacheServerList(userId: string, guilds: DiscordGuild[]) {
  try {
    window.sessionStorage.setItem(SERVER_LIST_CACHE_KEY, JSON.stringify({ user_id: userId, guilds, cached_at_ms: Date.now() }));
  } catch { /* Browser storage can be unavailable or full. */ }
}

function clearCachedServerList() {
  try { window.sessionStorage.removeItem(SERVER_LIST_CACHE_KEY); } catch { /* Browser storage is optional. */ }
}

const EMPTY_TRACK: MusicTrack = {
  id: "empty",
  title: "Nothing playing",
  artist: "Waiting for music",
  album: "Music room",
  duration: "—",
  art: "blue-hour",
};

function applyTheme(theme: Theme) {
  document.documentElement.dataset.theme = theme;
  document.querySelector<HTMLMetaElement>('meta[name="theme-color"]')?.setAttribute(
    "content",
    theme === "light" ? "#f3f5f7" : "#080809",
  );
}

function initials(value: string) {
  return value.trim().split(/\s+/u).slice(0, 2).map((part) => part[0]?.toUpperCase() ?? "").join("") || "?";
}

function getTrackSourceUrl(track: MusicTrack) {
  if (!track.sourceUrl) return undefined;
  try {
    const url = new URL(track.sourceUrl);
    return url.protocol === "http:" || url.protocol === "https:" ? url.href : undefined;
  } catch {
    return undefined;
  }
}

function normalizedTrackText(value: string) {
  return value.normalize("NFKC").trim().replace(/\s+/gu, " ").toLocaleLowerCase();
}

function favoriteMatchKey(track: MusicTrack) {
  const isrc = track.isrc?.trim().toUpperCase();
  if (isrc) return `isrc:${isrc}`;
  const source = normalizedTrackText(track.source ?? track.album);
  if (track.sourceId) return `source:${source}:${track.sourceId}`;
  return `metadata:${source}:${normalizedTrackText(track.title)}:${normalizedTrackText(track.artist)}:${track.durationMs == null ? "" : Math.round(track.durationMs / 1000)}`;
}

function favoriteMatches(track: MusicTrack, favorite: FavoriteRecord) {
  const trackIsrc = track.isrc?.trim().toUpperCase();
  const favoriteIsrc = favorite.isrc?.trim().toUpperCase();
  if (trackIsrc && favoriteIsrc) return trackIsrc === favoriteIsrc;

  const trackSource = normalizedTrackText(track.source ?? track.album);
  const favoriteSource = normalizedTrackText(favorite.source);
  if (track.sourceId && favorite.source_id && trackSource === favoriteSource) {
    return track.sourceId === favorite.source_id;
  }

  const sameMetadata = trackSource === favoriteSource &&
    normalizedTrackText(track.title) === normalizedTrackText(favorite.title) &&
    normalizedTrackText(track.artist) === normalizedTrackText(favorite.artist ?? "");
  if (!sameMetadata) return false;
  return track.durationMs == null || favorite.duration_ms == null ||
    Math.round(track.durationMs / 1000) === Math.round(favorite.duration_ms / 1000);
}

function errorMessage(error: unknown) {
  if (!(error instanceof ApiError)) return "Couldn't connect to Wotoha.";
  switch (error.code) {
    case "bot_offline": return "Bot is offline.";
    case "voice_channel_required": return "VCに参加してからURLを追加してください。";
    case "bot_in_another_voice": return "音楽Botは別のVCで再生中です。";
    case "voice_join_failed": return "BotがVCに参加できませんでした。チャンネルの権限を確認してください。";
    case "stale_revision": return "Room changed. Try again.";
    case "command_uncertain": return "No response from bot.";
    case "no_track_playing": return "Nothing is playing.";
    case "source_url_unavailable": return "Source URL unavailable.";
    case "room_state_unavailable": return "Room is unavailable.";
    default: return "Request failed.";
  }
}

function traceRoundedRect(context: CanvasRenderingContext2D, x: number, y: number, width: number, height: number, radius: number) {
  const corner = Math.min(radius, width / 2, height / 2);
  context.beginPath();
  context.moveTo(x + corner, y);
  context.lineTo(x + width - corner, y);
  context.quadraticCurveTo(x + width, y, x + width, y + corner);
  context.lineTo(x + width, y + height - corner);
  context.quadraticCurveTo(x + width, y + height, x + width - corner, y + height);
  context.lineTo(x + corner, y + height);
  context.quadraticCurveTo(x, y + height, x, y + height - corner);
  context.lineTo(x, y + corner);
  context.quadraticCurveTo(x, y, x + corner, y);
  context.closePath();
}

function fitCanvasText(context: CanvasRenderingContext2D, value: string, maxWidth: number) {
  const characters = [...value];
  while (characters.length > 1 && context.measureText(`${characters.join("")}…`).width > maxWidth) characters.pop();
  const fitted = characters.join("");
  return fitted === value ? value : `${fitted}…`;
}

function artworkImageCandidates(source?: string): string[] {
  if (!source) return [];
  try {
    const url = new URL(source);
    if (!url.hostname.endsWith("sndcdn.com")) return [source];

    const originalPath = url.pathname.replace(/-(?:large|small|t\d+x\d+)(?=\.[a-z\d]+$)/iu, "-original");
    const highResolutionPath = url.pathname.replace(/-(?:large|small|t\d+x\d+)(?=\.[a-z\d]+$)/iu, "-t500x500");
    const candidates = [
      ...(originalPath !== url.pathname ? [`${url.origin}${originalPath}`] : []),
      ...(highResolutionPath !== url.pathname ? [`${url.origin}${highResolutionPath}`] : []),
      source,
    ];
    return [...new Set(candidates)];
  } catch {
    return [source];
  }
}

function loadShareArtwork(url: string | null | undefined): Promise<HTMLImageElement | null> {
  if (!url) return Promise.resolve(null);
  let imageUrl: URL;
  try {
    imageUrl = new URL(url, window.location.href);
    if (imageUrl.protocol !== "https:" && imageUrl.origin !== window.location.origin) return Promise.resolve(null);
  } catch {
    return Promise.resolve(null);
  }
  return new Promise((resolve) => {
    const image = new Image();
    const timeout = window.setTimeout(() => resolve(null), 1_200);
    image.crossOrigin = "anonymous";
    image.referrerPolicy = "no-referrer";
    image.onload = () => {
      window.clearTimeout(timeout);
      resolve(image.naturalWidth > 0 ? image : null);
    };
    image.onerror = () => {
      window.clearTimeout(timeout);
      resolve(null);
    };
    image.src = imageUrl.href;
  });
}

function formatReplayDuration(milliseconds: number | null | undefined) {
  const totalMinutes = Math.round((milliseconds ?? 0) / 60_000);
  return totalMinutes >= 60
    ? `${Math.floor(totalMinutes / 60).toLocaleString()}h ${totalMinutes % 60}m`
    : `${totalMinutes.toLocaleString()} min`;
}

async function createReplayShareImage(recap: UserRecap, user: CurrentUser, topServer?: DiscordGuild): Promise<Blob> {
  const canvas = document.createElement("canvas");
  canvas.width = 1600;
  canvas.height = 1000;
  const context = canvas.getContext("2d");
  if (!context) throw new Error("Canvas is unavailable");
  await document.fonts.ready;

  const listening = recap.summary.listening;
  const requests = recap.summary.requests;
  const year = new Date(recap.period_start_ms).getUTCFullYear();
  const avatarNumber = (() => {
    try { return Number((BigInt(user.id) >> 22n) % 6n); } catch { return 0; }
  })();
  const avatarUrl = user.avatar
    ? `https://cdn.discordapp.com/avatars/${encodeURIComponent(user.id)}/${encodeURIComponent(user.avatar)}.${user.avatar.startsWith("a_") ? "gif" : "png"}?size=512`
    : `https://cdn.discordapp.com/embed/avatars/${avatarNumber}.png?size=512`;
  const [avatar, topServerIcon, brandLogo] = await Promise.all([
    loadShareArtwork(avatarUrl),
    loadShareArtwork(topServer ? discordGuildIconUrl(topServer) : undefined),
    loadShareArtwork("/wotoha-icontransp.webp"),
  ]);

  // Render the share image on a fixed desktop-sized canvas so mobile exports
  // retain the same landscape composition as the full-screen desktop Replay.
  const background = context.createLinearGradient(150, -150, 1450, 1150);
  background.addColorStop(0, "#17b5e9");
  background.addColorStop(.48, "#0b86ad");
  background.addColorStop(1, "#064c68");
  context.fillStyle = background;
  context.fillRect(0, 0, canvas.width, canvas.height);

  // Match the desktop Replay's 8px dotted layer and upper-left glow.
  context.fillStyle = "rgba(226,249,255,.14)";
  for (let y = 0; y < canvas.height; y += 8) {
    for (let x = 0; x < canvas.width; x += 8) {
      context.beginPath();
      context.arc(x, y, 1, 0, Math.PI * 2);
      context.fill();
    }
  }
  const glowX = canvas.width * .22;
  const glowY = canvas.height * .24;
  const glowRadiusX = Math.max(glowX, canvas.width - glowX) * .55;
  const glowRadiusY = Math.max(glowY, canvas.height - glowY) * .55;
  context.save();
  context.translate(glowX, glowY);
  context.scale(glowRadiusX, glowRadiusY);
  const glow = context.createRadialGradient(0, 0, 0, 0, 0, 1);
  glow.addColorStop(0, "rgba(196,246,255,.34)");
  glow.addColorStop(1, "rgba(196,246,255,0)");
  context.fillStyle = glow;
  context.fillRect(-glowX / glowRadiusX, -glowY / glowRadiusY, canvas.width / glowRadiusX, canvas.height / glowRadiusY);
  context.restore();

  if (brandLogo) context.drawImage(brandLogo, 20, 18, 160, 160);

  const stageWidth = Math.min(1440, canvas.width - 112);
  const stageX = (canvas.width - stageWidth) / 2;
  const avatarSize = Math.min(560, canvas.width * .42, canvas.height - 220);
  const stageGap = Math.max(48, Math.min(canvas.width * .07, 120));
  const contentX = stageX + avatarSize + stageGap;
  const contentWidth = Math.min(760, stageWidth - avatarSize - stageGap);
  const stageHeight = Math.min(760, canvas.height - 80);
  const stageY = (canvas.height - stageHeight) / 2;
  const contentHeight = stageHeight - 48 - 80;
  const contentY = stageY + 48 + (contentHeight - avatarSize) / 2;
  const avatarX = stageX;
  const avatarY = contentY;
  const avatarCenterX = avatarX + avatarSize / 2;
  const avatarCenterY = avatarY + avatarSize / 2;
  context.save();
  traceRoundedRect(context, avatarX, avatarY, avatarSize, avatarSize, 18);
  context.clip();
  if (avatar) {
    const scale = Math.max(avatarSize / avatar.naturalWidth, avatarSize / avatar.naturalHeight);
    const width = avatar.naturalWidth * scale;
    const height = avatar.naturalHeight * scale;
    context.drawImage(avatar, avatarCenterX - width / 2, avatarCenterY - height / 2, width, height);
  } else {
    context.fillStyle = "rgba(255,255,255,.12)";
    context.fillRect(avatarX, avatarY, avatarSize, avatarSize);
    context.fillStyle = "#fff";
    context.font = '800 120px "Inter Variable", "Noto Sans JP Variable", Inter, sans-serif';
    context.textAlign = "center";
    context.fillText(initials(user.username), avatarCenterX, avatarCenterY + 38);
    context.textAlign = "left";
  }
  context.restore();

  const rightX = contentX;
  const contentEndX = rightX + contentWidth;
  context.fillStyle = "#fff";
  context.textBaseline = "alphabetic";
  context.font = '700 17px "Inter Variable", "Noto Sans JP Variable", Inter, sans-serif';
  context.letterSpacing = ".68px";
  context.fillText("YOUR PERSONAL REPLAY", rightX, contentY + 17);

  context.font = '800 88px "Inter Variable", "Noto Sans JP Variable", Inter, sans-serif';
  context.letterSpacing = "-6.6px";
  const title = fitCanvasText(context, `REPLAY ${year}`, contentWidth);
  context.fillText(title, rightX, contentY + 20 + 14 + 80);

  const topTrack = (listening.available ? listening.top_tracks[0] : requests.top_tracks[0]);
  const metrics = [
    { label: "TIME LISTENED", value: listening.available ? formatReplayDuration(listening.total_listened_ms) : "—" },
    { label: "YOUR REQUESTS", value: requests.request_count.toLocaleString() },
    { label: listening.available ? "MOST PLAYED TRACK" : "MOST REQUESTED TRACK", value: topTrack?.title ?? "—" },
    { label: listening.top_server ? `MOST PLAYED SERVER · ${listening.top_server.playback_count.toLocaleString()} PLAYS` : "MOST PLAYED SERVER", value: listening.available && listening.top_server ? topServer?.name ?? "Server unavailable" : "—", server: true },
  ];
  const kickerHeight = 20;
  const titleHeight = 88 * .95;
  const headingHeight = kickerHeight + 14 + titleHeight;
  const metricsTop = contentY + headingHeight + Math.max(20, Math.min(canvas.height * .03, 32));
  const metricsHeight = avatarSize - headingHeight - Math.max(20, Math.min(canvas.height * .03, 32));
  const rowHeights = metrics.map((metric) => metric.server ? 69 : 84);
  const rowGap = Math.max(12, Math.min(canvas.height * .02, 22));
  const freeGap = Math.max(0, (metricsHeight - rowHeights.reduce((total, height) => total + height, 0) - rowGap * (metrics.length - 1)) / (metrics.length - 1));
  let rowY = metricsTop;
  metrics.forEach((metric, index) => {
    const isServerMetric = "server" in metric && metric.server;
    const textX = isServerMetric ? rightX + 59 : rightX;
    context.fillStyle = "rgba(255,255,255,.84)";
    context.font = '650 14px "Inter Variable", "Noto Sans JP Variable", Inter, sans-serif';
    context.letterSpacing = "1.12px";
    context.fillText(fitCanvasText(context, metric.label, contentWidth), rightX, rowY + 14);
    if (isServerMetric) {
      const iconX = rightX;
      const iconY = rowY + 23;
      const iconSize = 46;
      context.save();
      traceRoundedRect(context, iconX, iconY, iconSize, iconSize, 11);
      context.fillStyle = "rgba(255,255,255,.16)";
      context.fill();
      context.clip();
      if (topServerIcon) {
        const scale = Math.max(iconSize / topServerIcon.naturalWidth, iconSize / topServerIcon.naturalHeight);
        const width = topServerIcon.naturalWidth * scale;
        const height = topServerIcon.naturalHeight * scale;
        context.drawImage(topServerIcon, iconX + (iconSize - width) / 2, iconY + (iconSize - height) / 2, width, height);
      } else {
        context.fillStyle = "#fff";
        context.font = '750 14px "Inter Variable", "Noto Sans JP Variable", Inter, sans-serif';
        context.textAlign = "center";
        context.textBaseline = "middle";
        context.fillText(initials(topServer?.name ?? "Server"), iconX + iconSize / 2, iconY + iconSize / 2);
        context.textAlign = "left";
        context.textBaseline = "alphabetic";
      }
      context.restore();
      context.fillStyle = "#fff";
      context.font = '750 38px "Inter Variable", "Noto Sans JP Variable", Inter, sans-serif';
      context.letterSpacing = "-1.71px";
      context.fillText(fitCanvasText(context, metric.value, contentEndX - textX), textX, iconY + 34);
    } else {
      context.fillStyle = "#fff";
      context.font = '750 46px "Inter Variable", "Noto Sans JP Variable", Inter, sans-serif';
      context.letterSpacing = "-2.53px";
      context.fillText(fitCanvasText(context, metric.value, contentWidth), rightX, rowY + 69);
    }
    rowY += rowHeights[index] + rowGap + freeGap;
  });

  return new Promise((resolve, reject) => {
    canvas.toBlob((blob) => blob ? resolve(blob) : reject(new Error("Could not encode Replay image")), "image/png");
  });
}

function playbackIdentity(record: PlaybackRecord): string | null {
  const isrc = record.isrc?.trim();
  if (isrc) return `isrc:${isrc.toUpperCase()}`;
  const source = record.source.trim().toLowerCase();
  const sourceId = record.source_id?.trim();
  if (sourceId) return `source:${source}:${sourceId}`;
  const title = record.title?.normalize("NFKC").trim().replace(/\s+/gu, " ").toLowerCase();
  const artist = record.artist?.normalize("NFKC").trim().replace(/\s+/gu, " ").toLowerCase();
  if (!source || !title || !artist || !Number.isFinite(record.duration_ms)) return null;
  return `metadata:${source}:${title}:${artist}:${Math.round(record.duration_ms! / 1_000)}`;
}

function uniqueRecentHistory<T extends PlaybackRecord>(records: T[]): T[] {
  const sorted = [...records].sort((a, b) =>
    b.started_at_ms - a.started_at_ms || b.playback_id.localeCompare(a.playback_id),
  );
  const seen = new Set<string>();
  return sorted.filter((record) => {
    const identity = playbackIdentity(record);
    if (!identity) return true;
    if (seen.has(identity)) return false;
    seen.add(identity);
    return true;
  });
}

function consecutiveHistory<T extends PlaybackRecord>(records: T[]): T[] {
  const sorted = [...records].sort((a, b) =>
    b.started_at_ms - a.started_at_ms || b.playback_id.localeCompare(a.playback_id),
  );
  let previousIdentity: string | null = null;
  return sorted.filter((record) => {
    const identity = playbackIdentity(record);
    if (identity && identity === previousIdentity) return false;
    previousIdentity = identity;
    return true;
  });
}

function shuffled<T>(items: T[]): T[] {
  const result = [...items];
  for (let index = result.length - 1; index > 0; index -= 1) {
    const other = Math.floor(Math.random() * (index + 1));
    [result[index], result[other]] = [result[other]!, result[index]!];
  }
  return result;
}

function Artwork(props: { art: MusicTrack["art"]; label: string; imageUrl?: string; showFallbackNote?: boolean }) {
  const [failedImageUrl, setFailedImageUrl] = createSignal("");
  const [imageIndex, setImageIndex] = createSignal(0);
  const imageCandidates = createMemo(() => artworkImageCandidates(props.imageUrl));
  const imageFailed = () => Boolean(props.imageUrl && failedImageUrl() === props.imageUrl);

  createEffect(() => {
    props.imageUrl;
    setImageIndex(0);
    setFailedImageUrl("");
  });

  return (
    <div
      class={`artwork artwork--${props.art}`}
      data-art={props.art}
      role="img"
      aria-label={`${props.label} artwork`}
    >
      <Show
        when={props.imageUrl && !imageFailed()}
        fallback={
          <>
            <span class="artwork__url-gradient" aria-hidden="true" />
            <Show when={props.showFallbackNote !== false}>
              <span class="artwork__fallback-note" aria-hidden="true">♫</span>
            </Show>
          </>
        }
      >
        <img
          class="artwork__image"
          src={imageCandidates()[imageIndex()] ?? props.imageUrl}
          alt=""
          loading="lazy"
          decoding="async"
          onError={() => {
            if (imageIndex() + 1 < imageCandidates().length) setImageIndex(imageIndex() + 1);
            else setFailedImageUrl(props.imageUrl ?? "");
          }}
        />
      </Show>
    </div>
  );
}

function ArtworkFrame(props: { children: JSX.Element; lazy?: boolean }) {
  const [isLoaded, setIsLoaded] = createSignal(!props.lazy);
  let frame: HTMLSpanElement | undefined;

  onMount(() => {
    if (!props.lazy || !frame || !("IntersectionObserver" in window)) {
      setIsLoaded(true);
      return;
    }
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) {
        setIsLoaded(true);
        observer.disconnect();
      }
    }, { rootMargin: "120px 0px" });
    observer.observe(frame);
    onCleanup(() => observer.disconnect());
  });

  return (
    <span class={`artwork-frame ${props.lazy ? "artwork-frame--lazy" : ""}`} ref={(element) => { frame = element; }}>
      <Show when={isLoaded()} fallback={<span class="artwork-placeholder" aria-hidden="true" />}>
        {props.children}
      </Show>
    </span>
  );
}

function TrackArtworkCard(props: {
  track: MusicTrack;
  server?: DiscordGuild;
  revealDelayMs?: number;
  onQueue: (track: MusicTrack) => Promise<void>;
  onLike: (track: MusicTrack) => Promise<void>;
  onError: (message: string) => void;
  isLiked: (track: MusicTrack) => boolean;
  isLikePending: (track: MusicTrack) => boolean;
  playCount?: number;
  playCountLabel?: string;
  canQueue?: boolean;
  showRequester?: boolean;
}) {
  const sourceUrl = () => getTrackSourceUrl(props.track);
  const [addedToQueue, setAddedToQueue] = createSignal(false);
  const [queueing, setQueueing] = createSignal(false);
  const [error, setError] = createSignal("");

  async function addTrack() {
    setError("");
    setQueueing(true);
    try {
      await props.onQueue(props.track);
      setAddedToQueue(true);
    } catch (reason) {
      const message = errorMessage(reason);
      setError(message);
      props.onError(message);
    } finally {
      setQueueing(false);
    }
  }

  return (
    <article class="track-artwork-card" data-soft-reveal style={{ "--soft-reveal-delay": `${props.revealDelayMs ?? 0}ms` }}>
      <ArtworkFrame lazy>
        <a
          class={`track-artwork-link ${sourceUrl() ? "" : "track-artwork-link--unavailable"}`}
          href={sourceUrl()}
          target="_blank"
          rel="noopener noreferrer"
          aria-label={`Open ${props.track.title} by ${props.track.artist} at its original source`}
          aria-disabled={!sourceUrl()}
        >
          <Artwork art={props.track.art} label={props.track.album} imageUrl={props.track.artworkUrl} />
        </a>
        <Show when={props.server}>{(server) => <TrackServerBadge server={server()} />}</Show>
        <button
          class={`artwork-action-icon artwork-action-icon--like ${props.isLiked(props.track) ? "is-liked" : ""}`}
          type="button"
          disabled={props.isLikePending(props.track)}
          onClick={() => void props.onLike(props.track)}
          aria-label={props.isLiked(props.track) ? `Remove ${props.track.title} from Likes` : `Add ${props.track.title} to Likes`}
          aria-pressed={props.isLiked(props.track)}
        >
          <Heart size={15} fill={props.isLiked(props.track) ? "currentColor" : "none"} />
        </button>
        <button
          class={`artwork-action-icon artwork-action-icon--track ${addedToQueue() ? "is-added" : ""}`}
          type="button"
          disabled={!sourceUrl() || props.canQueue === false || queueing() || addedToQueue()}
          onClick={() => void addTrack()}
          aria-label={addedToQueue() ? `${props.track.title} added to queue` : `Add ${props.track.title} by ${props.track.artist} to queue`}
          aria-pressed={addedToQueue()}
          title={error() || (!sourceUrl() ? "No reusable source URL is available" : props.canQueue === false ? "Bot is not connected to this server" : undefined)}
        >
          <Show when={addedToQueue()} fallback={queueing() ? <span aria-hidden="true">…</span> : <Plus size={15} />}>
            <Check size={17} />
          </Show>
        </button>
      </ArtworkFrame>
      <span class="track-artwork-copy">
        <strong>{props.track.title}</strong>
        <span class="track-artwork-meta">
          <Show when={props.showRequester && props.track.requesterAvatarUrl}>
            <img class="track-artwork-requester-avatar" src={props.track.requesterAvatarUrl} alt="" loading="lazy" />
          </Show>
          <span class="track-artwork-meta-copy">{props.track.artist} · {props.track.album}</span>
        </span>
        <Show when={props.playCount !== undefined}><small>{props.playCount!.toLocaleString()} {props.playCountLabel ?? "plays"}</small></Show>
      </span>
    </article>
  );
}

function TrackServerBadge(props: { server: DiscordGuild }) {
  const iconUrl = () => discordGuildIconUrl(props.server);
  return (
    <span class="track-server-badge" role="img" aria-label={`Played in ${props.server.name}`} title={props.server.name}>
      <Show when={iconUrl()} fallback={initials(props.server.name)}>
        {(url) => <img src={url()} alt="" />}
      </Show>
    </span>
  );
}

function HomeRoomEmptyCard(props: { servers: DiscordGuild[]; server?: DiscordGuild; connected: boolean }) {
  const discordUrl = () => props.server
    ? `discord://-/channels/${encodeURIComponent(props.server.id)}`
    : "discord://-/channels/@me";
  return (
    <div class={`home-room-empty ${props.connected ? "home-room-empty--connected" : ""}`}>
      <div class="home-room-empty-servers" role="group" aria-label="Your servers">
        <For each={props.servers.slice(0, 4)}>{(server) => (
          <span class="home-room-empty-server" title={server.name}>
            <Show when={discordGuildIconUrl(server)} fallback={initials(server.name)}>
              {(url) => <img src={url()} alt="" />}
            </Show>
          </span>
        )}</For>
      </div>
      <div class="home-room-empty-copy">
        <h3>{props.connected ? "/playで音楽を再生" : "Join a voice channel"}</h3>
      </div>
      <a class="home-room-empty-link" href={discordUrl()}>
        Discordを開く <ArrowUpRight size={18} />
      </a>
    </div>
  );
}

function defaultDiscordAvatarUrl(userId: string) {
  let avatarIndex = 0;
  try { avatarIndex = Number((BigInt(userId) >> 22n) % 6n); } catch { /* Use Discord's first default avatar. */ }
  return `https://cdn.discordapp.com/embed/avatars/${avatarIndex}.png`;
}

function DiscordUserAvatar(props: {
  userId: string;
  avatarUrl?: string | null;
  currentUser: CurrentUser | null;
}) {
  const [failed, setFailed] = createSignal(false);
  const fallback = () => defaultDiscordAvatarUrl(props.userId);
  const source = () => {
    if (failed()) return fallback();
    if (props.avatarUrl) return props.avatarUrl;
    if (props.currentUser?.id === props.userId) return discordAvatarUrl(props.currentUser) ?? fallback();
    return fallback();
  };
  return <img class="listener-avatar" src={source()} alt="" aria-hidden="true" onError={() => setFailed(true)} />;
}

function SkeletonBlock(props: { class?: string }) {
  return <span class={`skeleton-block ${props.class ?? ""}`} aria-hidden="true" />;
}

function TrackArtworkLoading() {
  return (
    <div class="track-artwork-loading" role="status" aria-label="楽曲を読み込み中">
      <For each={[0, 1, 2, 3, 4, 5]}>{() => (
        <div class="track-artwork-loading-card" aria-hidden="true">
          <SkeletonBlock class="track-artwork-loading-image" />
          <div class="track-artwork-loading-copy">
            <SkeletonBlock class="track-artwork-loading-title" />
            <SkeletonBlock class="track-artwork-loading-subtitle" />
          </div>
        </div>
      )}</For>
    </div>
  );
}

function TrackRowsLoading() {
  return (
    <div class="track-rows-loading" role="status" aria-label="セッションを読み込み中">
      <For each={[0, 1, 2, 3]}>{() => (
        <div class="track-row track-row-skeleton" aria-hidden="true">
          <div class="track-row-main">
            <span class="track-row-index"><SkeletonBlock class="track-row-skeleton-index" /></span>
            <SkeletonBlock class="track-row-skeleton-artwork" />
            <span class="track-row-copy">
              <SkeletonBlock class="track-row-skeleton-title" />
              <SkeletonBlock class="track-row-skeleton-subtitle" />
            </span>
          </div>
          <SkeletonBlock class="track-row-skeleton-requester" />
          <SkeletonBlock class="track-row-skeleton-duration" />
          <SkeletonBlock class="track-row-skeleton-action" />
        </div>
      )}</For>
    </div>
  );
}

function LoadingBar(props: { label: string }) {
  return (
    <span class="loading-bar-status" role="status" aria-label={props.label}>
      <SkeletonBlock class="loading-bar-status-bar" />
    </span>
  );
}

function TopListenersSection(props: { recap: GuildRecap | null; loading: boolean; currentUser: CurrentUser | null }) {
  const summary = () => props.recap?.summary;
  const topListeners = () => (summary()?.top_requesters ?? []).slice(0, TOP_LISTENER_DISPLAY_LIMIT);
  const listenerPlayCount = (listener: { play_count?: number; request_count: number }) =>
    listener.play_count ?? listener.request_count;
  const listenerFallback = () => {
    if (!summary()?.top_requesters) return "This recap has no play ranking yet.";
    return "No plays were recorded for this period.";
  };

  return (
    <section class="content-section server-listener-section" data-soft-reveal>
      <div class="section-heading"><h2>トップリスナー</h2></div>
      <Show when={props.loading} fallback={
        <div class="listener-ranking-content" data-soft-reveal>
          <Show when={props.recap} fallback={<div class="library-empty">Listener rankings are not available for this server yet.</div>}>
            <Show when={topListeners().length > 0} fallback={<div class="library-empty">{listenerFallback()}</div>}>
              <ol class="listener-ranking-list">
                <For each={topListeners()}>{(listener, index) => {
                  const label = listener.display_name?.trim() || (props.currentUser?.id === listener.user_id ? props.currentUser.username : `Listener · …${listener.user_id.slice(-4)}`);
                  const playCount = listenerPlayCount(listener);
                  const measuredLoops = listener.measured_loop_play_count ?? 0;
                  const estimatedLoops = listener.estimated_loop_play_count ?? 0;
                  return (
                    <li
                      class={`listener-ranking-card ${index() === 0 ? "is-leading-listener" : ""}`}
                      data-soft-reveal
                      style={{ "--soft-reveal-delay": `${index() * 55}ms` }}
                    >
                      <span class="listener-rank">{index() + 1}</span>
                      <DiscordUserAvatar userId={listener.user_id} avatarUrl={listener.avatar_url} currentUser={props.currentUser} />
                      <span class="listener-copy">
                        <strong>{label}</strong>
                        <span
                          class="listener-play-count"
                          title={`Includes requested plays, ${measuredLoops} measured loop replays, and ${estimatedLoops} estimated historical loop replays`}
                          aria-label={`${playCount.toLocaleString()} plays, including ${measuredLoops} measured and ${estimatedLoops} estimated loop replays`}
                        >
                          {playCount.toLocaleString()} Plays
                        </span>
                      </span>
                    </li>
                  );
                }}</For>
              </ol>
            </Show>
          </Show>
        </div>
      }>
        <div class="listener-ranking-content listener-ranking-loading" role="status" aria-label="トップリスナーを読み込み中">
          <ol class="listener-ranking-list listener-ranking-list--loading" aria-hidden="true">
            <For each={[0, 1, 2]}>{() => (
              <li class="listener-ranking-card listener-ranking-card--skeleton">
                <span class="listener-skeleton-rank" />
                <span class="listener-skeleton-avatar" />
                <span class="listener-skeleton-copy"><i /><i /></span>
              </li>
            )}</For>
          </ol>
        </div>
      </Show>
    </section>
  );
}

export default function MusicDashboard(props: { initialSection?: Section }) {
  const savedNavigation = readSavedNavigationState();
  const initialNavigation = savedNavigation ?? { section: props.initialSection ?? "home", server_id: null };
  const [activeSection, setActiveSection] = createSignal<Section>(initialNavigation.section);
  // Server navigation state is independent from Home's connected-room player.
  const [activeServerId, setActiveServerId] = createSignal(initialNavigation.server_id ?? "");
  const [homeServerId, setHomeServerId] = createSignal("");
  const [servers, setServers] = createSignal<DiscordGuild[]>([]);
  const [user, setUser] = createSignal<CurrentUser | null>(null);
  const [csrfToken, setCsrfToken] = createSignal("");
  const [history, setHistory] = createSignal<PlaybackRecord[]>([]);
  const [serverHistoryCursor, setServerHistoryCursor] = createSignal<string | null>(null);
  const [serverHistoryLoading, setServerHistoryLoading] = createSignal(false);
  const [serverHistoryLoadingMore, setServerHistoryLoadingMore] = createSignal(false);
  const [myHistory, setMyHistory] = createSignal<PlaybackRecord[]>([]);
  const [myHistoryCursor, setMyHistoryCursor] = createSignal<string | null>(null);
  const [myHistoryLoading, setMyHistoryLoading] = createSignal(false);
  const [discoverHistory, setDiscoverHistory] = createSignal<GuildPlaybackRecord[]>([]);
  const [homeRecentHistory, setHomeRecentHistory] = createSignal<GuildPlaybackRecord[]>([]);
  const [discoverCursors, setDiscoverCursors] = createSignal<Record<string, string | null>>({});
  const [discoverShownCount, setDiscoverShownCount] = createSignal(100);
  const [discoverLoadingMore, setDiscoverLoadingMore] = createSignal(false);
  const [snapshot, setSnapshot] = createSignal<MusicRoomSnapshot | null>(null);
  const [recap, setRecap] = createSignal<GuildRecap | null>(null);
  const [recapLoading, setRecapLoading] = createSignal(false);
  const [homeSnapshot, setHomeSnapshot] = createSignal<MusicRoomSnapshot | null>(null);
  const [homeRoomProfiles, setHomeRoomProfiles] = createSignal<Record<string, RoomUserProfile>>({});
  const [homeCurrentTrack, setHomeCurrentTrack] = createSignal<MusicTrack | null>(null);
  const [homeQueue, setHomeQueue] = createSignal<QueueEntry[]>([]);
  const [homeRecap, setHomeRecap] = createSignal<UserRecap | null>(null);
  const [homeRecapLoading, setHomeRecapLoading] = createSignal(false);
  const [homeQueueUrlOpen, setHomeQueueUrlOpen] = createSignal(false);
  const [homeQueueUrl, setHomeQueueUrl] = createSignal("");
  const [homeQueueUrlError, setHomeQueueUrlError] = createSignal("");
  const [homeQueueUrlPending, setHomeQueueUrlPending] = createSignal(false);
  const [replayImageBlob, setReplayImageBlob] = createSignal<Blob | null>(null);
  const [replayImageLoading, setReplayImageLoading] = createSignal(false);
  const [homeConnected, setHomeConnected] = createSignal(false);
  const [loading, setLoading] = createSignal(true);
  const [theme, setTheme] = createSignal<Theme>("light");
  const historyRefreshTimers = new Set<number>();
  const [mobileMenuOpen, setMobileMenuOpen] = createSignal(false);
  const [userMenuOpen, setUserMenuOpen] = createSignal(false);
  const [favorites, setFavorites] = createSignal<FavoriteRecord[]>([]);
  const [legacySavedIds, setLegacySavedIds] = createSignal<string[]>([]);
  const [legacyTrackRecords, setLegacyTrackRecords] = createSignal<PlaybackRecord[]>([]);
  const [favoritePending, setFavoritePending] = createSignal<Set<string>>(new Set());
  const [progress, setProgress] = createSignal(0);
  const [notice, setNotice] = createSignal("");
  createEffect(() => {
    if (!notice()) return;
    const timer = window.setTimeout(() => setNotice(""), 4_500);
    onCleanup(() => window.clearTimeout(timer));
  });
  const [commandBusy, setCommandBusy] = createSignal(false);
  let unsubscribeRoom: (() => void) | undefined;
  let unsubscribeHomeRoom: (() => void) | undefined;
  let progressTimer: ReturnType<typeof setInterval> | undefined;
  let guildLoadGeneration = 0;
  let myHistoryLoadGeneration = 0;
  let userMenuRoot: HTMLDivElement | undefined;
  let mainScrollArea: HTMLDivElement | undefined;
  let homeTrackListViewport: HTMLDivElement | undefined;
  let homeTrackListObserver: ResizeObserver | undefined;
  let homeTrackListAnimation: Animation | undefined;
  let homeQueueUrlInput: HTMLInputElement | undefined;
  let scrollLoadInProgress = false;

  onCleanup(() => {
    homeTrackListObserver?.disconnect();
    homeTrackListAnimation?.cancel();
  });

  const tracks = createMemo(() => consecutiveHistory(discoverHistory()).map(toMusicTrack));
  const serverTracks = createMemo(() => consecutiveHistory(history()).map(toMusicTrack));
  const likedTracks = createMemo(() => {
    const saved = favorites().map(toFavoriteTrack);
    const legacy = uniqueRecentHistory(legacyTrackRecords().filter((record) => legacySavedIds().includes(record.playback_id)))
      .map(toMusicTrack)
      .filter((track) => !favorites().some((favorite) => favoriteMatches(track, favorite)));
    return [...saved, ...legacy];
  });
  const recentTracks = createMemo(() => tracks());
  const activeServer = createMemo(() => servers().find((server) => server.id === activeServerId()));
  const homeServer = createMemo(() => servers().find((server) => server.id === homeServerId()));
  const homeVoiceMembers = createMemo(() => homeConnected() && homeSnapshot()?.connected ? (homeSnapshot()?.voice_members ?? []) : []);
  const homeUserInVoice = createMemo(() => {
    const currentUserId = user()?.id;
    return Boolean(currentUserId && homeVoiceMembers().includes(currentUserId));
  });
  const homeRoomProfileKey = createMemo(() => {
    const room = homeSnapshot();
    const requesters = [room?.current?.requester_id, ...(room?.queue.slice(0, 5).map((track) => track.requester_id) ?? [])];
    const members = homeConnected() ? (room?.voice_members ?? []).slice(0, 8) : [];
    return [...new Set([...requesters, ...members].filter((userId): userId is string => Boolean(userId)))].join(",");
  });
  const isPlaying = createMemo(() => homeSnapshot()?.state === "playing");
  const hasCurrentTrack = createMemo(() => Boolean(homeSnapshot()?.current));

  let roomProfileGuildId = "";
  createEffect(() => {
    const guildId = homeServerId();
    if (roomProfileGuildId !== guildId) {
      roomProfileGuildId = guildId;
      setHomeRoomProfiles({});
    }
    if (!guildId) return;
    const knownProfiles = homeRoomProfiles();
    const userIds = homeRoomProfileKey().split(",").filter((userId) => userId && !knownProfiles[userId]);
    if (userIds.length === 0) {
      return;
    }
    let cancelled = false;
    void getRoomProfiles(guildId, userIds).then((profiles) => {
      if (!cancelled) setHomeRoomProfiles((current) => ({
        ...current,
        ...Object.fromEntries(profiles.map((profile) => [profile.user_id, profile])),
      }));
    }).catch(() => {});
    onCleanup(() => { cancelled = true; });
  });

  function roomUserAvatarUrl(userId: string) {
    if (user()?.id === userId) return discordAvatarUrl(user()!) ?? defaultDiscordAvatarUrl(userId);
    return homeRoomProfiles()[userId]?.avatar_url || defaultDiscordAvatarUrl(userId);
  }

  function roomUserName(userId: string) {
    if (user()?.id === userId) return user()!.username;
    return homeRoomProfiles()[userId]?.display_name || "Discord user";
  }
  async function loadGuild(guildId: string, initialSnapshot?: MusicRoomSnapshot) {
    const generation = ++guildLoadGeneration;
    unsubscribeRoom?.();
    unsubscribeRoom = undefined;
    setActiveServerId(guildId);
    if (activeSection() === "server") saveNavigationState("server", guildId);
    setHistory([]);
    setServerHistoryCursor(null);
    setServerHistoryLoading(Boolean(guildId));
    setServerHistoryLoadingMore(false);
    setSnapshot(null);
    setRecap(null);
    setRecapLoading(Boolean(guildId));
    setNotice("");
    if (!guildId) {
      setRecapLoading(false);
      setServerHistoryLoading(false);
      return;
    }

    void getGuildRecap(guildId)
      .then((nextRecap) => {
        if (generation !== guildLoadGeneration) return;
        setRecap(nextRecap);
        setRecapLoading(false);
      })
      .catch((error) => {
        if (generation !== guildLoadGeneration) return;
        setRecapLoading(false);
        setNotice(errorMessage(error));
      });

    try {
      const [nextSnapshot, nextHistory] = await Promise.all([
        initialSnapshot ? Promise.resolve(initialSnapshot) : getRoomSnapshot(guildId),
        getHistoryPage(guildId),
      ]);
      if (generation !== guildLoadGeneration) return;
      setSnapshot(nextSnapshot);
      setHistory(nextHistory.items);
      setServerHistoryCursor(nextHistory.next_cursor);
    } catch (error) {
      if (generation !== guildLoadGeneration) return;
      if (error instanceof ApiError && error.status === 401) {
        window.location.replace("/login");
        return;
      }
      setNotice(errorMessage(error));
    } finally {
      if (generation === guildLoadGeneration) setServerHistoryLoading(false);
    }

    if (generation !== guildLoadGeneration) return;
    if (guildId !== homeServerId()) {
      unsubscribeRoom = subscribeToRoom(guildId, (nextSnapshot) => {
        const previousPlaybackId = snapshot()?.current?.playback_id;
        setSnapshot(nextSnapshot);
        if (previousPlaybackId && previousPlaybackId !== nextSnapshot.current?.playback_id) {
          scheduleServerHistoryRefresh(guildId, previousPlaybackId);
        }
        if (nextSnapshot.state === "playing") setNotice("");
      }, () => {});
    }
  }

  function scheduleServerHistoryRefresh(guildId: string, completedPlaybackId: string, attempt = 0) {
    // The Bot writes completed plays to its SQLite outbox, then syncs batches
    // to D1 on a 15 second loop. Wait for that sync before refreshing the page.
    const timer = window.setTimeout(async () => {
      historyRefreshTimers.delete(timer);
      if (activeSection() !== "server" || activeServerId() !== guildId) return;
      const generation = guildLoadGeneration;
      try {
        const page = await getHistoryPage(guildId);
        if (generation !== guildLoadGeneration || activeSection() !== "server" || activeServerId() !== guildId) return;
        setHistory((items) => consecutiveHistory([...page.items, ...items]));
        setServerHistoryCursor(page.next_cursor);
        const hasCompletedPlay = page.items.some((item) => item.playback_id === completedPlaybackId);
        if (!hasCompletedPlay && attempt < 3) {
          scheduleServerHistoryRefresh(guildId, completedPlaybackId, attempt + 1);
        }
      } catch {
        if (generation === guildLoadGeneration && attempt < 3) {
          scheduleServerHistoryRefresh(guildId, completedPlaybackId, attempt + 1);
        }
      }
    }, 16_000);
    historyRefreshTimers.add(timer);
  }

  async function loadHomeRoom(guildId: string, initialSnapshot: MusicRoomSnapshot) {
    unsubscribeHomeRoom?.();
    unsubscribeHomeRoom = undefined;
    setHomeServerId(guildId);
    setHomeSnapshot(initialSnapshot);
    setHomeConnected(initialSnapshot.connected);
    setHomeCurrentTrack(toRoomTrack(initialSnapshot));
    setHomeQueue(toQueueEntries(initialSnapshot));
    unsubscribeHomeRoom = subscribeToRoom(guildId, (nextSnapshot) => {
      const previousPlaybackId = homeSnapshot()?.current?.playback_id;
      setHomeSnapshot(nextSnapshot);
      setHomeConnected(nextSnapshot.connected);
      setHomeCurrentTrack(toRoomTrack(nextSnapshot));
      setHomeQueue(toQueueEntries(nextSnapshot));
      if (activeServerId() === guildId) {
        setSnapshot(nextSnapshot);
        if (previousPlaybackId && previousPlaybackId !== nextSnapshot.current?.playback_id) {
          scheduleServerHistoryRefresh(guildId, previousPlaybackId);
        }
      }
    }, setHomeConnected);
  }

  async function loadHomeReplay() {
    setHomeRecap(null);
    clearReplayImage();
    setHomeRecapLoading(true);
    try {
      setHomeRecap(await getMyRecap());
    } catch {
      setHomeRecap(null);
    } finally {
      setHomeRecapLoading(false);
    }
  }

  function clearReplayImage() {
    setReplayImageBlob(null);
  }

  async function generateReplayImage() {
    const recap = homeRecap();
    const currentUser = user();
    if (!recap || !currentUser || replayImageLoading()) return;
    setReplayImageLoading(true);
    try {
      const topServerId = recap.summary.listening.top_server?.guild_id;
      const topServer = topServerId ? servers().find((server) => server.id === topServerId) : undefined;
      const blob = await createReplayShareImage(recap, currentUser, topServer);
      clearReplayImage();
      setReplayImageBlob(blob);
    } catch {
      setNotice("Couldn't create the Replay image.");
    } finally {
      setReplayImageLoading(false);
    }
  }

  function navigateToSection(section: Section, serverId: string | null = null, replace = false) {
    const navigation: SavedNavigationState = {
      section,
      server_id: section === "server" ? serverId : null,
    };
    setActiveSection(section);
    writeNavigationHistory(navigation, replace);
    setMobileMenuOpen(false);
    if (mainScrollArea) mainScrollArea.scrollTo({ top: 0 });
    if (section === "server" && serverId) void loadGuild(serverId);
    if (section === "history") void loadMyHistory();
    if (section === "replay" && homeRecap() && !replayImageBlob() && !replayImageLoading()) {
      void generateReplayImage();
    }
  }

  function openReplay() {
    navigateToSection("replay");
  }

  async function saveReplayImage() {
    let blob = replayImageBlob();
    const imageWasReady = Boolean(blob);
    if (!blob && !replayImageLoading()) {
      await generateReplayImage();
      blob = replayImageBlob();
    }
    const recap = homeRecap();
    if (!blob || !recap) return;
    const fileName = `wotoha-${new Date(recap.period_start_ms).getUTCFullYear()}-replay.png`;
    const saveWindow = window as Window & {
      showSaveFilePicker?: (options: {
        suggestedName: string;
        types: Array<{ description: string; accept: Record<string, string[]> }>;
      }) => Promise<{
        createWritable: () => Promise<{
          write: (data: Blob) => Promise<void>;
          close: () => Promise<void>;
        }>;
      }>;
    };
    if (imageWasReady && saveWindow.showSaveFilePicker) {
      try {
        const file = await saveWindow.showSaveFilePicker({
          suggestedName: fileName,
          types: [{ description: "PNG画像", accept: { "image/png": [".png"] } }],
        });
        const writable = await file.createWritable();
        await writable.write(blob);
        await writable.close();
        setNotice("Replay画像を保存しました。");
      } catch (error) {
        if (error instanceof DOMException && error.name === "AbortError") return;
        setNotice("画像を保存できませんでした。");
      }
      return;
    }

    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = fileName;
    link.click();
    window.setTimeout(() => URL.revokeObjectURL(url), 1_000);
    setNotice("Replay画像を保存しました。");
  }

  async function loadNextHistoryPages() {
    if (discoverLoadingMore()) return;
    const cursors = discoverCursors();
    const guildsToLoad = Object.entries(cursors).filter(([, cursor]) => cursor !== null);
    if (guildsToLoad.length === 0) return;
    setDiscoverLoadingMore(true);
    try {
      const pages = await Promise.all(guildsToLoad.map(async ([guildId, cursor]) => {
        try {
          return [guildId, await getHistoryPage(guildId, cursor ?? undefined)] as const;
        } catch {
          return [guildId, null] as const;
        }
      }));
      const nextCursors = { ...cursors };
      const moreItems: GuildPlaybackRecord[] = [];
      for (const [guildId, page] of pages) {
        if (!page) {
          nextCursors[guildId] = null;
          continue;
        }
        moreItems.push(...page.items.map((record) => ({ ...record, guild_id: guildId })));
        nextCursors[guildId] = page.next_cursor;
      }
      setDiscoverCursors(nextCursors);
      setDiscoverHistory((items) => consecutiveHistory([...items, ...moreItems]));
      setLegacyTrackRecords((records) => {
        const knownIds = new Set(records.map((record) => record.playback_id));
        return [...records, ...moreItems.filter((record) => legacySavedIds().includes(record.playback_id) && !knownIds.has(record.playback_id))];
      });
      void migrateLegacyFavorites(moreItems);
    } finally {
      setDiscoverLoadingMore(false);
    }
  }

  async function loadMoreDiscover() {
    if (discoverLoadingMore()) return;
    const available = discoverHistory().length;
    if (discoverShownCount() < available) {
      setDiscoverShownCount((count) => Math.min(count + 100, available));
      return;
    }
    await loadNextHistoryPages();
  }

  async function loadMoreServerHistory() {
    const guildId = activeServerId();
    const cursor = serverHistoryCursor();
    if (!guildId || !cursor || serverHistoryLoadingMore()) return;
    const generation = guildLoadGeneration;
    setServerHistoryLoadingMore(true);
    try {
      const page = await getHistoryPage(guildId, cursor);
      if (generation !== guildLoadGeneration || guildId !== activeServerId()) return;
      setHistory((items) => consecutiveHistory([...items, ...page.items]));
      setServerHistoryCursor(page.next_cursor);
    } catch (error) {
      if (generation !== guildLoadGeneration) return;
      setServerHistoryCursor(null);
      setNotice(errorMessage(error));
    } finally {
      if (generation === guildLoadGeneration) setServerHistoryLoadingMore(false);
    }
  }

  async function loadMyHistory() {
    const generation = ++myHistoryLoadGeneration;
    setMyHistoryLoading(true);
    setMyHistoryCursor(null);
    try {
      const page = await getMyHistoryPage();
      if (generation !== myHistoryLoadGeneration) return;
      setMyHistory(consecutiveHistory(page.items));
      setMyHistoryCursor(page.next_cursor);
    } catch (error) {
      if (generation !== myHistoryLoadGeneration) return;
      setMyHistoryCursor(null);
      setNotice(errorMessage(error));
    } finally {
      if (generation === myHistoryLoadGeneration) setMyHistoryLoading(false);
    }
  }

  async function loadMoreMyHistory() {
    const cursor = myHistoryCursor();
    if (!cursor || myHistoryLoading()) return;
    const generation = myHistoryLoadGeneration;
    setMyHistoryLoading(true);
    try {
      const page = await getMyHistoryPage(cursor);
      if (generation !== myHistoryLoadGeneration) return;
      setMyHistory((items) => consecutiveHistory([...items, ...page.items]));
      setMyHistoryCursor(page.next_cursor);
    } catch (error) {
      if (generation !== myHistoryLoadGeneration) return;
      setMyHistoryCursor(null);
      setNotice(errorMessage(error));
    } finally {
      if (generation === myHistoryLoadGeneration) setMyHistoryLoading(false);
    }
  }

  function canLoadMoreDiscover() {
    return discoverShownCount() < discoverHistory().length || Object.values(discoverCursors()).some(Boolean);
  }

  function loadMoreNearScrollEnd(element: HTMLDivElement) {
    if (scrollLoadInProgress || !element.isConnected) return;
    const distanceFromBottom = element.scrollHeight - element.scrollTop - element.clientHeight;
    if (distanceFromBottom > Math.max(320, element.clientHeight * 0.55)) return;

    const section = activeSection();
    let loadMore: (() => Promise<void>) | undefined;
    if (section === "discover" && canLoadMoreDiscover() && !discoverLoadingMore()) {
      loadMore = loadMoreDiscover;
    } else if (section === "history" && myHistoryCursor() && !myHistoryLoading()) {
      loadMore = loadMoreMyHistory;
    } else if (section === "server" && serverHistoryCursor() && !serverHistoryLoadingMore()) {
      loadMore = loadMoreServerHistory;
    }
    if (!loadMore) return;

    scrollLoadInProgress = true;
    void loadMore().finally(() => {
      scrollLoadInProgress = false;
      requestAnimationFrame(() => {
        if (activeSection() === section) loadMoreNearScrollEnd(element);
      });
    });
  }

  function handleMainScroll(event: Event) {
    if (event.currentTarget instanceof HTMLDivElement) {
      loadMoreNearScrollEnd(event.currentTarget);
    }
  }

  createEffect(() => {
    const section = activeSection();
    if (section === "discover") discoverCursors();
    if (section === "history") myHistoryCursor();
    if (section === "server") serverHistoryCursor();
    requestAnimationFrame(() => {
      if (activeSection() === section && mainScrollArea) loadMoreNearScrollEnd(mainScrollArea);
    });
  });

  async function addToQueue(
    track: MusicTrack,
    guildId = activeServerId(),
    room = snapshot(),
  ) {
    if (!guildId) throw new ApiError(409, "room_state_unavailable");

    let commandSnapshot = room ?? await getRoomSnapshot(guildId);
    try {
      await enqueueTrack(guildId, csrfToken(), commandSnapshot, track);
    } catch (error) {
      // Room revisions can advance while the click is in flight. The worker
      // rejects stale commands before dispatch, so refreshing and retrying
      // this specific response cannot enqueue the same track twice.
      if (!(error instanceof ApiError) || error.code !== "stale_revision") throw error;
      commandSnapshot = await getRoomSnapshot(guildId);
      await enqueueTrack(guildId, csrfToken(), commandSnapshot, track);
    }

    void getRoomSnapshot(guildId)
      .then((refreshed) => {
        let nextSnapshot = refreshed;
        const visibleSnapshot = guildId === homeServerId()
          ? homeSnapshot()
          : guildId === activeServerId()
            ? snapshot()
            : null;
        if (visibleSnapshot?.process_epoch === refreshed.process_epoch && visibleSnapshot.revision > refreshed.revision) {
          nextSnapshot = visibleSnapshot;
        }
        if (guildId === homeServerId()) {
          setHomeSnapshot(nextSnapshot);
          setHomeConnected(nextSnapshot.connected);
          setHomeCurrentTrack(toRoomTrack(nextSnapshot));
          setHomeQueue(toQueueEntries(nextSnapshot));
        }
        if (guildId === activeServerId()) {
          setSnapshot(nextSnapshot);
        }
      })
      .catch(() => {
        // The room WebSocket remains the source of live updates if this
        // best-effort refresh fails.
      });

    const guildName = servers().find((server) => server.id === guildId)?.name;
    setNotice(`「${track.title}」を${guildName ? `${guildName}のキュー` : "キュー"}に追加しました。`);
  }

  async function addUrlToHomeQueue(event: SubmitEvent) {
    event.preventDefault();
    const rawUrl = homeQueueUrl().trim();
    const preferredGuildId = homeServerId();
    const candidateGuilds = servers().slice().sort((left, right) => {
      if (left.id === preferredGuildId) return -1;
      if (right.id === preferredGuildId) return 1;
      return 0;
    });
    if (candidateGuilds.length === 0) {
      setHomeQueueUrlError("音楽Botを利用できるサーバーがありません。");
      return;
    }
    if (rawUrl.length > 2048) {
      setHomeQueueUrlError("URLは2048文字以内で入力してください。");
      return;
    }

    let parsedUrl: URL;
    try {
      parsedUrl = new URL(rawUrl);
      if (parsedUrl.protocol !== "http:" && parsedUrl.protocol !== "https:") throw new Error("unsupported protocol");
    } catch {
      setHomeQueueUrlError("http:// または https:// から始まるURLを入力してください。");
      return;
    }

    setHomeQueueUrlError("");
    setHomeQueueUrlPending(true);
    const track: MusicTrack = {
      id: rawUrl,
      title: parsedUrl.hostname,
      artist: "URL",
      album: "URL",
      duration: "—",
      art: "blue-hour",
      sourceUrl: rawUrl,
    };
    try {
      for (const guild of candidateGuilds) {
        let room: MusicRoomSnapshot;
        try {
          room = guild.id === preferredGuildId && homeSnapshot()
            ? homeSnapshot()!
            : await getRoomSnapshot(guild.id);
        } catch {
          continue;
        }

        try {
          await addToQueue(track, guild.id, room);
          if (guild.id !== preferredGuildId) loadHomeRoom(guild.id, room);
          setHomeQueueUrl("");
          setHomeQueueUrlOpen(false);
          setNotice(`「${parsedUrl.hostname}」を${guild.name}のキューに追加しました。`);
          return;
        } catch (error) {
          if (error instanceof ApiError) {
            if (["voice_channel_required", "bot_offline", "room_state_unavailable", "stale_revision"].includes(error.code)) {
              continue;
            }
            if (error.code === "bot_in_another_voice") {
              setHomeQueueUrlError("音楽Botは別のVCで再生中です。");
              return;
            }
            if (error.code === "voice_join_failed") {
              setHomeQueueUrlError("BotがVCに参加できませんでした。チャンネルの権限を確認してください。");
              return;
            }
            if (error.code === "command_uncertain") {
              setHomeQueueUrlError("追加結果を確認できません。再生状況を確認してください。");
              return;
            }
          }
          setHomeQueueUrlError("このURLを追加できませんでした。URLを確認してもう一度お試しください。");
          return;
        }
      }

      setHomeQueueUrlError("VCに参加してからURLを追加してください。");
    } finally {
      setHomeQueueUrlPending(false);
    }
  }

  async function runCommand(action: (guildId: string, token: string, room: MusicRoomSnapshot) => Promise<unknown>) {
    const guildId = homeServerId();
    const room = homeSnapshot();
    if (!guildId || !room || commandBusy()) return;
    setNotice("");
    setCommandBusy(true);
    try {
      let requestSnapshot = room;
      let commandResult: unknown;
      try {
        commandResult = await action(guildId, csrfToken(), requestSnapshot);
      } catch (error) {
        const retryable = error instanceof ApiError && (error.code === "stale_revision" || error.code === "bot_offline");
        if (!retryable) throw error;
        // Both responses mean the command was rejected before playback changed.
        // Refresh once so a just-updated room revision or a reconnect can recover transparently.
        const fresh = await getRoomSnapshot(guildId);
        if (guildId !== homeServerId()) return;
        setHomeSnapshot(fresh);
        setHomeCurrentTrack(toRoomTrack(fresh));
        setHomeQueue(toQueueEntries(fresh));
        setHomeConnected(fresh.connected);
        if (guildId === activeServerId()) setSnapshot(fresh);
        if (!fresh.connected || !fresh.current) throw error;
        requestSnapshot = fresh;
        commandResult = await action(guildId, csrfToken(), requestSnapshot);
      }
      const refreshed = await getRoomSnapshot(guildId);
      if (guildId !== homeServerId()) return;
      const websocketSnapshot = homeSnapshot();
      const newerWebsocketSnapshot = websocketSnapshot?.process_epoch === refreshed.process_epoch &&
        websocketSnapshot.revision > refreshed.revision;
      let nextSnapshot = newerWebsocketSnapshot ? websocketSnapshot : refreshed;
      const loopResult = action === toggleLoop && commandResult && typeof commandResult === "object"
        ? (commandResult as { result?: { enabled?: unknown } }).result?.enabled
        : undefined;
      if (typeof loopResult === "boolean" && requestSnapshot.process_epoch === nextSnapshot.process_epoch && nextSnapshot.revision <= requestSnapshot.revision) {
        nextSnapshot = { ...nextSnapshot, loop_enabled: loopResult };
      }
      setHomeSnapshot(nextSnapshot);
      setHomeCurrentTrack(toRoomTrack(nextSnapshot));
      setHomeQueue(toQueueEntries(nextSnapshot));
      setHomeConnected(nextSnapshot.connected);
      if (guildId === activeServerId()) {
        setSnapshot(nextSnapshot);
      }
    } catch (error) {
      if (guildId !== homeServerId()) return;
      setNotice(errorMessage(error));
      if (error instanceof ApiError && error.code === "stale_revision") {
        void getRoomSnapshot(guildId)
          .then((next) => loadHomeRoom(guildId, next))
          .catch((refreshError) => setNotice(errorMessage(refreshError)));
      }
    } finally {
      setCommandBusy(false);
    }
  }

  function isFavorite(track: MusicTrack) {
    return favorites().some((favorite) => favoriteMatches(track, favorite)) || legacySavedIds().includes(track.id);
  }

  function forgetLegacyFavorite(playbackId: string) {
    const remaining = legacySavedIds().filter((id) => id !== playbackId);
    setLegacySavedIds(remaining);
    setLegacyTrackRecords((records) => records.filter((record) => record.playback_id !== playbackId));
    try {
      if (remaining.length > 0) window.localStorage.setItem("wotoha-saved-tracks", JSON.stringify(remaining));
      else {
        window.localStorage.removeItem("wotoha-saved-tracks");
        window.localStorage.removeItem("wotoha-saved-tracks-owner");
      }
    } catch { /* Storage cleanup is best effort. */ }
  }

  async function migrateLegacyFavorites(records: PlaybackRecord[]) {
    for (const record of records) {
      if (!legacySavedIds().includes(record.playback_id)) continue;
      const track = toMusicTrack(record);
      try {
        const existing = favorites().find((favorite) => favoriteMatches(track, favorite));
        if (!existing) {
          const favorite = await saveFavorite(csrfToken(), track);
          setFavorites((items) => [favorite, ...items.filter((item) => !favoriteMatches(track, item))]);
        }
        forgetLegacyFavorite(record.playback_id);
      } catch {
        // Keep the browser copy and retry when another history page is loaded.
      }
    }
  }

  async function toggleSaved(track: MusicTrack) {
    const identity = favoriteMatchKey(track);
    if (favoritePending().has(identity)) return;
    setFavoritePending((items) => new Set(items).add(identity));
    setNotice("");
    try {
      const existing = favorites().find((favorite) => favoriteMatches(track, favorite));
      if (existing) {
        await deleteFavorite(csrfToken(), existing.favorite_key);
        setFavorites((items) => items.filter((favorite) => favorite.favorite_key !== existing.favorite_key));
        if (legacySavedIds().includes(track.id)) forgetLegacyFavorite(track.id);
      } else if (legacySavedIds().includes(track.id)) {
        forgetLegacyFavorite(track.id);
      } else {
        const favorite = await saveFavorite(csrfToken(), track);
        setFavorites((items) => [favorite, ...items.filter((item) => !favoriteMatches(track, item))]);
      }
    } catch (error) {
      setNotice(errorMessage(error));
    } finally {
      setFavoritePending((items) => {
        const next = new Set(items);
        next.delete(identity);
        return next;
      });
    }
  }

  async function signOut(event: MouseEvent) {
    event.preventDefault();
    try { await logout(csrfToken()); } catch { /* Expired sessions are cleared by the next login. */ }
    clearCachedServerList();
    clearSavedNavigationState();
    window.location.assign("/login");
  }

  onMount(() => {
    const revealRoot = document.querySelector<HTMLElement>(".main-scroll-area");
    if (revealRoot) {
      const observed = new WeakSet<HTMLElement>();
      let revealObserver: IntersectionObserver | undefined;
      if ("IntersectionObserver" in window) {
        revealObserver = new IntersectionObserver((entries) => {
            for (const entry of entries) {
              if (!entry.isIntersecting) continue;
              entry.target.classList.add("is-revealed");
              revealObserver?.unobserve(entry.target);
            }
          }, { threshold: 0, rootMargin: "0px 0px -10% 0px" })
      }
      const observeRevealTargets = (root: ParentNode) => {
        const targets = root instanceof HTMLElement && root.matches("[data-soft-reveal]")
          ? [root, ...root.querySelectorAll<HTMLElement>("[data-soft-reveal]")]
          : [...root.querySelectorAll<HTMLElement>("[data-soft-reveal]")];
        for (const target of targets) {
          if (observed.has(target)) continue;
          observed.add(target);
          if (revealObserver) revealObserver.observe(target);
          else target.classList.add("is-revealed");
        }
      };
      observeRevealTargets(revealRoot);
      const revealMutations = new MutationObserver((records) => {
        for (const record of records) {
          for (const node of record.addedNodes) {
            if (node instanceof HTMLElement) observeRevealTargets(node);
          }
        }
      });
      revealMutations.observe(revealRoot, { childList: true, subtree: true });
      onCleanup(() => revealMutations.disconnect());
      onCleanup(() => revealObserver?.disconnect());
    }

    let initialTheme: Theme = "light";
    try {
      if (window.localStorage.getItem("wotoha-theme") === "dark") initialTheme = "dark";
    } catch { /* Storage may be unavailable in Safari privacy modes. */ }
    setTheme(initialTheme);
    applyTheme(initialTheme);
    const cachedServerList = readCachedServerList();
    if (cachedServerList) setServers(cachedServerList.guilds);
    writeNavigationHistory(savedNavigation ?? { section: "home", server_id: null }, true);
    let homeReplayLoad = Promise.resolve();
    const handlePopState = () => {
      const navigation = parseNavigationLocation() ?? { section: "home" as const, server_id: null };
      if (!parseNavigationLocation()) writeNavigationHistory(navigation, true);
      else saveNavigationState(navigation.section, navigation.server_id);
      setActiveSection(navigation.section);
      setMobileMenuOpen(false);
      if (mainScrollArea) mainScrollArea.scrollTo({ top: 0 });
      if (navigation.section === "server" && navigation.server_id) {
        if (servers().some((server) => server.id === navigation.server_id)) void loadGuild(navigation.server_id);
        else if (!loading()) {
          setActiveSection("home");
          writeNavigationHistory({ section: "home", server_id: null }, true);
        }
      } else if (navigation.section === "history") {
        void loadMyHistory();
      } else if (navigation.section === "replay" && homeRecap() && !replayImageBlob() && !replayImageLoading()) {
        void generateReplayImage();
      }
    };
    window.addEventListener("popstate", handlePopState);
    onCleanup(() => window.removeEventListener("popstate", handlePopState));
    void (async () => {
      try {
        const session = await getCurrentUser();
        if (cachedServerList && cachedServerList.user_id !== session.user.id) {
          clearCachedServerList();
          setServers([]);
        }
        setUser(session.user);
        homeReplayLoad = loadHomeReplay();
        setCsrfToken(session.csrfToken);
        try {
          const legacyOwner = window.localStorage.getItem("wotoha-saved-tracks-owner");
          if (!legacyOwner) window.localStorage.setItem("wotoha-saved-tracks-owner", session.user.id);
          if (!legacyOwner || legacyOwner === session.user.id) {
            const stored = JSON.parse(window.localStorage.getItem("wotoha-saved-tracks") ?? "[]") as unknown;
            if (Array.isArray(stored)) setLegacySavedIds(stored.filter((id): id is string => typeof id === "string"));
          }
        } catch { /* Browser preferences are optional. */ }
        const [favoriteResult, guildResult] = await Promise.allSettled([getFavorites(), getGuilds()]);
        if (favoriteResult.status === "fulfilled") setFavorites(favoriteResult.value);
        else setNotice(errorMessage(favoriteResult.reason));
        let installedGuilds: DiscordGuild[];
        if (guildResult.status === "fulfilled") {
          installedGuilds = guildResult.value;
          cacheServerList(session.user.id, installedGuilds);
        } else {
          const transientFailure = guildResult.reason instanceof ApiError
            ? guildResult.reason.status >= 500
            : guildResult.reason instanceof TypeError;
          if (cachedServerList?.user_id !== session.user.id || !transientFailure) throw guildResult.reason;
          installedGuilds = cachedServerList.guilds;
        }
        setServers(installedGuilds);
        if (installedGuilds.length > 0) {
          const snapshots = await Promise.all(installedGuilds.map(async (guild) => {
            try {
              return { guildId: guild.id, snapshot: await getRoomSnapshot(guild.id) };
            } catch {
              return { guildId: guild.id, snapshot: null };
            }
          }));
          const activeGuild = snapshots.find(({ snapshot }) =>
            snapshot?.connected === true && snapshot.state === "playing",
          );
          const connectedGuild = snapshots.find(({ snapshot }) => snapshot?.connected === true);
          const selected = activeGuild ?? connectedGuild ?? snapshots[0]!;
          if (selected.snapshot) {
            await loadHomeRoom(selected.guildId, selected.snapshot);
          } else {
            setHomeServerId(selected.guildId);
            setHomeSnapshot(null);
            setHomeConnected(false);
            setHomeCurrentTrack(null);
            setHomeQueue([]);
          }

          const historyPages = await Promise.all(installedGuilds.map(async (guild) => {
            try {
              return [guild.id, await getHistoryPage(guild.id)] as const;
            } catch {
              return [guild.id, null] as const;
            }
          }));
          const firstPageItems: GuildPlaybackRecord[] = [];
          const firstPageCursors: Record<string, string | null> = {};
          for (const [guildId, page] of historyPages) {
            if (!page) continue;
            firstPageItems.push(...page.items.map((record) => ({ ...record, guild_id: guildId })));
            firstPageCursors[guildId] = page.next_cursor;
          }
          const initialHistory = consecutiveHistory(firstPageItems);
          setDiscoverHistory(initialHistory);
          setHomeRecentHistory(consecutiveHistory(shuffled(initialHistory)));
          setDiscoverCursors(firstPageCursors);
          setLegacyTrackRecords(firstPageItems.filter((record) => legacySavedIds().includes(record.playback_id)));
          void migrateLegacyFavorites(firstPageItems);
        }

        const restoredNavigation = parseNavigationLocation() ?? savedNavigation;
        if (restoredNavigation?.section === "server") {
          if (installedGuilds.some((guild) => guild.id === restoredNavigation.server_id)) {
            void loadGuild(restoredNavigation.server_id!);
          } else {
            setActiveSection("home");
            setActiveServerId("");
            writeNavigationHistory({ section: "home", server_id: null }, true);
          }
        } else if (restoredNavigation?.section === "replay") {
          await homeReplayLoad;
          if (homeRecap()) void generateReplayImage();
          else {
            setActiveSection("home");
            writeNavigationHistory({ section: "home", server_id: null }, true);
          }
        } else if (restoredNavigation?.section === "history") {
          void loadMyHistory();
        }
      } catch (error) {
        if (error instanceof ApiError && error.status === 401) {
          clearCachedServerList();
          setServers([]);
          window.location.replace("/login");
          return;
        }
        setNotice(errorMessage(error));
      } finally {
        setLoading(false);
      }
    })();

    progressTimer = setInterval(() => {
      const room = homeSnapshot();
      const current = room?.current;
      if (!room || !current || current.duration_ms === null) {
        setProgress(0);
        return;
      }
      const elapsed = room.state === "playing" ? Math.max(0, Date.now() - room.updated_at_ms) * current.playback_rate : 0;
      const position = Math.min(current.duration_ms, (current.position_ms ?? 0) + elapsed);
      setProgress(current.duration_ms > 0 ? position / current.duration_ms * 100 : 0);
    }, 100);

    const handleShortcut = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setMobileMenuOpen(false);
        setUserMenuOpen(false);
      }
    };
    const closeUserMenuOnOutsideClick = (event: PointerEvent) => {
      if (event.target instanceof Node && !userMenuRoot?.contains(event.target)) setUserMenuOpen(false);
    };
    window.addEventListener("keydown", handleShortcut);
    document.addEventListener("pointerdown", closeUserMenuOnOutsideClick);
    onCleanup(() => window.removeEventListener("keydown", handleShortcut));
    onCleanup(() => document.removeEventListener("pointerdown", closeUserMenuOnOutsideClick));
    onCleanup(() => unsubscribeRoom?.());
    onCleanup(() => unsubscribeHomeRoom?.());
    onCleanup(() => {
      for (const timer of historyRefreshTimers) window.clearTimeout(timer);
      historyRefreshTimers.clear();
    });
    onCleanup(() => { if (progressTimer) clearInterval(progressTimer); });
  });

  function observeHomeTrackList(element: HTMLDivElement) {
    const viewport = homeTrackListViewport;
    if (!viewport || !("ResizeObserver" in window)) return;

    homeTrackListObserver?.disconnect();
    let previousHeight = 0;
    let hasInitialMeasurement = false;
    homeTrackListObserver = new ResizeObserver(() => {
      const nextHeight = element.getBoundingClientRect().height;
      if (!hasInitialMeasurement) {
        previousHeight = nextHeight;
        hasInitialMeasurement = true;
        return;
      }
      if (Math.abs(nextHeight - previousHeight) < 1) return;

      const currentHeight = viewport.getBoundingClientRect().height;
      previousHeight = nextHeight;
      homeTrackListAnimation?.cancel();

      homeTrackListAnimation = viewport.animate(
        [{ height: `${currentHeight}px` }, { height: `${nextHeight}px` }],
        { duration: 560, easing: "cubic-bezier(.22, 1, .36, 1)" },
      );
    });
    homeTrackListObserver.observe(element);
  }

  function toggleTheme() {
    const nextTheme = theme() === "dark" ? "light" : "dark";
    setTheme(nextTheme);
    applyTheme(nextTheme);
    try { window.localStorage.setItem("wotoha-theme", nextTheme); } catch { /* Theme preference is optional. */ }
  }

  const selectedTrack = () => homeCurrentTrack() ?? EMPTY_TRACK;

  return (
    <div class="app-shell">
      <Show when={notice()}>
        <div class="app-notice-region" aria-live="polite">
          <p class="app-notice" role="status">{notice()}</p>
        </div>
      </Show>
      <Show when={mobileMenuOpen()}>
        <button class="mobile-backdrop" aria-label="Close navigation" onClick={() => setMobileMenuOpen(false)} />
      </Show>

      <aside class={`sidebar ${mobileMenuOpen() ? "sidebar--open" : ""}`} aria-label="Main navigation">
        <div class="sidebar-top">
          <div class="brand" aria-hidden="true">
            <img class="brand-mark" src="/wotoha-icon.webp" alt="" width="90" height="90" />
          </div>
          <button class="icon-button sidebar-close" aria-label="Close navigation" onClick={() => setMobileMenuOpen(false)}><X size={18} /></button>
        </div>

        <nav class="primary-nav" aria-label="ページ">
          <button class={`nav-item ${activeSection() === "home" ? "is-active" : ""}`} aria-current={activeSection() === "home" ? "page" : undefined} onClick={() => navigateToSection("home")}>
            <House size={18} strokeWidth={1.8} /><span>ホーム</span>
          </button>
          <button class={`nav-item ${activeSection() === "discover" ? "is-active" : ""}`} aria-current={activeSection() === "discover" ? "page" : undefined} onClick={() => navigateToSection("discover")}>
            <Compass size={18} strokeWidth={1.8} /><span>トレンド</span>
          </button>
          <button class={`nav-item ${activeSection() === "library" ? "is-active" : ""}`} aria-current={activeSection() === "library" ? "page" : undefined} onClick={() => navigateToSection("library")}>
            <Heart size={18} strokeWidth={1.8} /><span>お気に入り</span>
          </button>
          <button class={`nav-item ${activeSection() === "history" ? "is-active" : ""}`} aria-current={activeSection() === "history" ? "page" : undefined} onClick={() => navigateToSection("history")}>
            <History size={18} strokeWidth={1.8} /><span>履歴</span>
          </button>
        </nav>

        <a
          class="sidebar-invite"
          href="https://discord.com/oauth2/authorize?client_id=1238488423208063107"
          target="_blank"
          rel="noopener noreferrer"
        >
          <img class="sidebar-invite-logo" src="/wotoha-icontransp.webp" alt="" aria-hidden="true" />
          <span>音葉を招待</span>
          <ArrowUpRight size={14} />
        </a>

        <section class="server-list" aria-label="サーバー">
          <div class="server-list-heading">
            <h2>サーバー</h2>
          </div>
          <div class="server-list-items">
            <Show when={servers().length > 0} fallback={
              <Show when={loading()} fallback={<div class="library-empty">No bot-enabled servers are available.</div>}>
                <div class="server-list-loading" role="status" aria-label="サーバーを読み込み中">
                  <For each={[0, 1, 2, 3]}>{() => (
                    <div class="server-item-skeleton" aria-hidden="true">
                      <SkeletonBlock class="server-avatar-skeleton" />
                      <SkeletonBlock class="server-name-skeleton" />
                    </div>
                  )}</For>
                </div>
              </Show>
            }>
              <For each={servers()}>{(server) => (
                <button
                  class={`server-item ${activeSection() === "server" && activeServerId() === server.id ? "is-selected" : ""}`}
                  aria-current={activeSection() === "server" && activeServerId() === server.id ? "page" : undefined}
                  onClick={() => navigateToSection("server", server.id)}
                >
                  <span class="server-avatar">
                    <Show when={discordGuildIconUrl(server)} fallback={initials(server.name)}>
                      <img src={discordGuildIconUrl(server)} alt="" />
                    </Show>
                  </span>
                  <strong>{server.name}</strong>
                </button>
              )}</For>
            </Show>
          </div>
        </section>

        <div class="sidebar-user-wrap" ref={(element) => { userMenuRoot = element; }}>
          <button
            class="sidebar-user"
            type="button"
            aria-label={`Account menu${user() ? ` for ${user()!.username}` : ""}`}
            aria-haspopup="menu"
            aria-expanded={userMenuOpen()}
            aria-controls="sidebar-user-menu"
            aria-busy={!user()}
            onClick={() => setUserMenuOpen((open) => !open)}
          >
            <Show when={user()} fallback={<span class="sidebar-user-avatar sidebar-user-avatar--skeleton" aria-hidden="true" />}>
              {(account) => (
                <span class="sidebar-user-avatar" aria-hidden="true">
                  <Show when={discordAvatarUrl(account())} fallback={initials(account().username)}>
                    <img src={discordAvatarUrl(account()) ?? undefined} alt="" />
                  </Show>
                </span>
              )}
            </Show>
            <Show when={user()} fallback={<span class="sidebar-user-name-loading" role="status" aria-label="アカウントを読み込み中"><SkeletonBlock class="sidebar-user-name-skeleton" /></span>}>
              {(account) => <span class="sidebar-user-name">{account().username}</span>}
            </Show>
          </button>
          <Show when={userMenuOpen()}>
            <div class="sidebar-user-menu" id="sidebar-user-menu" role="menu" aria-label="Account">
              <button type="button" role="menuitem" onClick={(event) => { setUserMenuOpen(false); void signOut(event); }}>ログアウト</button>
            </div>
          </Show>
        </div>
      </aside>

      <main id="top" class="main-column">
        <button class="icon-button mobile-menu-toggle" aria-label="Open navigation" onClick={() => setMobileMenuOpen(true)}><Menu size={20} /></button>
        <div class="main-scroll-area" ref={(element) => { mainScrollArea = element; }} onScroll={handleMainScroll}>
          <Show when={activeSection() === "home"}>
            <section class="home-replay-card" aria-labelledby="home-replay-title" data-soft-reveal>
              <div class="home-replay-copy">
                <h1 class="home-replay-title" id="home-replay-title">{homeRecap() ? <>{new Date(homeRecap()!.period_start_ms).getUTCFullYear()}<br /><span>Replay</span></> : <>Music<br /><span>Room</span></>}</h1>
                <Show when={!homeRecap()}>
                  <p>Connect a bot-enabled Discord server to get started.</p>
                </Show>
              </div>
              <button
                class="home-replay-button"
                type="button"
                aria-label={homeRecapLoading() ? "Replayを読み込み中" : homeRecap() ? "Replayを見る" : "Replayは利用できません"}
                disabled={!homeRecap() || homeRecapLoading()}
                onClick={openReplay}
              >
                <Play size={17} fill="currentColor" />
              </button>
            </section>
          </Show>

          <Show when={activeSection() === "replay"}>
            <Portal>
              <section class="replay-view" role="dialog" aria-modal="true" aria-label={`${homeRecap() ? new Date(homeRecap()!.period_start_ms).getUTCFullYear() : new Date().getUTCFullYear()} Replay`}>
                <button
                  class="replay-close-button"
                  type="button"
                  aria-label="Replayを閉じる"
                  onClick={() => navigateToSection("home", null, true)}
                ><X size={22} /></button>
                <img class="replay-stage-logo" src="/wotoha-icontransp.webp" alt="Wotoha" />
                <Show when={homeRecap()} fallback={
                  <Show when={homeRecapLoading()}>
                    <div class="replay-stage-skeleton" role="status" aria-label="Replayを読み込み中">
                      <SkeletonBlock class="replay-stage-skeleton-avatar" />
                      <div class="replay-stage-skeleton-content" aria-hidden="true">
                        <SkeletonBlock class="replay-stage-skeleton-kicker" />
                        <SkeletonBlock class="replay-stage-skeleton-title" />
                        <div class="replay-stage-skeleton-metrics">
                          <SkeletonBlock />
                          <SkeletonBlock />
                          <SkeletonBlock />
                          <SkeletonBlock />
                        </div>
                      </div>
                    </div>
                  </Show>
                }>{(recap) => {
                  const year = new Date(recap().period_start_ms).getUTCFullYear();
                  const listening = () => recap().summary.listening;
                  const requests = () => recap().summary.requests;
                  const topServer = () => listening().top_server;
                  const server = () => {
                    const guildId = topServer()?.guild_id;
                    return guildId ? servers().find((guild) => guild.id === guildId) : undefined;
                  };
                  const topTrack = () => listening().available ? listening().top_tracks[0] : requests().top_tracks[0];
                  return (
                    <div class="replay-stage">
                      <div class="replay-stage-avatar" aria-label={`${user()?.username ?? "User"} avatar`}>
                        <Show when={user() && discordAvatarUrl(user()!)} fallback={user() ? initials(user()!.username) : "?"}>
                          <img src={user() ? discordAvatarUrl(user()!) : undefined} alt="" />
                        </Show>
                      </div>
                      <div class="replay-stage-content">
                        <div class="replay-stage-heading">
                          <span class="replay-stage-kicker">YOUR PERSONAL REPLAY</span>
                          <h1>REPLAY {year}</h1>
                        </div>
                        <div class="replay-stage-metrics">
                          <article><span>TIME LISTENED</span><strong>{listening().available ? formatReplayDuration(listening().total_listened_ms) : "—"}</strong></article>
                          <article><span>YOUR REQUESTS</span><strong>{requests().request_count.toLocaleString()}</strong></article>
                          <article><span>{listening().available ? "MOST PLAYED TRACK" : "MOST REQUESTED TRACK"}</span><strong>{topTrack()?.title ?? "—"}</strong></article>
                          <article class="replay-stage-server">
                            <span>MOST PLAYED SERVER{topServer() ? ` · ${topServer()!.playback_count.toLocaleString()} PLAYS` : ""}</span>
                            <div class="replay-stage-server-identity">
                              <span class="replay-stage-server-icon" aria-hidden="true">
                                <Show when={server() && discordGuildIconUrl(server()!)} fallback={initials(server()?.name ?? "Server")}>
                                  <img src={server() ? discordGuildIconUrl(server()!) : undefined} alt="" />
                                </Show>
                              </span>
                              <strong>{server()?.name ?? "Server unavailable"}</strong>
                            </div>
                          </article>
                        </div>
                      </div>
                    </div>
                  );
                }}</Show>
                <button class="replay-share-button" type="button" disabled={!homeRecap() || homeRecapLoading() || replayImageLoading()} onClick={() => void saveReplayImage()}>
                  <Download size={17} /> 画像を保存
                </button>
              </section>
            </Portal>
          </Show>

          <Show when={activeSection() === "discover" || activeSection() === "library" || activeSection() === "history"}>
            <section class="content-section track-artwork-section" data-soft-reveal>
              <div class="section-heading"><h2>{activeSection() === "discover" ? "最近の再生" : activeSection() === "history" ? "再生履歴" : "お気に入り"}</h2></div>
              <div class="track-artwork-grid">
                <Show when={activeSection() === "history"} fallback={
                  <Show when={activeSection() === "discover"} fallback={
                    <Show when={likedTracks().length > 0} fallback={<div class="library-empty">You haven't liked any tracks yet.</div>}>
                      <For each={likedTracks()}>{(track, index) => <TrackArtworkCard track={track} revealDelayMs={(index() % 6) * 45} onQueue={(item) => addToQueue(item, homeServerId(), homeSnapshot())} onLike={toggleSaved} onError={(message) => setNotice(message)} isLiked={isFavorite} isLikePending={(item) => favoritePending().has(favoriteMatchKey(item))} />}</For>
                    </Show>
                  }>
                    <Show when={recentTracks().length > 0} fallback={<Show when={loading()} fallback={<div class="library-empty">No playback history is available across your servers yet.</div>}><TrackArtworkLoading /></Show>}>
                      <For each={recentTracks().slice(0, discoverShownCount())}>{(track, index) => <TrackArtworkCard track={track} revealDelayMs={(index() % 6) * 45} onQueue={(item) => addToQueue(item, homeServerId(), homeSnapshot())} onLike={toggleSaved} onError={(message) => setNotice(message)} isLiked={isFavorite} isLikePending={(item) => favoritePending().has(favoriteMatchKey(item))} />}</For>
                    </Show>
                  </Show>
                }>
                  <Show when={myHistory().length > 0} fallback={<Show when={loading() || myHistoryLoading()} fallback={<div class="library-empty">まだ自分がリクエストした曲はありません。</div>}><TrackArtworkLoading /></Show>}>
                    <For each={myHistory()}>{(record, index) => <TrackArtworkCard track={toMusicTrack(record)} revealDelayMs={(index() % 6) * 45} onQueue={(item) => addToQueue(item, homeServerId(), homeSnapshot())} onLike={toggleSaved} onError={(message) => setNotice(message)} isLiked={isFavorite} isLikePending={(item) => favoritePending().has(favoriteMatchKey(item))} />}</For>
                  </Show>
                </Show>
              </div>
              <Show when={activeSection() === "history" && myHistoryCursor()}>
                <div class="discover-load-sentinel" aria-live="polite">
                  <Show when={myHistoryLoading()} fallback={<span class="discover-load-hint">More tracks load as you scroll</span>}>
                    <LoadingBar label="再生履歴を読み込み中" />
                  </Show>
                </div>
              </Show>
              <Show when={activeSection() === "discover" && canLoadMoreDiscover()}>
                <div class="discover-load-sentinel" aria-live="polite">
                  <Show when={discoverLoadingMore()} fallback={<span class="discover-load-hint">More tracks load as you scroll</span>}>
                    <LoadingBar label="楽曲を読み込み中" />
                  </Show>
                </div>
              </Show>
            </section>
          </Show>

          <Show when={activeSection() === "server"}>
            <section class="server-room-header" data-soft-reveal>
              <Show when={activeServer()} fallback={<Show when={loading() || serverHistoryLoading()}><SkeletonBlock class="server-room-title-skeleton" /></Show>}>
                {(server) => <h1>{server().name}</h1>}
              </Show>
            </section>
            <TopListenersSection recap={recap()} loading={recapLoading()} currentUser={user()} />
            <section class="content-section track-artwork-section" data-soft-reveal>
              <div class="section-heading"><h2>最近の再生</h2></div>
              <div class="track-artwork-grid">
                <Show when={serverTracks().length > 0} fallback={<Show when={loading() || serverHistoryLoading()} fallback={<div class="library-empty">No recent tracks in this server yet.</div>}><TrackArtworkLoading /></Show>}>
                  <For each={serverTracks()}>{(track, index) => <TrackArtworkCard track={track} showRequester revealDelayMs={(index() % 6) * 45} onQueue={addToQueue} onLike={toggleSaved} onError={(message) => setNotice(message)} isLiked={isFavorite} isLikePending={(item) => favoritePending().has(favoriteMatchKey(item))} />}</For>
                </Show>
              </div>
              <Show when={serverHistoryCursor()}>
                <div class="discover-load-sentinel" aria-live="polite">
                  <Show when={serverHistoryLoadingMore()} fallback={<span class="discover-load-hint">More tracks load as you scroll</span>}>
                    <LoadingBar label="楽曲を読み込み中" />
                  </Show>
                </div>
              </Show>
            </section>
          </Show>

          <Show when={activeSection() === "home"}>
            <section class="content-section track-section" data-soft-reveal>
              <div class="section-heading section-heading--compact home-now-heading">
                <h2>セッション</h2>
                <button
                  class="home-queue-add-trigger"
                  type="button"
                  aria-label={homeQueueUrlOpen() ? "閉じる" : "曲を追加"}
                  aria-haspopup="dialog"
                  aria-expanded={homeQueueUrlOpen()}
                  aria-controls="home-queue-url-popover"
                  onClick={() => {
                    const opening = !homeQueueUrlOpen();
                    setHomeQueueUrlError("");
                    setHomeQueueUrlOpen(opening);
                    if (opening) requestAnimationFrame(() => homeQueueUrlInput?.focus());
                  }}
                >
                  <Plus size={19} />
                </button>
                <Show when={homeQueueUrlOpen()}>
                  <form
                    id="home-queue-url-popover"
                    class="home-queue-url-popover"
                    role="dialog"
                    aria-label="曲を追加"
                    onSubmit={addUrlToHomeQueue}
                    onKeyDown={(event) => {
                      if (event.key === "Escape") setHomeQueueUrlOpen(false);
                    }}
                  >
                    <div class="home-queue-url-popover-heading">
                      <strong>曲を追加</strong>
                    </div>
                    <div class="home-queue-url-form-row">
                      <div class="home-queue-url-input-wrap">
                        <input
                          ref={(element) => { homeQueueUrlInput = element; }}
                          id="home-queue-url-input"
                          type="url"
                          inputmode="url"
                          autocomplete="off"
                          maxlength="2048"
                          aria-label="楽曲URL"
                          placeholder="URLを入力"
                          value={homeQueueUrl()}
                          onInput={(event) => setHomeQueueUrl(event.currentTarget.value)}
                        />
                        <button class="home-queue-url-submit" type="submit" aria-label="キューに追加" title="キューに追加" disabled={homeQueueUrlPending() || !homeServerId() || !homeQueueUrl().trim()}>
                          <Play size={15} fill="currentColor" />
                        </button>
                      </div>
                    </div>
                    <Show when={homeQueueUrlError()}>
                      <p class="home-queue-url-error" role="alert">{homeQueueUrlError()}</p>
                    </Show>
                  </form>
                </Show>
              </div>
              <div class="home-track-list-viewport" ref={(element) => { homeTrackListViewport = element; }}>
                <div class="home-track-list-content" ref={observeHomeTrackList}>
                  <Show when={homeUserInVoice() && homeServer()}>{(server) => (
                    <div class="home-room-server" aria-label={`Connected to ${server().name}`}>
                      <span class="home-room-server-icon" aria-hidden="true">
                        <Show when={discordGuildIconUrl(server())} fallback={initials(server().name)}>
                          <img src={discordGuildIconUrl(server()) ?? undefined} alt="" />
                        </Show>
                      </span>
                      <strong>{server().name}</strong>
                      <Show when={homeVoiceMembers().length > 0}>
                        <div class="home-room-members" role="group" aria-label="People in the voice channel">
                          <For each={homeVoiceMembers().slice(0, 8)}>{(userId) => (
                            <img src={roomUserAvatarUrl(userId)} alt="" title={roomUserName(userId)} />
                          )}</For>
                          <Show when={homeVoiceMembers().length > 8}>
                            <span>+{homeVoiceMembers().length - 8}</span>
                          </Show>
                        </div>
                      </Show>
                    </div>
                  )}</Show>
                  <div class="track-list">
                    <Show when={homeCurrentTrack() || homeQueue().length > 0} fallback={
                      <Show when={loading()} fallback={<HomeRoomEmptyCard servers={servers()} server={homeServer()} connected={homeConnected()} />}>
                        <TrackRowsLoading />
                      </Show>
                    }>
                      <Show when={homeCurrentTrack()}>{(track) => (
                        <div class="track-row">
                          <div class="track-row-main">
                            <span class="track-row-index track-row-index--playing"><Play size={13} fill="currentColor" /></span>
                            <Artwork art={track().art} label={track().album} imageUrl={track().artworkUrl} />
                            <span class="track-row-copy"><strong>{track().title}</strong><span>Now playing <i>·</i> {track().artist} <i>·</i> {track().album}</span></span>
                          </div>
                          <Show when={track().requestedBy} fallback={<span class="track-requester-avatar-slot" />}>
                            {(userId) => <img class="track-requester-avatar" src={roomUserAvatarUrl(userId())} alt="" title={roomUserName(userId())} />}
                          </Show>
                          <span class="track-duration">{track().duration}</span>
                          <button class={`track-action ${isFavorite(track()) ? "is-liked" : ""}`} aria-label={isFavorite(track()) ? `Remove ${track().title} from favourites` : `Save ${track().title} to favourites`} aria-pressed={isFavorite(track())} disabled={favoritePending().has(favoriteMatchKey(track()))} onClick={() => void toggleSaved(track())}><Heart size={16} fill={isFavorite(track()) ? "currentColor" : "none"} /></button>
                        </div>
                      )}</Show>
                      <For each={homeQueue().slice(0, homeCurrentTrack() ? 5 : 6).map((entry) => entry.track)}>{(track, index) => (
                        <div class="track-row">
                          <div class="track-row-main">
                            <span class="track-row-index">{index() + (homeCurrentTrack() ? 2 : 1)}</span>
                            <Artwork art={track.art} label={track.album} imageUrl={track.artworkUrl} />
                            <span class="track-row-copy"><strong>{track.title}</strong><span>{track.artist} <i>·</i> {track.album}</span></span>
                          </div>
                          <Show when={track.requestedBy} fallback={<span class="track-requester-avatar-slot" />}>
                            {(userId) => <img class="track-requester-avatar" src={roomUserAvatarUrl(userId())} alt="" title={roomUserName(userId())} />}
                          </Show>
                          <span class="track-duration">{track.duration}</span>
                          <button class={`track-action ${isFavorite(track) ? "is-liked" : ""}`} aria-label={isFavorite(track) ? `Remove ${track.title} from favourites` : `Save ${track.title} to favourites`} aria-pressed={isFavorite(track)} disabled={favoritePending().has(favoriteMatchKey(track))} onClick={() => void toggleSaved(track)}><Heart size={16} fill={isFavorite(track) ? "currentColor" : "none"} /></button>
                        </div>
                      )}</For>
                    </Show>
                  </div>
                </div>
              </div>
            </section>
            <section class="content-section track-artwork-section home-recent-section" data-soft-reveal>
              <div class="section-heading"><h2>音葉で最近再生された曲</h2></div>
              <div class="track-artwork-grid">
                <Show when={homeRecentHistory().length > 0} fallback={<Show when={loading()} fallback={<div class="library-empty">No recent tracks across servers yet.</div>}><TrackArtworkLoading /></Show>}>
                  <For each={homeRecentHistory().slice(0, HOME_RECENT_DISPLAY_COUNT)}>{(record, index) => {
                    const track = toMusicTrack(record);
                    const server = servers().find((guild) => guild.id === record.guild_id);
                    return <TrackArtworkCard
                      track={track}
                      server={server}
                      revealDelayMs={(index() % 6) * 45}
                      onQueue={(item) => addToQueue(item, homeServerId(), homeSnapshot())}
                      onLike={toggleSaved}
                      onError={(message) => setNotice(message)}
                      isLiked={isFavorite}
                      isLikePending={(item) => favoritePending().has(favoriteMatchKey(item))}
                      canQueue={homeConnected()}
                    />;
                  }}</For>
                </Show>
              </div>
            </section>
          </Show>
        </div>
      </main>

      <footer class="player-bar" aria-label="Music player controls">
        <div class="player-center">
          <div class="player-controls">
            <button class={`player-control ${homeSnapshot()?.shuffle_enabled ? "control-active" : ""}`} aria-label="Toggle shuffle" aria-pressed={homeSnapshot()?.shuffle_enabled ?? false} disabled={!homeSnapshot() || !hasCurrentTrack() || commandBusy()} title="Shuffle the upcoming queue" onClick={() => void runCommand(toggleShuffle)}><Shuffle size={17} /></button>
            <button class="player-control" aria-label="Play previous track" title="Previous track is not available from the web player" disabled><SkipBack size={18} fill="currentColor" /></button>
            <button class="play-button" aria-label={isPlaying() ? "Pause" : "Play"} title="Pause and resume are not available from the web player" disabled><Show when={isPlaying()} fallback={<Play size={19} fill="currentColor" />}><Pause size={19} fill="currentColor" /></Show></button>
            <button class="player-control" aria-label="Skip to next track" title="Skip current track" disabled={!homeSnapshot() || !hasCurrentTrack() || commandBusy()} onClick={() => void runCommand(skipTrack)}><SkipForward size={18} fill="currentColor" /></button>
            <button class={`player-control ${homeSnapshot()?.loop_enabled ? "control-active" : ""}`} aria-label="Toggle loop" aria-pressed={homeSnapshot()?.loop_enabled ?? false} title="Toggle repeat for the current track" disabled={!homeSnapshot() || !hasCurrentTrack() || commandBusy()} onClick={() => void runCommand(toggleLoop)}><Repeat2 size={17} /></button>
          </div>
        </div>
        <div class="player-track">
          <Artwork art={selectedTrack().art} label={selectedTrack().album} imageUrl={selectedTrack().artworkUrl} />
          <div class="player-track-copy"><strong>{selectedTrack().title}</strong><span>{homeConnected() ? selectedTrack().artist : homeServer() ? "Bot disconnected" : selectedTrack().artist}</span></div>
          <div class="progress-row">
            <div class="progress-track" role="progressbar" aria-label="Playback progress" aria-valuemin="0" aria-valuemax="100" aria-valuenow={progress()} aria-valuetext={`${Math.round(progress())}% played`}>
              <span class="progress-fill" style={{ width: `${progress()}%` }} />
            </div>
          </div>
        </div>
        <div class="player-tools">
          <button class={`player-like ${homeCurrentTrack() && isFavorite(homeCurrentTrack()!) ? "is-liked" : ""}`} aria-label={homeCurrentTrack() && isFavorite(homeCurrentTrack()!) ? "Remove current track from favourites" : "Add current track to favourites"} aria-pressed={homeCurrentTrack() ? isFavorite(homeCurrentTrack()!) : false} disabled={!homeCurrentTrack() || favoritePending().has(favoriteMatchKey(homeCurrentTrack()!))} onClick={() => homeCurrentTrack() && void toggleSaved(homeCurrentTrack()!)}><Heart size={18} fill={homeCurrentTrack() && isFavorite(homeCurrentTrack()!) ? "currentColor" : "none"} /></button>
        </div>
      </footer>
    </div>
  );
}
