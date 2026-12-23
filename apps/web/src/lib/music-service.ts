import type { MusicTrack, QueueEntry } from "./music";

function apiOrigin(): string {
  const configured = import.meta.env.PUBLIC_WOTOHA_API_URL?.trim();
  if (configured) return configured.replace(/\/$/u, "");
  if (typeof window === "undefined") return "http://localhost:8787";
  // Local Astro dev/preview proxies /api to Wrangler. Keeping browser requests
  // same-origin avoids LAN clients needing direct access to port 8787 and also
  // keeps session cookies and WebSockets on the UI origin.
  return window.location.origin;
}

export function discordLoginUrl(): string {
  return `${apiOrigin()}/api/auth/discord`;
}

export interface CurrentUser {
  id: string;
  username: string;
  avatar: string | null;
}

export interface DiscordGuild {
  id: string;
  name: string;
  icon: string | null;
}

export interface PlaybackRecord {
  playback_id: string;
  source: string;
  source_id: string | null;
  isrc: string | null;
  request_source: string | null;
  request_source_id: string | null;
  request_url: string | null;
  source_url: string | null;
  title: string | null;
  artist: string | null;
  artwork_url: string | null;
  duration_ms: number | null;
  started_at_ms: number;
  ended_at_ms: number;
  played_ms: number;
  end_reason: string;
  enqueue_type: string;
  loop_count: number;
  requested_by?: string | null;
  requester_avatar_url?: string | null;
};

export interface PlaybackHistoryPage {
  items: PlaybackRecord[];
  next_cursor: string | null;
}

export interface FavoriteRecord {
  favorite_key: string;
  source: string;
  source_id: string | null;
  isrc: string | null;
  title: string;
  artist: string | null;
  artwork_url: string | null;
  source_url: string | null;
  duration_ms: number | null;
  liked_at_ms: number;
}

export interface MusicRoomSnapshot {
  schema_version: 1;
  guild_id: string;
  process_epoch: string;
  revision: number;
  updated_at_ms: number;
  connected: boolean;
  state: "playing" | "idle" | "offline";
  current: null | {
    playback_id: string;
    requester_id?: string | null;
    title: string | null;
    artist: string | null;
    artwork_url: string | null;
    source: string;
    duration_ms: number | null;
    position_ms: number | null;
    position_quality: "runtime_position" | "unavailable";
    playback_rate: number;
  };
  queue: Array<{
    entry_id: string;
    requester_id?: string | null;
    title: string | null;
    artist: string | null;
    artwork_url: string | null;
    source: string;
    duration_ms: number | null;
  }>;
  voice_members?: string[];
  queue_count: number;
  loop_enabled: boolean;
  shuffle_enabled: boolean;
  automix_enabled: boolean;
}

export interface RoomUserProfile {
  user_id: string;
  display_name?: string | null;
  avatar_url?: string | null;
}

export interface ActivityAuthContext {
  guild_id: string;
  channel_id: string;
  instance_id: string;
}

export interface ActivityAuthSession {
  activity_token: string;
  expires_at_ms: number;
  user: CurrentUser;
  guild: DiscordGuild;
}

export interface RecapTrack {
  title: string | null;
  artist: string | null;
  source?: string | null;
  source_id?: string | null;
  isrc?: string | null;
  source_url?: string | null;
  artwork_url?: string | null;
  playback_count?: number;
  played_ms?: number;
  listened_ms?: number;
  request_count?: number;
  loop_count?: number;
  loop_count_quality?: string;
}

export interface GuildRecap {
  schema_version: number;
  algorithm_version: string;
  generated_at_ms: number;
  period_start_ms: number;
  period_end_ms: number;
  data_available_from_ms: number | null;
  is_final: boolean;
  summary: {
    playback_count?: number;
    total_played_ms?: number;
    unique_track_count?: number;
    active_listener_count?: number;
    request_count?: number;
    top_tracks?: RecapTrack[];
    top_artists?: Array<{ artist: string; playback_count: number; played_ms: number }>;
    monthly?: Array<{ month: string | null; playback_count: number; played_ms: number }>;
    loop_replays?: { measured: number; estimated: number };
    unique_requesters?: number;
    top_listeners?: Array<{
      user_id: string;
      display_name?: string | null;
      avatar_url?: string | null;
      listened_ms: number;
      play_count: number;
    }>;
    top_requesters?: Array<{
      user_id: string;
      display_name?: string | null;
      avatar_url?: string | null;
      request_count: number;
      play_count?: number;
      loop_play_count?: number;
      measured_loop_play_count?: number;
      estimated_loop_play_count?: number;
      unique_track_count: number;
    }>;
    listening_coverage?: {
      available: boolean;
      record_count?: number;
      available_from_ms?: number | null;
      missing_data_is_zero?: boolean;
    };
  };
}

export interface UserRecap {
  schema_version: number;
  algorithm_version: string;
  generated_at_ms: number;
  period_start_ms: number;
  period_end_ms: number;
  data_available_from_ms: number | null;
  is_final: boolean;
  summary: {
    listening: {
      available: boolean;
      total_listened_ms: number | null;
      playback_count: number | null;
      unique_track_count: number | null;
      top_tracks: RecapTrack[];
      top_artists: Array<{ artist: string; playback_count: number; listened_ms: number }>;
      monthly: Array<{ month: string | null; playback_count: number; listened_ms: number }>;
      top_server: { guild_id: string; playback_count: number; listened_ms: number } | null;
      data_available_from_ms: number | null;
      missing_data_is_zero: boolean;
    };
    requests: {
      available: boolean;
      request_count: number;
      requested_played_ms: number;
      data_available_from_ms: number | null;
      top_tracks: RecapTrack[];
    };
  };
}

export interface RoomCommandResult<T = unknown> {
  command_id: string;
  ok: boolean;
  result: T | null;
  error: string | null;
}

const SOURCE_DISPLAY_NAMES: Record<string, string> = {
  youtube: "YouTube",
  yt: "YouTube",
  youtubemusic: "YouTube Music",
  ytmusic: "YouTube Music",
  soundcloud: "SoundCloud",
  soudcloud: "SoundCloud",
  spotify: "Spotify",
  applemusic: "Apple Music",
  bandcamp: "Bandcamp",
  niconico: "Niconico",
  nicovideo: "Niconico",
  twitch: "Twitch",
  vimeo: "Vimeo",
  x: "X",
  twitter: "X",
};

/** Display known provider IDs with their canonical brand casing, without changing stored IDs. */
export function musicSourceDisplayName(source: string | null | undefined): string | undefined {
  const value = source?.trim();
  if (!value) return undefined;
  const key = value.normalize("NFKC").toLowerCase().replace(/[\s._-]+/gu, "");
  return SOURCE_DISPLAY_NAMES[key] ?? value;
}

export class ApiError extends Error {
  constructor(readonly status: number, readonly code: string) {
    super(code);
    this.name = "ApiError";
  }
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const response = await fetch(`${apiOrigin()}${path}`, {
    ...init,
    credentials: "include",
    headers: { Accept: "application/json", ...init.headers },
  });
  const payload = await response.json().catch(() => ({})) as {
    error?: string | { code?: string };
  };
  const code = typeof payload.error === "string" ? payload.error : payload.error?.code;
  if (!response.ok) throw new ApiError(response.status, code ?? "request_failed");
  return payload as T;
}

export async function getCurrentUser(): Promise<{ user: CurrentUser; csrfToken: string }> {
  const result = await request<{ user: CurrentUser; csrf_token: string }>("/api/me");
  return { user: result.user, csrfToken: result.csrf_token };
}

export async function getActivityClientId(): Promise<string> {
  const result = await request<{ client_id: string }>("/api/activity/config");
  return result.client_id;
}

export async function createActivityAuthSession(code: string, context: ActivityAuthContext): Promise<ActivityAuthSession> {
  return request<ActivityAuthSession>("/api/activity/session", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ code, ...context }),
  });
}

export async function getGuilds(): Promise<DiscordGuild[]> {
  return (await request<{ guilds: DiscordGuild[] }>("/api/guilds")).guilds;
}

export async function getRoomSnapshot(guildId: string): Promise<MusicRoomSnapshot> {
  return request<MusicRoomSnapshot>(`/api/guilds/${encodeURIComponent(guildId)}`);
}

export async function getActivityRoomSnapshot(guildId: string, token: string): Promise<MusicRoomSnapshot> {
  return request<MusicRoomSnapshot>(`/api/guilds/${encodeURIComponent(guildId)}`, {
    headers: { Authorization: `Bearer ${token}` },
  });
}

export async function getRoomProfiles(guildId: string, userIds: string[]): Promise<RoomUserProfile[]> {
  const query = new URLSearchParams();
  const uniqueIds = [...new Set(userIds)].slice(0, 100);
  if (uniqueIds.length === 0) return [];
  for (const userId of uniqueIds) query.append("user_id", userId);
  const result = await request<{ profiles: RoomUserProfile[] }>(
    `/api/guilds/${encodeURIComponent(guildId)}/room-profiles?${query.toString()}`,
  );
  return result.profiles;
}

export async function getActivityRoomProfiles(guildId: string, userIds: string[], token: string): Promise<RoomUserProfile[]> {
  const query = new URLSearchParams();
  const uniqueIds = [...new Set(userIds)].slice(0, 100);
  if (uniqueIds.length === 0) return [];
  for (const userId of uniqueIds) query.append("user_id", userId);
  const result = await request<{ profiles: RoomUserProfile[] }>(
    `/api/guilds/${encodeURIComponent(guildId)}/room-profiles?${query.toString()}`,
    { headers: { Authorization: `Bearer ${token}` } },
  );
  return result.profiles;
}

export async function getHistory(guildId: string): Promise<PlaybackRecord[]> {
  return (await getHistoryPage(guildId)).items;
}

export async function getHistoryPage(guildId: string, cursor?: string): Promise<PlaybackHistoryPage> {
  const query = new URLSearchParams({ limit: "100" });
  if (cursor) query.set("cursor", cursor);
  return request<PlaybackHistoryPage>(`/api/guilds/${encodeURIComponent(guildId)}/history?${query.toString()}`);
}

export async function getMyHistoryPage(cursor?: string): Promise<PlaybackHistoryPage> {
  const query = new URLSearchParams({ limit: "100" });
  if (cursor) query.set("cursor", cursor);
  return request<PlaybackHistoryPage>(`/api/me/history?${query.toString()}`);
}

export async function getFavorites(): Promise<FavoriteRecord[]> {
  return (await request<{ favorites: FavoriteRecord[] }>("/api/me/favorites")).favorites;
}

export async function saveFavorite(csrfToken: string, track: MusicTrack): Promise<FavoriteRecord> {
  const result = await request<{ favorite: FavoriteRecord }>("/api/me/favorites", {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-CSRF-Token": csrfToken },
    body: JSON.stringify({
      source: track.source ?? track.album,
      source_id: track.sourceId ?? null,
      isrc: track.isrc ?? null,
      title: track.title,
      artist: track.artist,
      artwork_url: track.artworkUrl ?? null,
      source_url: track.sourceUrl ?? null,
      duration_ms: track.durationMs ?? null,
    }),
  });
  return result.favorite;
}

export async function deleteFavorite(csrfToken: string, favoriteKey: string): Promise<void> {
  await request(`/api/me/favorites/${encodeURIComponent(favoriteKey)}`, {
    method: "DELETE",
    headers: { "X-CSRF-Token": csrfToken },
  });
}

export async function getGuildRecap(guildId: string, year = new Date().getFullYear()): Promise<GuildRecap | null> {
  try {
    return (await request<{ recap: GuildRecap }>(`/api/guilds/${encodeURIComponent(guildId)}/recaps/${year}`)).recap;
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) return null;
    throw error;
  }
}

export async function getMyRecap(year = new Date().getFullYear()): Promise<UserRecap | null> {
  try {
    return (await request<{ recap: UserRecap }>(`/api/me/recaps/${year}`)).recap;
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) return null;
    throw error;
  }
}

async function command<T = unknown>(
  path: string,
  guildId: string,
  csrfToken: string,
  snapshot: MusicRoomSnapshot,
  extra: Record<string, unknown> = {},
): Promise<RoomCommandResult<T>> {
  if (!snapshot.process_epoch || !Number.isSafeInteger(snapshot.revision)) {
    throw new ApiError(409, "room_state_unavailable");
  }
  return request<RoomCommandResult<T>>(path.replace(":guildId", encodeURIComponent(guildId)), {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-CSRF-Token": csrfToken },
    body: JSON.stringify({
      command_id: createCommandId(),
      process_epoch: snapshot.process_epoch,
      revision: snapshot.revision,
      ...extra,
    }),
  });
}

function createCommandId(): string {
  try {
    if (typeof globalThis.crypto?.randomUUID === "function") {
      return globalThis.crypto.randomUUID();
    }
  } catch {
    // randomUUID is restricted to secure contexts in some browsers.
  }

  const bytes = new Uint8Array(16);
  try {
    globalThis.crypto.getRandomValues(bytes);
  } catch {
    // Command IDs are idempotency keys, not credentials. Keep LAN HTTP usable
    // on older browsers that expose neither randomUUID nor getRandomValues.
    for (let index = 0; index < bytes.length; index += 1) {
      bytes[index] = Math.floor(Math.random() * 256);
    }
  }
  bytes[6] = ((bytes[6] ?? 0) & 0x0f) | 0x40;
  bytes[8] = ((bytes[8] ?? 0) & 0x3f) | 0x80;
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export async function enqueueTrack(
  guildId: string,
  csrfToken: string,
  snapshot: MusicRoomSnapshot,
  track: MusicTrack,
): Promise<void> {
  if (!track.sourceUrl) return Promise.reject(new ApiError(400, "source_url_unavailable"));
  await command("/api/guilds/:guildId/queue", guildId, csrfToken, snapshot, { url: track.sourceUrl });
}

export const skipTrack = (guildId: string, csrfToken: string, snapshot: MusicRoomSnapshot) =>
  command("/api/guilds/:guildId/playback/skip", guildId, csrfToken, snapshot);

export const toggleLoop = (guildId: string, csrfToken: string, snapshot: MusicRoomSnapshot) =>
  command<{ enabled: boolean }>("/api/guilds/:guildId/playback/loop", guildId, csrfToken, snapshot);

export const toggleShuffle = (guildId: string, csrfToken: string, snapshot: MusicRoomSnapshot) =>
  command("/api/guilds/:guildId/playback/shuffle", guildId, csrfToken, snapshot);

async function activityCommand<T = unknown>(
  path: string,
  guildId: string,
  token: string,
  snapshot: MusicRoomSnapshot,
  extra: Record<string, unknown> = {},
): Promise<RoomCommandResult<T>> {
  if (!snapshot.process_epoch || !Number.isSafeInteger(snapshot.revision)) {
    throw new ApiError(409, "room_state_unavailable");
  }
  return request<RoomCommandResult<T>>(path.replace(":guildId", encodeURIComponent(guildId)), {
    method: "POST",
    headers: { "Content-Type": "application/json", Authorization: `Bearer ${token}` },
    body: JSON.stringify({
      command_id: createCommandId(),
      process_epoch: snapshot.process_epoch,
      revision: snapshot.revision,
      ...extra,
    }),
  });
}

export async function enqueueActivityTrack(guildId: string, token: string, snapshot: MusicRoomSnapshot, track: MusicTrack): Promise<void> {
  if (!track.sourceUrl) return Promise.reject(new ApiError(400, "source_url_unavailable"));
  await activityCommand("/api/guilds/:guildId/queue", guildId, token, snapshot, { url: track.sourceUrl });
}

export const skipActivityTrack = (guildId: string, token: string, snapshot: MusicRoomSnapshot) =>
  activityCommand("/api/guilds/:guildId/playback/skip", guildId, token, snapshot);

export const toggleActivityLoop = (guildId: string, token: string, snapshot: MusicRoomSnapshot) =>
  activityCommand<{ enabled: boolean }>("/api/guilds/:guildId/playback/loop", guildId, token, snapshot);

export const toggleActivityShuffle = (guildId: string, token: string, snapshot: MusicRoomSnapshot) =>
  activityCommand("/api/guilds/:guildId/playback/shuffle", guildId, token, snapshot);

export async function logout(csrfToken: string): Promise<void> {
  await request("/api/auth/logout", {
    method: "POST",
    headers: { "X-CSRF-Token": csrfToken },
  });
}

export function subscribeToRoom(
  guildId: string,
  onSnapshot: (snapshot: MusicRoomSnapshot) => void,
  onConnection: (connected: boolean) => void,
): () => void {
  let closed = false;
  let socket: WebSocket | undefined;
  let reconnectTimer: ReturnType<typeof setTimeout> | undefined;
  let retries = 0;

  const connect = () => {
    if (closed) return;
  const url = new URL(`${apiOrigin()}/api/guilds/${encodeURIComponent(guildId)}/ws`);
    url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
    socket = new WebSocket(url);
    socket.onopen = () => {
      retries = 0;
    };
    socket.onmessage = (event) => {
      if (typeof event.data !== "string") return;
      try {
        const payload = JSON.parse(event.data) as { type?: string; snapshot?: MusicRoomSnapshot; connected?: boolean };
        if (payload.type === "snapshot" && payload.snapshot) onSnapshot(payload.snapshot);
        if (payload.type === "connection") onConnection(payload.connected === true);
      } catch {
        // Ignore malformed or future-version messages and keep the room connected.
      }
    };
    socket.onclose = () => {
      if (closed) return;
      retries = Math.min(retries + 1, 6);
      reconnectTimer = setTimeout(connect, Math.min(500 * 2 ** retries, 15_000));
    };
    socket.onerror = () => socket?.close();
  };

  connect();
  return () => {
    closed = true;
    if (reconnectTimer) clearTimeout(reconnectTimer);
    socket?.close();
  };
}

export function toMusicTrack(record: PlaybackRecord): MusicTrack {
  const durationMs = record.duration_ms;
  const minutes = durationMs === null ? null : Math.floor(durationMs / 60_000);
  const seconds = durationMs === null ? null : Math.floor(durationMs / 1_000) % 60;
  return {
    id: record.playback_id,
    title: record.title?.trim() || "Unknown track",
    artist: record.artist?.trim() || "Unknown artist",
    album: musicSourceDisplayName(record.source) ?? "Music room",
    source: record.source,
    sourceId: record.source_id,
    isrc: record.isrc,
    durationMs,
    duration: minutes === null || seconds === null ? "—" : `${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`,
    art: "blue-hour",
    artworkUrl: record.artwork_url ?? undefined,
    // The actual provider page is preferred. Older/imported history can lack
    // it while retaining the URL originally supplied to /play; that URL is
    // still a valid input for the bot's resolver.
    sourceUrl: safePageUrl(record.source_url) ?? safePageUrl(record.request_url),
    requestedBy: record.requested_by ?? null,
    requesterAvatarUrl: record.requester_avatar_url ?? undefined,
  };
}

export function toRoomTrack(snapshot: MusicRoomSnapshot): MusicTrack | null {
  const current = snapshot.current;
  if (!current) return null;
  const durationMs = current.duration_ms;
  const minutes = durationMs === null ? null : Math.floor(durationMs / 60_000);
  const seconds = durationMs === null ? null : Math.floor(durationMs / 1_000) % 60;
  return {
    id: current.playback_id,
    title: current.title?.trim() || "Unknown track",
    artist: current.artist?.trim() || "Unknown artist",
    album: musicSourceDisplayName(current.source) ?? "Music room",
    source: current.source,
    sourceId: null,
    isrc: null,
    durationMs,
    duration: minutes === null || seconds === null ? "—" : `${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`,
    art: "blue-hour",
    artworkUrl: current.artwork_url ?? undefined,
    requestedBy: current.requester_id ?? null,
  };
}

export function toFavoriteTrack(favorite: FavoriteRecord): MusicTrack {
  const durationMs = favorite.duration_ms;
  const minutes = durationMs === null ? null : Math.floor(durationMs / 60_000);
  const seconds = durationMs === null ? null : Math.floor(durationMs / 1_000) % 60;
  return {
    id: favorite.favorite_key,
    title: favorite.title,
    artist: favorite.artist?.trim() || "Unknown artist",
    album: musicSourceDisplayName(favorite.source) ?? "Music room",
    source: favorite.source,
    sourceId: favorite.source_id,
    isrc: favorite.isrc,
    durationMs,
    duration: minutes === null || seconds === null ? "—" : `${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`,
    art: "blue-hour",
    artworkUrl: favorite.artwork_url ?? undefined,
    sourceUrl: safePageUrl(favorite.source_url),
  };
}

export function toQueueEntries(snapshot: MusicRoomSnapshot): QueueEntry[] {
  return snapshot.queue.map((item) => {
    const durationMs = item.duration_ms;
    const minutes = durationMs === null ? null : Math.floor(durationMs / 60_000);
    const seconds = durationMs === null ? null : Math.floor(durationMs / 1_000) % 60;
    return {
      key: item.entry_id,
      track: {
        id: item.entry_id,
        title: item.title?.trim() || "Unknown track",
        artist: item.artist?.trim() || "Unknown artist",
        album: musicSourceDisplayName(item.source) ?? "Music room",
        source: item.source,
        sourceId: null,
        isrc: null,
        durationMs,
        duration: minutes === null || seconds === null ? "—" : `${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`,
        art: "blue-hour",
        artworkUrl: item.artwork_url ?? undefined,
        requestedBy: item.requester_id ?? null,
      },
    };
  });
}

function safePageUrl(value: string | null): string | undefined {
  if (!value) return undefined;
  try {
    const url = new URL(value);
    return url.protocol === "https:" && !url.username && !url.password ? url.href : undefined;
  } catch {
    return undefined;
  }
}

export function discordAvatarUrl(user: CurrentUser): string | undefined {
  if (!user.avatar) return undefined;
  const extension = user.avatar.startsWith("a_") ? "gif" : "png";
  return `https://cdn.discordapp.com/avatars/${encodeURIComponent(user.id)}/${encodeURIComponent(user.avatar)}.${extension}?size=64`;
}

export function discordGuildIconUrl(guild: DiscordGuild): string | undefined {
  if (!guild.icon) return undefined;
  return `https://cdn.discordapp.com/icons/${encodeURIComponent(guild.id)}/${encodeURIComponent(guild.icon)}.png?size=64`;
}
