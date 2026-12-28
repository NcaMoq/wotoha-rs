import type { Env, PlaybackEvent, RoomCommand, RoomSnapshot } from "./types";
import {
  beginDiscordOAuth,
  clearSessionCookie,
  completeDiscordOAuth,
  constantTimeSecretEqual,
  createActivitySessionToken,
  createDevelopmentSession,
  discordGuildsForSession,
  invalidateGuildMembershipCache,
  HttpError,
  isLocalDevelopment,
  isAllowedWebOrigin,
  randomToken,
  requireSession,
  resolveSession,
  resolveActivitySession,
  setSessionCookie,
  verifyCsrf,
} from "./security";
import { GuildRoom } from "./durable-room";

export { GuildRoom };

const JSON_HEADERS = { "Content-Type": "application/json; charset=utf-8", "Cache-Control": "no-store" };
const MAX_BODY_BYTES = 1_000_000;
const MAX_ACTIVITY_ARTWORK_BYTES = 5 * 1024 * 1024;
const DISCORD_PROFILE_TTL_MS = 15 * 60 * 1000;
const DISCORD_API = "https://discord.com/api/v10";
const ACTIVITY_ARTWORK_HOSTS = new Set([
  "i.ytimg.com",
  "img.youtube.com",
  "pbs.twimg.com",
  "cdn.discordapp.com",
  "media.discordapp.net",
  "nicovideo.cdn.nimg.jp",
  "tn.smilevideo.jp",
  "i.vimeocdn.com",
  "static-cdn.jtvnw.net",
  "i.scdn.co",
]);
const ACTIVITY_ARTWORK_HOST_SUFFIXES = ["sndcdn.com", "bcbits.com"];
const ACTIVITY_ARTWORK_CONTENT_TYPES = new Set([
  "image/avif",
  "image/bmp",
  "image/gif",
  "image/jpeg",
  "image/png",
  "image/webp",
]);
const HISTORY_ID_PATTERN = /^[A-Za-z0-9_-]{22}$/u;
const HISTORY_MAX_BYTES = 1024 * 1024;
const PARKED_PAGES = new Set(["/login", "/servers", "/history", "/likes", "/replay", "/discover", "/activity"]);

interface SessionHistoryEntry {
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

interface SessionHistoryPayload {
  schema_version: number;
  revision: number;
  created_at_ms: number;
  updated_at_ms: number;
  total_played_ms: number;
  play_count: number;
  dropped_count: number;
  entries: SessionHistoryEntry[];
}

interface GuildMemberProfile {
  user_id: string;
  display_name: string;
  avatar_url: string;
  updated_at_ms: number;
}

interface DiscordGuildMemberResponse {
  nick?: unknown;
  avatar?: unknown;
  user?: {
    id?: unknown;
    username?: unknown;
    global_name?: unknown;
    avatar?: unknown;
    discriminator?: unknown;
  };
}

interface DiscordUserResponse {
  id?: unknown;
  username?: unknown;
  global_name?: unknown;
  avatar?: unknown;
  discriminator?: unknown;
}

function json(value: unknown, status = 200, headers?: HeadersInit): Response {
  const responseHeaders = new Headers(JSON_HEADERS);
  if (headers) new Headers(headers).forEach((value, key) => responseHeaders.set(key, value));
  return new Response(JSON.stringify(value), { status, headers: responseHeaders });
}

function parseActivityArtworkUrl(value: string): URL | null {
  if (!value || value.length > 2048) return null;
  try {
    const url = new URL(value);
    const host = url.hostname.toLowerCase();
    const allowedHost = ACTIVITY_ARTWORK_HOSTS.has(host) || ACTIVITY_ARTWORK_HOST_SUFFIXES.some((suffix) => host === suffix || host.endsWith(`.${suffix}`));
    if (!allowedHost || url.protocol !== "https:" || url.port || url.username || url.password) return null;
    return url;
  } catch {
    return null;
  }
}

async function activityArtwork(request: Request): Promise<Response> {
  if (request.method !== "GET") return new Response(null, { status: 405, headers: { Allow: "GET" } });
  const source = new URL(request.url).searchParams.get("url");
  const target = source ? parseActivityArtworkUrl(source) : null;
  if (!target) return new Response(null, { status: 400 });

  try {
    const upstream = await fetch(target, {
      headers: { Accept: "image/avif,image/webp,image/apng,image/svg+xml,image/*" },
      redirect: "manual",
      signal: AbortSignal.timeout(8_000),
    });
    if (!upstream.ok || upstream.status >= 300) return new Response(null, { status: 404 });
    const contentType = upstream.headers.get("Content-Type")?.split(";", 1)[0]?.trim().toLowerCase() ?? "";
    if (!ACTIVITY_ARTWORK_CONTENT_TYPES.has(contentType)) return new Response(null, { status: 415 });
    const declaredLength = Number(upstream.headers.get("Content-Length"));
    if (Number.isFinite(declaredLength) && declaredLength > MAX_ACTIVITY_ARTWORK_BYTES) return new Response(null, { status: 413 });
    if (!upstream.body) return new Response(null, { status: 404 });

    const reader = upstream.body.getReader();
    const chunks: Uint8Array[] = [];
    let totalBytes = 0;
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      totalBytes += value.byteLength;
      if (totalBytes > MAX_ACTIVITY_ARTWORK_BYTES) {
        await reader.cancel();
        return new Response(null, { status: 413 });
      }
      chunks.push(value);
    }

    const body = new Uint8Array(totalBytes);
    let offset = 0;
    for (const chunk of chunks) {
      body.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return new Response(body, {
      headers: {
        "Content-Type": contentType,
        "Cache-Control": "public, max-age=3600, s-maxage=86400, stale-while-revalidate=604800",
        "X-Content-Type-Options": "nosniff",
      },
    });
  } catch {
    return new Response(null, { status: 502 });
  }
}

function discordAvatarUrl(guildId: string, userId: string, guildAvatar: string | null, userAvatar: string | null, discriminator: string | null): string {
  const extension = (hash: string) => hash.startsWith("a_") ? "gif" : "png";
  if (guildAvatar) {
    return `https://cdn.discordapp.com/guilds/${guildId}/users/${userId}/avatars/${encodeURIComponent(guildAvatar)}.${extension(guildAvatar)}?size=128`;
  }
  if (userAvatar) {
    return `https://cdn.discordapp.com/avatars/${userId}/${encodeURIComponent(userAvatar)}.${extension(userAvatar)}?size=128`;
  }
  let index: number;
  if (discriminator && discriminator !== "0" && /^\d+$/u.test(discriminator)) {
    index = Number(discriminator) % 5;
  } else {
    try { index = Number((BigInt(userId) >> 22n) % 6n); } catch { index = 0; }
  }
  return `https://cdn.discordapp.com/embed/avatars/${index}.png`;
}

async function fetchDiscordProfileResponse(url: string, token: string): Promise<Response> {
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const response = await fetch(url, {
      headers: { Authorization: `Bot ${token}`, Accept: "application/json" },
      signal: AbortSignal.timeout(4_000),
    });
    if (response.status !== 429 || attempt === 2) return response;

    const body = await response.clone().json().catch(() => null) as { retry_after?: unknown } | null;
    const headerDelay = Number(response.headers.get("Retry-After"));
    const bodyDelay = typeof body?.retry_after === "number" ? body.retry_after : 0;
    const delayMs = Math.ceil(Math.max(
      Number.isFinite(headerDelay) ? headerDelay * 1_000 : 0,
      bodyDelay * 1_000,
    ));
    // Avoid holding a Worker request for an unusually long Discord rate limit.
    if (delayMs <= 0 || delayMs > 2_000) return response;
    await new Promise((resolve) => setTimeout(resolve, delayMs + 50));
  }
  throw new Error("discord_profile_retry_exhausted");
}

async function fetchGuildMemberProfile(env: Env, guildId: string, userId: string): Promise<GuildMemberProfile | null> {
  const token = env.DISCORD_BOT_TOKEN?.trim();
  if (!token) return null;
  try {
    const response = await fetchDiscordProfileResponse(`https://discord.com/api/v10/guilds/${guildId}/members/${userId}`, token);
    if (response.ok) {
      const member = await response.json() as DiscordGuildMemberResponse;
      const user = member.user;
      if (!user || user.id !== userId || typeof user.username !== "string" || !user.username.trim()) return null;
      const globalName = typeof user.global_name === "string" && user.global_name.trim() ? user.global_name.trim() : null;
      const nickname = typeof member.nick === "string" && member.nick.trim() ? member.nick.trim() : null;
      const username = user.username.trim();
      const guildAvatar = typeof member.avatar === "string" ? member.avatar : null;
      const userAvatar = typeof user.avatar === "string" ? user.avatar : null;
      const discriminator = typeof user.discriminator === "string" ? user.discriminator : null;
      return {
        user_id: userId,
        display_name: nickname ?? globalName ?? username,
        avatar_url: discordAvatarUrl(guildId, userId, guildAvatar, userAvatar, discriminator),
        updated_at_ms: Date.now(),
      };
    }

    // A historical requester may no longer be in this guild, or this Worker may
    // use a development Bot that is not installed there. Keep their global name
    // and avatar available through Discord's user endpoint in either case.
    if (response.status !== 403 && response.status !== 404) return null;
    const userResponse = await fetchDiscordProfileResponse(`https://discord.com/api/v10/users/${userId}`, token);
    if (!userResponse.ok) return null;
    const user = await userResponse.json() as DiscordUserResponse;
    if (user.id !== userId || typeof user.username !== "string" || !user.username.trim()) return null;
    const globalName = typeof user.global_name === "string" && user.global_name.trim() ? user.global_name.trim() : null;
    const username = user.username.trim();
    const userAvatar = typeof user.avatar === "string" ? user.avatar : null;
    const discriminator = typeof user.discriminator === "string" ? user.discriminator : null;
    return {
      user_id: userId,
      display_name: globalName ?? username,
      avatar_url: discordAvatarUrl(guildId, userId, null, userAvatar, discriminator),
      updated_at_ms: Date.now(),
    };
  } catch {
    return null;
  }
}

async function attachRecapProfiles(env: Env, guildId: string, summary: unknown, persistProfiles = true): Promise<unknown> {
  if (!summary || typeof summary !== "object" || Array.isArray(summary)) return summary;
  const recap = summary as Record<string, unknown>;
  const userIds = [...new Set(["top_listeners", "top_requesters"].flatMap((key) => {
    const entries = recap[key];
    if (!Array.isArray(entries)) return [];
    return entries.flatMap((entry) => {
      if (!entry || typeof entry !== "object") return [];
      const userId = (entry as Record<string, unknown>).user_id;
      return typeof userId === "string" && /^\d{1,20}$/u.test(userId) ? [userId] : [];
    });
  }))];
  if (userIds.length === 0) return recap;

  const placeholders = userIds.map((_, index) => `?${index + 2}`).join(", ");
  const now = Date.now();
  const profiles = await env.DB.prepare(
    `SELECT user_id, display_name, avatar_url, updated_at_ms FROM guild_member_profiles
      WHERE guild_id = ?1 AND user_id IN (${placeholders})`,
  ).bind(guildId, ...userIds).all<GuildMemberProfile>();
  const byUser = new Map(profiles.results.map((profile) => [profile.user_id, profile]));
  const refreshIds = userIds.filter((userId) => {
    const profile = byUser.get(userId);
    return !profile || now - profile.updated_at_ms >= DISCORD_PROFILE_TTL_MS;
  });

  if (env.DISCORD_BOT_TOKEN && refreshIds.length > 0) {
    let cursor = 0;
    const refreshed: GuildMemberProfile[] = [];
    const refreshWorker = async () => {
      while (cursor < refreshIds.length) {
        const userId = refreshIds[cursor++];
        if (!userId) continue;
        const profile = await fetchGuildMemberProfile(env, guildId, userId);
        if (profile) {
          byUser.set(userId, profile);
          refreshed.push(profile);
        }
      }
    };
    await Promise.all(Array.from({ length: Math.min(4, refreshIds.length) }, refreshWorker));
    if (persistProfiles && refreshed.length > 0) {
      await env.DB.batch(refreshed.map((profile) => env.DB.prepare(
        `INSERT INTO guild_member_profiles (guild_id, user_id, display_name, avatar_url, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(guild_id, user_id) DO UPDATE SET
           display_name = excluded.display_name,
           avatar_url = excluded.avatar_url,
           updated_at_ms = excluded.updated_at_ms`,
      ).bind(guildId, profile.user_id, profile.display_name, profile.avatar_url, profile.updated_at_ms)));
    }
  }

  const missingIds = userIds.filter((userId) => !byUser.has(userId));
  if (missingIds.length > 0) {
    const sessionPlaceholders = missingIds.map((_, index) => `?${index + 2}`).join(", ");
    const sessions = await env.DB.prepare(
      `SELECT user_id, username, avatar FROM sessions
        WHERE expires_at_ms > ?1 AND user_id IN (${sessionPlaceholders})
        ORDER BY created_at_ms DESC`,
    ).bind(now, ...missingIds).all<{ user_id: string; username: string; avatar: string | null }>();
    for (const session of sessions.results) {
      if (byUser.has(session.user_id)) continue;
      const avatarUrl = session.avatar
        ? `https://cdn.discordapp.com/avatars/${session.user_id}/${encodeURIComponent(session.avatar)}.${session.avatar.startsWith("a_") ? "gif" : "png"}?size=128`
        : discordAvatarUrl(guildId, session.user_id, null, null, null);
      byUser.set(session.user_id, {
        user_id: session.user_id,
        display_name: session.username,
        avatar_url: avatarUrl,
        updated_at_ms: now,
      });
    }
  }

  const withProfiles = (value: unknown): unknown => {
    if (!Array.isArray(value)) return value;
    return value.map((entry) => {
      if (!entry || typeof entry !== "object") return entry;
      const record = entry as Record<string, unknown>;
      const profile = typeof record.user_id === "string" ? byUser.get(record.user_id) : undefined;
      if (!profile) return entry;
      return {
        ...record,
        display_name: profile.display_name,
        avatar_url: profile.avatar_url,
      };
    });
  };
  return {
    ...recap,
    top_listeners: withProfiles(recap.top_listeners),
    top_requesters: withProfiles(recap.top_requesters),
  };
}

function errorResponse(error: unknown): Response {
  if (error instanceof HttpError) return json({ error: { code: error.code } }, error.status);
  console.error("request failed", error instanceof Error ? error.name : "unknown");
  return json({ error: { code: "internal_error" } }, 500);
}

async function createActivitySession(request: Request, env: Env): Promise<Response> {
  if (!env.DISCORD_CLIENT_ID || !env.DISCORD_CLIENT_SECRET || !env.DISCORD_BOT_TOKEN || !env.SESSION_ENCRYPTION_KEY) {
    throw new HttpError(503, "activity_auth_not_configured");
  }
  if (!request.headers.get("Content-Type")?.toLowerCase().startsWith("application/json")) {
    throw new HttpError(415, "content_type_required");
  }
  const payload = await readJson(request);
  if (!payload || typeof payload !== "object" || Array.isArray(payload)) throw new HttpError(400, "invalid_activity_auth");
  const body = payload as Record<string, unknown>;
  const code = body.code;
  const guildId = body.guild_id;
  const channelId = body.channel_id;
  const instanceId = body.instance_id;
  if (
    typeof code !== "string" || code.length < 1 || code.length > 2048 ||
    typeof guildId !== "string" || !/^\d{1,20}$/u.test(guildId) ||
    typeof channelId !== "string" || !/^\d{1,20}$/u.test(channelId) ||
    typeof instanceId !== "string" || instanceId.length < 1 || instanceId.length > 256 ||
    !/^[\w-]+$/u.test(instanceId)
  ) throw new HttpError(400, "invalid_activity_context");

  const tokenResponse = await fetch(`${DISCORD_API}/oauth2/token`, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      client_id: env.DISCORD_CLIENT_ID,
      client_secret: env.DISCORD_CLIENT_SECRET,
      grant_type: "authorization_code",
      code,
    }),
  });
  if (!tokenResponse.ok) throw new HttpError(401, "activity_authorization_failed");
  const tokenBody = await tokenResponse.json<{
    access_token?: unknown;
    token_type?: unknown;
    scope?: unknown;
  }>();
  if (
    typeof tokenBody.access_token !== "string" || tokenBody.access_token.length > 4096 ||
    typeof tokenBody.scope !== "string" || !tokenBody.scope.split(" ").includes("identify")
  ) throw new HttpError(502, "activity_authorization_invalid");

  const userResponse = await fetch(`${DISCORD_API}/users/@me`, {
    headers: { Authorization: `Bearer ${tokenBody.access_token}` },
  });
  if (!userResponse.ok) throw new HttpError(502, "activity_identity_unavailable");
  const user = await userResponse.json<DiscordUserResponse & { global_name?: unknown }>();
  if (
    typeof user.id !== "string" || !/^\d{1,20}$/u.test(user.id) ||
    typeof user.username !== "string" || user.username.length < 1 || user.username.length > 128 ||
    (user.avatar !== null && user.avatar !== undefined && typeof user.avatar !== "string")
  ) throw new HttpError(502, "activity_identity_invalid");

  const instanceResponse = await fetch(
    `${DISCORD_API}/applications/${encodeURIComponent(env.DISCORD_CLIENT_ID)}/activity-instances/${encodeURIComponent(instanceId)}`,
    { headers: { Authorization: `Bot ${env.DISCORD_BOT_TOKEN}` } },
  );
  if (instanceResponse.status === 404) throw new HttpError(403, "activity_instance_not_found");
  if (!instanceResponse.ok) throw new HttpError(502, "activity_instance_unavailable");
  const instance = await instanceResponse.json<{
    application_id?: unknown;
    instance_id?: unknown;
    location?: { kind?: unknown; guild_id?: unknown; channel_id?: unknown };
    users?: unknown;
  }>();
  if (
    instance.application_id !== env.DISCORD_CLIENT_ID || instance.instance_id !== instanceId ||
    instance.location?.kind !== "gc" || instance.location.guild_id !== guildId ||
    instance.location.channel_id !== channelId || !Array.isArray(instance.users) ||
    !instance.users.includes(user.id)
  ) throw new HttpError(403, "activity_instance_forbidden");

  const installedGuild = await env.DB.prepare(
    "SELECT guild_id FROM guild_settings WHERE guild_id = ?1 AND bot_installed = 1",
  ).bind(guildId).first<{ guild_id: string }>();
  if (!installedGuild) throw new HttpError(404, "guild_not_found");

  let guild = { id: guildId, name: "サーバー", icon: null as string | null };
  try {
    const guildResponse = await fetch(`${DISCORD_API}/guilds/${guildId}`, {
      headers: { Authorization: `Bot ${env.DISCORD_BOT_TOKEN}` },
    });
    if (guildResponse.ok) {
      const details = await guildResponse.json<{ id?: unknown; name?: unknown; icon?: unknown }>();
      if (details.id === guildId && typeof details.name === "string") {
        guild = { id: guildId, name: details.name.slice(0, 128), icon: typeof details.icon === "string" ? details.icon : null };
      }
    }
  } catch {
    // The Activity can still open with a generic guild label if Discord's guild endpoint is transiently unavailable.
  }

  const username = typeof user.global_name === "string" && user.global_name.length > 0
    ? user.global_name.slice(0, 128)
    : user.username;
  const avatar = typeof user.avatar === "string" ? user.avatar : null;
  const session = await createActivitySessionToken(env, {
    userId: user.id,
    username,
    avatar,
    guildId,
    channelId,
    instanceId,
  });
  return json({
    activity_token: session.token,
    expires_at_ms: session.expiresAtMs,
    user: { id: user.id, username, avatar },
    guild,
  });
}

async function readJson(request: Request): Promise<unknown> {
  const contentLength = Number(request.headers.get("Content-Length") ?? 0);
  if (contentLength > MAX_BODY_BYTES) throw new HttpError(413, "payload_too_large");
  const raw = await request.text();
  if (new TextEncoder().encode(raw).byteLength > MAX_BODY_BYTES) throw new HttpError(413, "payload_too_large");
  try { return JSON.parse(raw) as unknown; } catch { throw new HttpError(400, "invalid_json"); }
}

function guildIdFrom(path: string, prefix = "/api/guilds/"): string {
  const remainder = path.slice(prefix.length);
  const guildId = remainder.split("/")[0] ?? "";
  if (!/^\d{1,20}$/u.test(guildId)) throw new HttpError(400, "invalid_guild_id");
  return guildId;
}

async function requireGuildAccess(request: Request, env: Env, guildId: string) {
  const session = requireSession(await resolveSession(request, env));
  const isReadOnlyRequest = request.method === "GET" && !new URL(request.url).pathname.endsWith("/ws");
  const guilds = await discordGuildsForSession(env, session, {
    allowStaleOnFailure: isReadOnlyRequest,
    requireFresh: !isReadOnlyRequest,
  });
  const guild = guilds.find((item) => item.id === guildId);
  if (!guild) throw new HttpError(403, "guild_forbidden");
  const installed = await env.DB.prepare(
    "SELECT guild_id FROM guild_settings WHERE guild_id = ?1 AND bot_installed = 1",
  ).bind(guildId).first<{ guild_id: string }>();
  if (!installed) throw new HttpError(404, "guild_not_found");
  return { session, guild, isManager: session.authMode === "development" || hasManageGuildPermission(guild.permissions) };
}

function hasManageGuildPermission(permissions: string): boolean {
  try {
    const value = BigInt(permissions);
    return (value & ((1n << 3n) | (1n << 5n))) !== 0n;
  } catch { return false; }
}

async function verifyInternal(request: Request, env: Env): Promise<void> {
  const configured = env.INTERNAL_BOT_TOKEN;
  const supplied = request.headers.get("Authorization")?.replace(/^Bearer\s+/iu, "") ?? "";
  if (!configured || configured.length < 32 || !constantTimeSecretEqual(supplied, configured)) {
    throw new HttpError(401, "internal_unauthorized");
  }
}

function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  if (value && typeof value === "object") {
    const object = value as Record<string, unknown>;
    return `{${Object.keys(object).sort().map((key) => `${JSON.stringify(key)}:${canonical(object[key])}`).join(",")}}`;
  }
  return JSON.stringify(value);
}

async function sha256Hex(value: string): Promise<string> {
  const hash = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(value));
  return [...new Uint8Array(hash)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
}

function isSafeArtworkUrl(value: unknown): value is string | null | undefined {
  if (value === null || value === undefined) return true;
  if (typeof value !== "string" || value.length > 2048) return false;
  try {
    const url = new URL(value);
    if (url.protocol !== "https:" || url.username || url.password) return false;
    const secretish = new Set(["token", "sig", "signature", "auth", "auth_key", "key", "secret", "credential", "policy", "jwt", "hdnea"]);
    for (const key of url.searchParams.keys()) {
      const normalized = key.toLowerCase();
      if (secretish.has(normalized) || normalized.startsWith("x-amz-") || normalized.startsWith("x-goog-")) return false;
    }
    return true;
  } catch { return false; }
}

function isSafePageUrl(value: unknown): value is string | null | undefined {
  if (value === null || value === undefined) return true;
  if (typeof value !== "string" || value.length > 2048) return false;
  try {
    const url = new URL(value);
    if (url.protocol !== "https:" || url.username || url.password) return false;
    const host = url.hostname.toLowerCase();
    if (["googlevideo.com", "sndcdn.com", "media-streaming.soundcloud.cloud", "video.twimg.com", "bcbits.com", "vod-progressive.akamaized.net", "vod-adaptive.akamaized.net", "usher.ttvnw.net", "dmc.nico"].some((domain) => host === domain || host.endsWith(`.${domain}`))) return false;
    if (/\.(?:m3u8|mp3|m4a|mp4|aac|ts|webm)$/iu.test(url.pathname)) return false;
    for (const key of url.searchParams.keys()) {
      const normalized = key.toLowerCase();
      if (["token", "access_token", "refresh_token", "oauth_token", "client_secret", "auth", "auth_key", "signature", "sig", "secret", "credential", "policy", "jwt", "hdnea", "expires", "exp", "download_token", "secret_token"].includes(normalized) || normalized.startsWith("x-amz-") || normalized.startsWith("x-goog-") || normalized.startsWith("x-ms-")) return false;
    }
    return true;
  } catch { return false; }
}

function validateEvent(value: unknown): PlaybackEvent {
  if (!value || typeof value !== "object") throw new HttpError(400, "invalid_event");
  const event = value as PlaybackEvent;
  const p = event.playback;
  if (event.schema_version !== 1 || event.event_type !== "playback.ended" || !p || typeof p !== "object") {
    throw new HttpError(400, "unsupported_event_schema");
  }
  if (!/^[a-zA-Z0-9._:-]{1,128}$/u.test(p.playback_id) || !/^\d{1,20}$/u.test(p.guild_id)) {
    throw new HttpError(400, "invalid_event_identity");
  }
  if (typeof p.source !== "string" || p.source.length < 1 || p.source.length > 64) throw new HttpError(400, "invalid_source");
  for (const [name, id] of [["source_id", p.source_id], ["request_source_id", p.request_source_id]] as const) {
    if (id !== null && (typeof id !== "string" || id.length > 512)) throw new HttpError(400, `invalid_${name}`);
  }
  for (const [name, id] of [["request_source", p.request_source], ["title", p.title], ["artist", p.artist], ["isrc", p.isrc], ["requested_by", p.requested_by]] as const) {
    if (id !== null && (typeof id !== "string" || id.length > 512)) throw new HttpError(400, `invalid_${name}`);
  }
  if (!isSafeArtworkUrl(p.artwork_url)) throw new HttpError(400, "invalid_artwork_url");
  if (!isSafePageUrl(p.request_url) || !isSafePageUrl(p.source_url)) throw new HttpError(400, "invalid_playback_page_url");
  const integers = [p.started_at_ms, p.ended_at_ms, p.played_ms];
  if (!integers.every((number) => Number.isSafeInteger(number) && number >= 0) || p.ended_at_ms < p.started_at_ms) {
    throw new HttpError(400, "invalid_playback_times");
  }
  if (p.duration_ms !== null && (!Number.isSafeInteger(p.duration_ms) || p.duration_ms < 0)) throw new HttpError(400, "invalid_duration");
  if (typeof p.end_reason !== "string" || p.end_reason.length > 32 || typeof p.enqueue_type !== "string" || p.enqueue_type.length > 32) {
    throw new HttpError(400, "invalid_playback_classification");
  }
  if (!Array.isArray(event.listeners) || event.listeners.length > 200) throw new HttpError(400, "invalid_listeners");
  const seen = new Set<string>();
  for (const listener of event.listeners) {
    if (!listener || !/^\d{1,20}$/u.test(listener.user_id) || !Number.isSafeInteger(listener.listened_ms) || listener.listened_ms < 0 || seen.has(listener.user_id)) {
      throw new HttpError(400, "invalid_listener");
    }
    seen.add(listener.user_id);
  }
  return event;
}

async function ingestBatch(request: Request, env: Env): Promise<Response> {
  await verifyInternal(request, env);
  const body = await readJson(request) as { events?: unknown };
  if (!Array.isArray(body?.events) || body.events.length > 25) throw new HttpError(400, "invalid_batch");
  const events = body.events.map(validateEvent);
  const hashes = new Map<string, { current: string; legacy: string[] }>();
  for (const event of events) {
    const id = event.playback.playback_id;
    if (hashes.has(id)) throw new HttpError(400, "duplicate_playback_id_in_batch");
    const current = await sha256Hex(canonical({
      ...event,
      playback: {
        ...event.playback,
        request_url: event.playback.request_url ?? null,
        source_url: event.playback.source_url ?? null,
      },
    }));
    const legacy: PlaybackEvent[] = [];
    if (event.playback.request_url == null && event.playback.source_url == null) {
      const beforePageUrls = structuredClone(event);
      delete beforePageUrls.playback.request_url;
      delete beforePageUrls.playback.source_url;
      legacy.push(beforePageUrls);
      if (event.playback.artwork_url == null) {
        const beforeArtwork = structuredClone(beforePageUrls);
        delete beforeArtwork.playback.artwork_url;
        legacy.push(beforeArtwork);
      }
    }
    hashes.set(id, { current, legacy: await Promise.all(legacy.map((value) => sha256Hex(canonical(value)))) });
  }
  if (events.length === 0) return json({ accepted: 0, inserted: 0, duplicates: 0, rejected: 0 });

  let inserted = 0;
  let duplicates = 0;
  const touchedGuilds = new Set<string>();
  const ids = events.map((event) => event.playback.playback_id);
  const placeholders = ids.map((_, index) => `?${index + 1}`).join(", ");
  const existingRows = await env.DB.prepare(
    `SELECT playback_id, payload_hash FROM playback_history WHERE playback_id IN (${placeholders})`,
  ).bind(...ids).all<{ playback_id: string; payload_hash: string | null }>();
  const existingById = new Map(existingRows.results.map((row) => [row.playback_id, row.payload_hash]));

  for (const event of events) {
    const p = event.playback;
    const eventHashes = hashes.get(p.playback_id)!;
    const payloadHash = eventHashes.current;
    touchedGuilds.add(p.guild_id);
    if (existingById.has(p.playback_id)) {
      const storedHash = existingById.get(p.playback_id);
      if (storedHash !== payloadHash && !eventHashes.legacy.includes(storedHash ?? "")) throw new HttpError(409, "playback_id_payload_mismatch");
      duplicates += 1;
      continue;
    }
    const statements: D1PreparedStatement[] = [env.DB.prepare(
      `INSERT INTO playback_history
       (playback_id, guild_id, source, source_id, request_source, request_source_id, request_url, source_url, title, artist,
        duration_ms, isrc, requested_by, started_at_ms, ended_at_ms, played_ms, end_reason,
        enqueue_type, played_ms_quality, artwork_url, payload_hash)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)
       ON CONFLICT(playback_id) DO NOTHING`,
    ).bind(p.playback_id, p.guild_id, p.source, p.source_id, p.request_source, p.request_source_id,
      p.request_url ?? null, p.source_url ?? null, p.title, p.artist, p.duration_ms, p.isrc,
      p.requested_by, p.started_at_ms, p.ended_at_ms, p.played_ms, p.end_reason,
      p.enqueue_type, p.played_ms_quality,
      p.artwork_url ?? null, payloadHash)];
    for (const listener of event.listeners) {
      statements.push(env.DB.prepare(
        "INSERT INTO listening_history (playback_id, user_id, listened_ms) VALUES (?1, ?2, ?3) ON CONFLICT(playback_id, user_id) DO NOTHING",
      ).bind(p.playback_id, listener.user_id, listener.listened_ms));
    }
    // Each playback row and its listeners commit in one D1 transaction. A trigger
    // rejects a conflicting ID even when a concurrent request wins the insert race.
    try {
      const results = await env.DB.batch(statements);
      if ((results[0]?.meta.changes ?? 1) === 0) duplicates += 1;
      else inserted += 1;
    } catch {
      const raced = await env.DB.prepare("SELECT payload_hash FROM playback_history WHERE playback_id = ?1")
        .bind(p.playback_id).first<{ payload_hash: string | null }>();
      if (raced?.payload_hash === payloadHash || eventHashes.legacy.includes(raced?.payload_hash ?? "")) { duplicates += 1; continue; }
      if (raced) throw new HttpError(409, "playback_id_payload_mismatch");
      throw new HttpError(503, "database_unavailable");
    }
  }
  const now = Date.now();
  if (touchedGuilds.size > 0) {
    await env.DB.batch([...touchedGuilds].map((guildId) => env.DB.prepare(
      "INSERT INTO guild_settings (guild_id, bot_installed, first_seen_at_ms, last_seen_at_ms) VALUES (?1, 1, ?2, ?2) ON CONFLICT(guild_id) DO NOTHING",
    ).bind(guildId, now)));
  }
  return json({ accepted: inserted, inserted, duplicates, rejected: 0 });
}

function roomStub(env: Env, guildId: string): DurableObjectStub<import("./durable-room").GuildRoom> {
  return env.GUILD_ROOM.get(env.GUILD_ROOM.idFromName(guildId));
}

async function roomRequest(env: Env, guildId: string, path: string, init?: RequestInit): Promise<Response> {
  return roomStub(env, guildId).fetch(`https://guild-room/${path.replace(/^\//u, "")}?guild_id=${guildId}`, init);
}

function cursorEncode(startedAtMs: number, playbackId: string): string {
  const raw = JSON.stringify([startedAtMs, playbackId]);
  return btoa(raw).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/u, "");
}

function cursorDecode(value: string): [number, string] {
  if (value.length > 256) throw new HttpError(400, "invalid_cursor");
  try {
    const raw = atob(value.replaceAll("-", "+").replaceAll("_", "/") + "=".repeat((4 - value.length % 4) % 4));
    const pair = JSON.parse(raw) as unknown;
    if (Array.isArray(pair) && Number.isSafeInteger(pair[0]) && typeof pair[1] === "string" && pair[1].length <= 128) return [pair[0], pair[1]];
  } catch { /* invalid cursor */ }
  throw new HttpError(400, "invalid_cursor");
}

async function generatePersonalReplay(env: Env, userId: string, year: number) {
  if (!Number.isSafeInteger(year) || year < 2000 || year > 2200) throw new HttpError(400, "invalid_replay_year");
  const generatedAtMs = Date.now();
  const currentYear = new Date(generatedAtMs).getUTCFullYear();
  const periodStartMs = Date.UTC(year, 0, 1);
  const periodEndMs = year === currentYear ? generatedAtMs : Date.UTC(year + 1, 0, 1);
  const trackIdentity = `CASE WHEN p.isrc IS NOT NULL AND p.isrc != '' THEN 'isrc:' || UPPER(p.isrc)
    WHEN p.source_id IS NOT NULL AND p.source_id != '' THEN p.source || ':' || p.source_id
    ELSE 'playback:' || p.playback_id END`;

  const [listeningStats, requestStats, listeningTracks, requestTracks, artists, monthly, topServer] = await Promise.all([
    env.DB.prepare(`SELECT COUNT(DISTINCT p.playback_id) AS playback_count,
      COALESCE(SUM(l.listened_ms), 0) AS total_listened_ms,
      COUNT(DISTINCT ${trackIdentity}) AS unique_track_count,
      MIN(p.started_at_ms) AS data_available_from_ms
      FROM listening_history l JOIN playback_history p USING(playback_id)
      WHERE l.user_id = ?1 AND p.started_at_ms >= ?2 AND p.started_at_ms < ?3`)
      .bind(userId, periodStartMs, periodEndMs).first<Record<string, unknown>>(),
    env.DB.prepare(`SELECT COUNT(*) AS request_count,
      COALESCE(SUM(played_ms), 0) AS requested_played_ms,
      MIN(started_at_ms) AS data_available_from_ms
      FROM playback_history WHERE requested_by = ?1 AND started_at_ms >= ?2 AND started_at_ms < ?3`)
      .bind(userId, periodStartMs, periodEndMs).first<Record<string, unknown>>(),
    env.DB.prepare(`SELECT MAX(p.title) AS title, MAX(p.artist) AS artist, MAX(p.artwork_url) AS artwork_url,
      CASE WHEN COUNT(DISTINCT p.source_url) = 1 THEN MAX(p.source_url) ELSE NULL END AS source_url,
      MAX(p.source) AS source, MAX(p.source_id) AS source_id, MAX(p.isrc) AS isrc,
      COUNT(DISTINCT p.playback_id) AS playback_count, COALESCE(SUM(l.listened_ms), 0) AS listened_ms
      FROM listening_history l JOIN playback_history p USING(playback_id)
      WHERE l.user_id = ?1 AND p.started_at_ms >= ?2 AND p.started_at_ms < ?3
      GROUP BY ${trackIdentity}
      ORDER BY COUNT(DISTINCT p.playback_id) DESC, SUM(l.listened_ms) DESC LIMIT 10`)
      .bind(userId, periodStartMs, periodEndMs).all<Record<string, unknown>>(),
    env.DB.prepare(`SELECT MAX(title) AS title, MAX(artist) AS artist, MAX(artwork_url) AS artwork_url,
      CASE WHEN COUNT(DISTINCT source_url) = 1 THEN MAX(source_url) ELSE NULL END AS source_url,
      MAX(source) AS source, MAX(source_id) AS source_id, MAX(isrc) AS isrc,
      COUNT(*) AS request_count, COALESCE(SUM(played_ms), 0) AS played_ms
      FROM playback_history WHERE requested_by = ?1 AND started_at_ms >= ?2 AND started_at_ms < ?3
      GROUP BY CASE WHEN isrc IS NOT NULL AND isrc != '' THEN 'isrc:' || UPPER(isrc)
        WHEN source_id IS NOT NULL AND source_id != '' THEN source || ':' || source_id
        ELSE 'playback:' || playback_id END
      ORDER BY COUNT(*) DESC, SUM(played_ms) DESC LIMIT 10`)
      .bind(userId, periodStartMs, periodEndMs).all<Record<string, unknown>>(),
    env.DB.prepare(`SELECT p.artist AS artist, COUNT(DISTINCT p.playback_id) AS playback_count,
      COALESCE(SUM(l.listened_ms), 0) AS listened_ms
      FROM listening_history l JOIN playback_history p USING(playback_id)
      WHERE l.user_id = ?1 AND p.started_at_ms >= ?2 AND p.started_at_ms < ?3
        AND p.artist IS NOT NULL AND p.artist != ''
      GROUP BY p.artist COLLATE NOCASE
      ORDER BY COUNT(DISTINCT p.playback_id) DESC, SUM(l.listened_ms) DESC LIMIT 10`)
      .bind(userId, periodStartMs, periodEndMs).all<Record<string, unknown>>(),
    env.DB.prepare(`SELECT strftime('%Y-%m', p.started_at_ms / 1000, 'unixepoch') AS month,
      COUNT(DISTINCT p.playback_id) AS playback_count, COALESCE(SUM(l.listened_ms), 0) AS listened_ms
      FROM listening_history l JOIN playback_history p USING(playback_id)
      WHERE l.user_id = ?1 AND p.started_at_ms >= ?2 AND p.started_at_ms < ?3
      GROUP BY month ORDER BY month`)
      .bind(userId, periodStartMs, periodEndMs).all<Record<string, unknown>>(),
    env.DB.prepare(`SELECT p.guild_id, COUNT(DISTINCT p.playback_id) AS playback_count,
      COALESCE(SUM(l.listened_ms), 0) AS listened_ms
      FROM listening_history l JOIN playback_history p USING(playback_id)
      WHERE l.user_id = ?1 AND p.started_at_ms >= ?2 AND p.started_at_ms < ?3
      GROUP BY p.guild_id
      ORDER BY COUNT(DISTINCT p.playback_id) DESC, SUM(l.listened_ms) DESC, p.guild_id ASC LIMIT 1`)
      .bind(userId, periodStartMs, periodEndMs).first<Record<string, unknown>>(),
  ]);

  const listeningCount = Number(listeningStats?.playback_count ?? 0);
  const requestCount = Number(requestStats?.request_count ?? 0);
  if (listeningCount === 0 && requestCount === 0) return null;
  const listeningAvailableFrom = listeningStats?.data_available_from_ms == null
    ? null
    : Number(listeningStats.data_available_from_ms);
  const requestAvailableFrom = requestStats?.data_available_from_ms == null
    ? null
    : Number(requestStats.data_available_from_ms);

  return {
    schema_version: 1,
    algorithm_version: "personal-d1-v1",
    generated_at_ms: generatedAtMs,
    period_start_ms: periodStartMs,
    period_end_ms: periodEndMs,
    data_available_from_ms: listeningAvailableFrom,
    is_final: year < currentYear,
    summary: {
      listening: {
        available: listeningCount > 0,
        total_listened_ms: listeningCount > 0 ? Number(listeningStats?.total_listened_ms ?? 0) : null,
        playback_count: listeningCount > 0 ? listeningCount : null,
        unique_track_count: listeningCount > 0 ? Number(listeningStats?.unique_track_count ?? 0) : null,
        top_tracks: listeningTracks.results,
        top_artists: artists.results,
        monthly: monthly.results,
        top_server: topServer ? {
          guild_id: String(topServer.guild_id),
          playback_count: Number(topServer.playback_count ?? 0),
          listened_ms: Number(topServer.listened_ms ?? 0),
        } : null,
        data_available_from_ms: listeningAvailableFrom,
        missing_data_is_zero: false,
      },
      requests: {
        available: requestAvailableFrom !== null,
        request_count: requestCount,
        requested_played_ms: Number(requestStats?.requested_played_ms ?? 0),
        data_available_from_ms: requestAvailableFrom,
        top_tracks: requestTracks.results,
      },
    },
  };
}

async function handle(request: Request, env: Env): Promise<Response> {
  const url = new URL(request.url);
  const path = url.pathname;
  if (request.method === "OPTIONS") return new Response(null, { status: 204 });

  if (path === "/api/artwork") return activityArtwork(request);

  if (path === "/api/activity/config" && request.method === "GET") {
    if (!env.DISCORD_CLIENT_ID) throw new HttpError(503, "activity_auth_not_configured");
    return json({ client_id: env.DISCORD_CLIENT_ID });
  }
  if (path === "/api/activity/session" && request.method === "POST") return createActivitySession(request, env);

  if (path === "/api/auth/discord" && request.method === "GET") return beginDiscordOAuth(request, env);
  if (path === "/api/auth/discord/callback" && request.method === "GET") return completeDiscordOAuth(request, env);
  if (path === "/api/auth/dev" && request.method === "POST") {
    if (!isLocalDevelopment(env)) throw new HttpError(404, "not_found");
    const { token, csrfToken } = await createDevelopmentSession(env);
    return json({ user: { id: env.DEV_USER_ID ?? "987654321012345678", username: env.DEV_USERNAME ?? "Local Developer" }, csrf_token: csrfToken }, 201, { "Set-Cookie": setSessionCookie(env, token) });
  }
  if (path === "/api/auth/logout" && request.method === "POST") {
    const session = requireSession(await resolveSession(request, env));
    await verifyCsrf(request, env, session);
    await env.DB.prepare("DELETE FROM sessions WHERE session_id_hash = ?1").bind(session.sessionHash).run();
    invalidateGuildMembershipCache(session.sessionHash);
    return json({ ok: true }, 200, { "Set-Cookie": clearSessionCookie(env) });
  }
  if (path === "/api/me" && request.method === "GET") {
    const session = requireSession(await resolveSession(request, env));
    return json({ user: { id: session.userId, username: session.username, avatar: session.avatar }, csrf_token: session.csrfToken });
  }
  const personalReplayMatch = path.match(/^\/api\/me\/recaps\/(\d{4})$/u);
  if (personalReplayMatch && request.method === "GET") {
    const session = requireSession(await resolveSession(request, env));
    const recap = await generatePersonalReplay(env, session.userId, Number(personalReplayMatch[1]));
    return recap ? json({ recap }) : json({ error: { code: "recap_not_found" } }, 404);
  }
  if (path === "/api/me/history" && request.method === "GET") {
    const session = requireSession(await resolveSession(request, env));
    const limitRaw = Number(url.searchParams.get("limit") ?? 50);
    const limit = Number.isSafeInteger(limitRaw) ? Math.max(1, Math.min(100, limitRaw)) : 50;
    const cursor = url.searchParams.get("cursor");
    const after = cursor ? cursorDecode(cursor) : null;
    const statement = after
      ? env.DB.prepare(`SELECT playback_id, source, source_id, isrc, request_source, request_source_id,
          request_url, source_url, title, artist, artwork_url, duration_ms, started_at_ms, ended_at_ms,
          played_ms, played_ms_quality, end_reason, enqueue_type,
          CASE WHEN enqueue_type IN ('loop', 'loop_heuristic') THEN 1 ELSE 0 END AS loop_count
          FROM playback_history WHERE requested_by = ?1 AND (started_at_ms, playback_id) < (?2, ?3)
          ORDER BY started_at_ms DESC, playback_id DESC LIMIT ?4`)
        .bind(session.userId, after[0], after[1], limit + 1)
      : env.DB.prepare(`SELECT playback_id, source, source_id, isrc, request_source, request_source_id,
          request_url, source_url, title, artist, artwork_url, duration_ms, started_at_ms, ended_at_ms,
          played_ms, played_ms_quality, end_reason, enqueue_type,
          CASE WHEN enqueue_type IN ('loop', 'loop_heuristic') THEN 1 ELSE 0 END AS loop_count
          FROM playback_history WHERE requested_by = ?1
          ORDER BY started_at_ms DESC, playback_id DESC LIMIT ?2`)
        .bind(session.userId, limit + 1);
    const rows = await statement.all<Record<string, unknown>>();
    const hasMore = rows.results.length > limit;
    const items = rows.results.slice(0, limit);
    const last = items.at(-1);
    return json({
      items,
      next_cursor: hasMore && last
        ? cursorEncode(Number(last.started_at_ms), String(last.playback_id))
        : null,
    });
  }
  if (path === "/api/me/favorites" && request.method === "GET") {
    const session = requireSession(await resolveSession(request, env));
    const result = await env.DB.prepare(
      `SELECT favorite_key, source, source_id, isrc, title, artist, artwork_url, source_url, duration_ms, liked_at_ms
         FROM user_favorites WHERE user_id = ?1
        ORDER BY liked_at_ms DESC, favorite_key ASC`,
    ).bind(session.userId).all();
    return json({ favorites: result.results });
  }
  if (path === "/api/me/favorites" && request.method === "POST") {
    const session = requireSession(await resolveSession(request, env));
    await verifyCsrf(request, env, session);
    const rawBody = await readJson(request);
    if (!rawBody || typeof rawBody !== "object" || Array.isArray(rawBody)) throw new HttpError(400, "invalid_favorite_track");
    const body = rawBody as Record<string, unknown>;
    const source = typeof body.source === "string" ? body.source.trim().toLowerCase() : "";
    const title = typeof body.title === "string" ? body.title.trim() : "";
    if (!source || source.length > 64 || /[\u0000-\u001f\u007f]/u.test(source) || !title || title.length > 512) throw new HttpError(400, "invalid_favorite_track");
    const nullableText = (key: string, maxLength: number): string | null => {
      const value = body[key];
      if (value === null || value === undefined) return null;
      if (typeof value !== "string" || value.length > maxLength) throw new HttpError(400, `invalid_favorite_${key}`);
      const trimmed = value.trim();
      return trimmed || null;
    };
    const sourceId = nullableText("source_id", 512);
    const isrc = nullableText("isrc", 32)?.toUpperCase() ?? null;
    const artist = nullableText("artist", 512);
    const artworkUrl = body.artwork_url === undefined ? null : body.artwork_url;
    const sourceUrl = body.source_url === undefined ? null : body.source_url;
    if (!isSafeArtworkUrl(artworkUrl) || !isSafePageUrl(sourceUrl)) throw new HttpError(400, "invalid_favorite_url");
    const durationMs: number | null = body.duration_ms === null || body.duration_ms === undefined
      ? null
      : typeof body.duration_ms === "number" ? body.duration_ms : Number.NaN;
    if (durationMs !== null && (!Number.isSafeInteger(durationMs) || durationMs < 0)) throw new HttpError(400, "invalid_favorite_duration");
    const normalizedTitle = title.normalize("NFKC").replace(/\s+/gu, " ").toLocaleLowerCase();
    const normalizedArtist = (artist ?? "").normalize("NFKC").replace(/\s+/gu, " ").toLocaleLowerCase();
    const identity = isrc
      ? `isrc:${isrc}`
      : sourceId
        ? `source:${source}:${sourceId}`
        : `metadata:${canonical([source, normalizedTitle, normalizedArtist, durationMs === null ? null : Math.round(durationMs / 1000)])}`;
    const favoriteKey = await sha256Hex(identity);
    const likedAtMs = Date.now();
    await env.DB.prepare(
      `INSERT INTO user_favorites
        (user_id, favorite_key, source, source_id, isrc, title, artist, artwork_url, source_url, duration_ms, liked_at_ms)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
       ON CONFLICT(user_id, favorite_key) DO UPDATE SET
         source = excluded.source, source_id = excluded.source_id, isrc = excluded.isrc,
         title = excluded.title, artist = excluded.artist, artwork_url = excluded.artwork_url,
         source_url = excluded.source_url, duration_ms = excluded.duration_ms`,
    ).bind(session.userId, favoriteKey, source, sourceId, isrc, title, artist, artworkUrl ?? null, sourceUrl ?? null, durationMs, likedAtMs).run();
    const favorite = await env.DB.prepare(
      `SELECT favorite_key, source, source_id, isrc, title, artist, artwork_url, source_url, duration_ms, liked_at_ms
         FROM user_favorites WHERE user_id = ?1 AND favorite_key = ?2`,
    ).bind(session.userId, favoriteKey).first();
    return json({ favorite }, 201);
  }
  if (path.startsWith("/api/me/favorites/") && request.method === "DELETE") {
    const session = requireSession(await resolveSession(request, env));
    await verifyCsrf(request, env, session);
    const favoriteKey = path.slice("/api/me/favorites/".length);
    if (!/^[a-f0-9]{64}$/u.test(favoriteKey)) throw new HttpError(400, "invalid_favorite_key");
    await env.DB.prepare("DELETE FROM user_favorites WHERE user_id = ?1 AND favorite_key = ?2").bind(session.userId, favoriteKey).run();
    return json({ ok: true });
  }
  if (path === "/api/guilds" && request.method === "GET") {
    const session = requireSession(await resolveSession(request, env));
    const discordGuilds = await discordGuildsForSession(env, session, { allowStaleOnFailure: true });
    if (discordGuilds.length === 0) return json({ guilds: [] });
    const installed = await env.DB.prepare("SELECT guild_id FROM guild_settings WHERE bot_installed = 1").all<{ guild_id: string }>();
    const available = new Set(installed.results.map((row) => row.guild_id));
    return json({ guilds: discordGuilds.filter((guild) => available.has(guild.id)).map(({ permissions: _permissions, ...guild }) => guild) });
  }
  if (path === "/internal/telemetry/batch" && request.method === "POST") return ingestBatch(request, env);

  if (path === "/internal/recaps/guild" && request.method === "POST") {
    await verifyInternal(request, env);
    const payload = await readJson(request) as Record<string, unknown>;
    return saveRecap(env, payload, false);
  }
  if (path === "/internal/recaps/user" && request.method === "POST") {
    await verifyInternal(request, env);
    const payload = await readJson(request) as Record<string, unknown>;
    return saveRecap(env, payload, true);
  }

  if (path === "/internal/bot/ws" && request.method === "GET") {
    await verifyInternal(request, env);
    const guildId = url.searchParams.get("guild_id") ?? "";
    if (!/^\d{1,20}$/u.test(guildId) || request.headers.get("Upgrade")?.toLowerCase() !== "websocket") throw new HttpError(400, "invalid_bot_websocket");
    const now = Date.now();
    await env.DB.prepare("INSERT INTO guild_settings (guild_id, bot_installed, first_seen_at_ms, last_seen_at_ms) VALUES (?1, 1, ?2, ?2) ON CONFLICT(guild_id) DO UPDATE SET bot_installed=1, last_seen_at_ms=excluded.last_seen_at_ms")
      .bind(guildId, now).run();
    const stub = roomStub(env, guildId);
    return stub.fetch(new Request(`https://guild-room/bot?guild_id=${guildId}`, request));
  }

  if (path.startsWith("/api/guilds/")) {
    const guildId = guildIdFrom(path);
    const activitySession = await resolveActivitySession(request, env);
    let session: Awaited<ReturnType<typeof resolveSession>>;
    let isManager: boolean;
    if (activitySession) {
      if (activitySession.guildId !== guildId) throw new HttpError(403, "activity_guild_forbidden");
      const activityReadPaths = new Set([
        `/api/guilds/${guildId}`,
        `/api/guilds/${guildId}/playback`,
        `/api/guilds/${guildId}/queue`,
        `/api/guilds/${guildId}/room-profiles`,
      ]);
      const activityWritePaths = new Set([
        `/api/guilds/${guildId}/queue`,
        `/api/guilds/${guildId}/playback/skip`,
        `/api/guilds/${guildId}/playback/loop`,
        `/api/guilds/${guildId}/playback/shuffle`,
      ]);
      const activityOperationAllowed = request.method === "GET"
        ? activityReadPaths.has(path)
        : request.method === "POST" && activityWritePaths.has(path);
      if (!activityOperationAllowed) {
        throw new HttpError(403, "activity_operation_forbidden");
      }
      const installed = await env.DB.prepare(
        "SELECT guild_id FROM guild_settings WHERE guild_id = ?1 AND bot_installed = 1",
      ).bind(guildId).first<{ guild_id: string }>();
      if (!installed) throw new HttpError(404, "guild_not_found");
      session = null;
      isManager = false;
    } else {
      const access = await requireGuildAccess(request, env, guildId);
      session = access.session;
      isManager = access.isManager;
    }
    const actorUserId = activitySession?.userId ?? session?.userId;
    if (!actorUserId) throw new HttpError(401, "unauthorized");
    const verifyGuildCsrf = async () => {
      if (activitySession) return;
      if (!session) throw new HttpError(401, "unauthorized");
      await verifyCsrf(request, env, session);
    };
    if (path === `/api/guilds/${guildId}/room-profiles` && request.method === "GET") {
      const requestedIds = url.searchParams.getAll("user_id");
      if (requestedIds.length > 99 || requestedIds.some((userId) => !/^\d{1,20}$/u.test(userId))) {
        throw new HttpError(400, "invalid_user_ids");
      }
      const room = await roomRequest(env, guildId, "snapshot");
      const snapshot = await room.json() as Partial<RoomSnapshot>;
      const availableIds = new Set<string>([
        ...(snapshot.voice_members ?? []),
        ...(snapshot.current?.requester_id ? [snapshot.current.requester_id] : []),
        ...(snapshot.queue ?? []).flatMap((track) => track.requester_id ? [track.requester_id] : []),
      ]);
      const userIds = [...new Set(requestedIds)].filter((userId) => availableIds.has(userId));
      if (userIds.length === 0) return json({ profiles: [] });
      const enriched = await attachRecapProfiles(env, guildId, {
        top_listeners: userIds.map((user_id) => ({ user_id })),
        top_requesters: [],
      }) as { top_listeners?: Array<Record<string, unknown>> };
      return json({ profiles: enriched.top_listeners ?? [] });
    }
    if (path === `/api/guilds/${guildId}` && request.method === "GET") {
      const room = await roomRequest(env, guildId, "snapshot");
      return withNoStore(room);
    }
    if (path === `/api/guilds/${guildId}/playback` && request.method === "GET") {
      const room = await roomRequest(env, guildId, "snapshot");
      const value = await room.json();
      return json({ playback: (value as { current?: unknown }).current ?? null, state: (value as { state?: unknown }).state ?? "offline", connected: (value as { connected?: unknown }).connected ?? false });
    }
    if (path === `/api/guilds/${guildId}/queue` && request.method === "GET") {
      const room = await roomRequest(env, guildId, "snapshot");
      const value = await room.json();
      return json({ queue: (value as { queue?: unknown }).queue ?? [], queue_count: (value as { queue_count?: unknown }).queue_count ?? 0, state: (value as { state?: unknown }).state ?? "offline" });
    }
    if (path === `/api/guilds/${guildId}/queue` && request.method === "POST") {
      await verifyGuildCsrf();
      const body = await readJson(request) as { url?: unknown; command_id?: unknown; process_epoch?: unknown; revision?: unknown };
      if (typeof body.url !== "string" || body.url.length < 1 || body.url.length > 2048 || !/^https?:\/\//iu.test(body.url)) throw new HttpError(400, "invalid_url");
      return sendRoomCommand(env, guildId, { type: "enqueue", command_id: body.command_id, user_id: actorUserId, url: body.url, process_epoch: body.process_epoch, revision: body.revision });
    }
    if (path === `/api/guilds/${guildId}/playback/skip` && request.method === "POST") {
      await verifyGuildCsrf();
      const body = await readJson(request) as Record<string, unknown>;
      return sendRoomCommand(env, guildId, { type: "skip", command_id: body.command_id, user_id: actorUserId, process_epoch: body.process_epoch, revision: body.revision });
    }
    if (path === `/api/guilds/${guildId}/playback/stop` && request.method === "POST") {
      await verifyGuildCsrf();
      const body = await readJson(request) as Record<string, unknown>;
      return sendRoomCommand(env, guildId, { type: "stop", command_id: body.command_id, user_id: actorUserId, process_epoch: body.process_epoch, revision: body.revision });
    }
    if (path === `/api/guilds/${guildId}/playback/loop` && request.method === "POST") {
      await verifyGuildCsrf();
      const body = await readJson(request) as Record<string, unknown>;
      return sendRoomCommand(env, guildId, { type: "toggle_loop", command_id: body.command_id, user_id: actorUserId, process_epoch: body.process_epoch, revision: body.revision });
    }
    if (path === `/api/guilds/${guildId}/playback/shuffle` && request.method === "POST") {
      await verifyGuildCsrf();
      const body = await readJson(request) as Record<string, unknown>;
      return sendRoomCommand(env, guildId, { type: "toggle_shuffle", command_id: body.command_id, user_id: actorUserId, process_epoch: body.process_epoch, revision: body.revision });
    }
    if (path === `/api/guilds/${guildId}/history` && request.method === "GET") {
      const limitRaw = Number(url.searchParams.get("limit") ?? 50);
      const limit = Number.isSafeInteger(limitRaw) ? Math.max(1, Math.min(100, limitRaw)) : 50;
      const cursor = url.searchParams.get("cursor");
      const after = cursor ? cursorDecode(cursor) : null;
        const statement = after
        ? env.DB.prepare(`SELECT playback_id, source, source_id, isrc, request_source, request_source_id, request_url, source_url, title, artist, artwork_url,
          duration_ms, started_at_ms, ended_at_ms, played_ms, played_ms_quality, end_reason, enqueue_type,
          CASE WHEN enqueue_type IN ('loop', 'loop_heuristic') THEN 1 ELSE 0 END AS loop_count,
          CASE WHEN enqueue_type = 'loop' THEN 'measured' WHEN enqueue_type = 'loop_heuristic' THEN 'estimated' ELSE 'none' END AS loop_count_quality,
          requested_by
          FROM playback_history WHERE guild_id = ?1 AND (started_at_ms, playback_id) < (?2, ?3)
          ORDER BY started_at_ms DESC, playback_id DESC LIMIT ?4`)
          .bind(guildId, after[0], after[1], limit + 1)
        : env.DB.prepare(`SELECT playback_id, source, source_id, isrc, request_source, request_source_id, request_url, source_url, title, artist, artwork_url,
          duration_ms, started_at_ms, ended_at_ms, played_ms, played_ms_quality, end_reason, enqueue_type,
          CASE WHEN enqueue_type IN ('loop', 'loop_heuristic') THEN 1 ELSE 0 END AS loop_count,
          CASE WHEN enqueue_type = 'loop' THEN 'measured' WHEN enqueue_type = 'loop_heuristic' THEN 'estimated' ELSE 'none' END AS loop_count_quality,
          requested_by
          FROM playback_history WHERE guild_id = ?1 ORDER BY started_at_ms DESC, playback_id DESC LIMIT ?2`)
          .bind(guildId, limit + 1);
      const rows = await statement.all<Record<string, unknown>>();
      const hasMore = rows.results.length > limit;
      const pageRows = rows.results.slice(0, limit);
      const requesterIds = [...new Set(pageRows.flatMap((row) =>
        typeof row.requested_by === "string" && /^\d{1,20}$/u.test(row.requested_by) ? [row.requested_by] : [],
      ))];
      const requesterProfiles = requesterIds.length > 0
        ? await attachRecapProfiles(env, guildId, {
          top_listeners: requesterIds.map((user_id) => ({ user_id })),
          top_requesters: [],
        }) as { top_listeners?: Array<{ user_id: string; avatar_url?: string | null }> }
        : null;
      const requesterAvatars = new Map((requesterProfiles?.top_listeners ?? []).flatMap((profile) =>
        profile.avatar_url ? [[profile.user_id, profile.avatar_url] as const] : [],
      ));
      const page: Record<string, unknown>[] = pageRows.map((row) => {
        const requesterId = typeof row.requested_by === "string" && /^\d{1,20}$/u.test(row.requested_by) ? row.requested_by : null;
        const visibleRecord = isManager ? { ...row } : Object.fromEntries(
          Object.entries(row).filter(([key]) => key !== "requested_by"),
        );
        return {
          ...visibleRecord,
          requester_avatar_url: requesterId
            ? requesterAvatars.get(requesterId) ?? discordAvatarUrl(guildId, requesterId, null, null, null)
            : null,
        };
      });
      const last = page.at(-1);
      return json({ items: page, next_cursor: hasMore && last ? cursorEncode(Number(last.started_at_ms), String(last.playback_id)) : null });
    }
    const recapMatch = path.match(new RegExp(`^/api/guilds/${guildId}/recaps/(\\d{4})(/me)?$`, "u"));
    if (recapMatch && request.method === "GET") {
      const year = Number(recapMatch[1]);
      if (recapMatch[2]) {
        const session = requireSession(await resolveSession(request, env));
        const row = await env.DB.prepare("SELECT schema_version, algorithm_version, generated_at_ms, period_start_ms, period_end_ms, data_available_from_ms, is_final, summary_json FROM user_recaps WHERE guild_id = ?1 AND user_id = ?2 AND year = ?3")
          .bind(guildId, session.userId, year).first<Record<string, unknown>>();
        return row ? json({ recap: { ...row, summary: JSON.parse(String(row.summary_json)), summary_json: undefined } }) : json({ error: { code: "recap_not_found" } }, 404);
      }
      const row = await env.DB.prepare("SELECT schema_version, algorithm_version, generated_at_ms, period_start_ms, period_end_ms, data_available_from_ms, is_final, summary_json FROM guild_recaps WHERE guild_id = ?1 AND year = ?2")
        .bind(guildId, year).first<Record<string, unknown>>();
      return row ? json({ recap: { ...row, summary: await attachRecapProfiles(env, guildId, JSON.parse(String(row.summary_json))), summary_json: undefined } }) : json({ error: { code: "recap_not_found" } }, 404);
    }
    if (path === `/api/guilds/${guildId}/ws` && request.method === "GET") {
      if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") throw new HttpError(400, "websocket_required");
      const target = new Request(`https://guild-room/client?guild_id=${guildId}`, request);
      return roomStub(env, guildId).fetch(target);
    }
  }
  throw new HttpError(404, "not_found");
}

function withNoStore(response: Response): Response {
  const headers = new Headers(response.headers);
  headers.set("Cache-Control", "no-store");
  return new Response(response.body, { status: response.status, statusText: response.statusText, headers });
}

async function sendRoomCommand(env: Env, guildId: string, raw: Record<string, unknown>): Promise<Response> {
  if (typeof raw.command_id !== "string" || !/^[0-9a-fA-F-]{36}$/u.test(raw.command_id) ||
      typeof raw.process_epoch !== "string" || raw.process_epoch.length > 100 ||
      !Number.isSafeInteger(raw.revision) || Number(raw.revision) < 0) throw new HttpError(400, "invalid_command");
  const command = { ...raw, guild_id: guildId };
  return roomRequest(env, guildId, "command", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(command) });
}

async function saveRecap(env: Env, value: Record<string, unknown>, user: boolean): Promise<Response> {
  const guild = value.guild_id;
  const userId = value.user_id;
  const year = value.year;
  const schema = value.schema_version;
  const algorithm = value.algorithm_version;
  const generated = value.generated_at_ms;
  const start = value.period_start_ms;
  const end = value.period_end_ms;
  const available = value.data_available_from_ms ?? null;
  const final = value.is_final === true ? 1 : 0;
  const summary = value.summary;
  if (typeof guild !== "string" || !/^\d{1,20}$/u.test(guild) || (user && (typeof userId !== "string" || !/^\d{1,20}$/u.test(userId))) ||
      !Number.isSafeInteger(year) || Number(year) < 2000 || Number(year) > 2200 || !Number.isSafeInteger(schema) ||
      typeof algorithm !== "string" || algorithm.length > 64 || ![generated, start, end].every((item) => Number.isSafeInteger(item)) ||
      Number(end) < Number(start) || (available !== null && !Number.isSafeInteger(available)) || !summary || typeof summary !== "object") {
    throw new HttpError(400, "invalid_recap");
  }
  const summaryJson = JSON.stringify(summary);
  if (summaryJson.length > 100_000) throw new HttpError(413, "recap_too_large");
  const sql = user
    ? `INSERT INTO user_recaps (guild_id, user_id, year, schema_version, algorithm_version, generated_at_ms, period_start_ms, period_end_ms, data_available_from_ms, is_final, summary_json)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
       ON CONFLICT(guild_id, user_id, year) DO UPDATE SET schema_version=excluded.schema_version, algorithm_version=excluded.algorithm_version, generated_at_ms=excluded.generated_at_ms, period_start_ms=excluded.period_start_ms, period_end_ms=excluded.period_end_ms, data_available_from_ms=excluded.data_available_from_ms, is_final=excluded.is_final, summary_json=excluded.summary_json`
    : `INSERT INTO guild_recaps (guild_id, year, schema_version, algorithm_version, generated_at_ms, period_start_ms, period_end_ms, data_available_from_ms, is_final, summary_json)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
       ON CONFLICT(guild_id, year) DO UPDATE SET schema_version=excluded.schema_version, algorithm_version=excluded.algorithm_version, generated_at_ms=excluded.generated_at_ms, period_start_ms=excluded.period_start_ms, period_end_ms=excluded.period_end_ms, data_available_from_ms=excluded.data_available_from_ms, is_final=excluded.is_final, summary_json=excluded.summary_json`;
  const statement = user
    ? env.DB.prepare(sql).bind(guild, userId, year, schema, algorithm, generated, start, end, available, final, summaryJson)
    : env.DB.prepare(sql).bind(guild, year, schema, algorithm, generated, start, end, available, final, summaryJson);
  await statement.run();
  return json({ ok: true }, 201);
}

function validHistoryUrl(value: unknown, artwork = false): value is string {
  if (typeof value !== "string" || value.length > 1024) return false;
  try {
    const url = new URL(value);
    if (url.protocol !== "https:" || url.username || url.password || url.port) return false;
    const privateQueryKeys = new Set([
      "token", "access_token", "refresh_token", "oauth_token", "client_secret", "sig", "signature",
      "auth", "auth_key", "key", "secret", "credential", "policy", "jwt", "hdnea", "expires", "exp",
      "download_token", "secret_token",
    ]);
    if ([...url.searchParams.keys()].some((key) => {
      const lowered = key.toLowerCase();
      return privateQueryKeys.has(lowered) || lowered.startsWith("x-amz-") || lowered.startsWith("x-goog-") || lowered.startsWith("x-ms-");
    })) return false;
    const host = url.hostname.toLowerCase();
    if (artwork) return host !== "cdn.discordapp.com" && host !== "media.discordapp.net";
    return host === "youtube.com" || host.endsWith(".youtube.com") || host === "youtu.be" ||
      host === "soundcloud.com" || host.endsWith(".soundcloud.com") ||
      host === "spotify.com" || host.endsWith(".spotify.com") || host === "spotify.link" ||
      host === "music.apple.com" || host === "bandcamp.com" || host.endsWith(".bandcamp.com") ||
      host === "x.com" || host.endsWith(".x.com") || host === "twitter.com" || host.endsWith(".twitter.com") ||
      host === "vimeo.com" || host.endsWith(".vimeo.com") || host === "twitch.tv" || host.endsWith(".twitch.tv") ||
      host === "nicovideo.jp" || host.endsWith(".nicovideo.jp") || host === "nico.ms";
  } catch {
    return false;
  }
}

function validSessionHistory(value: unknown): value is SessionHistoryPayload {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const payload = value as Record<string, unknown>;
  if (Object.keys(payload).some((key) => !["schema_version", "revision", "created_at_ms", "updated_at_ms", "total_played_ms", "play_count", "dropped_count", "entries"].includes(key))) return false;
  if (payload.schema_version !== 1 || !Number.isSafeInteger(payload.revision) || Number(payload.revision) < 1 ||
      !Number.isSafeInteger(payload.created_at_ms) || Number(payload.created_at_ms) < 0 || Number(payload.created_at_ms) > 8_640_000_000_000_000 ||
      !Number.isSafeInteger(payload.updated_at_ms) || Number(payload.updated_at_ms) < Number(payload.created_at_ms) || Number(payload.updated_at_ms) > 8_640_000_000_000_000 ||
      !Number.isSafeInteger(payload.total_played_ms) || Number(payload.total_played_ms) < 0 ||
      !Number.isSafeInteger(payload.play_count) || Number(payload.play_count) < 0 ||
      !Number.isSafeInteger(payload.dropped_count) || Number(payload.dropped_count) < 0 ||
      !Array.isArray(payload.entries) || payload.entries.length > 1000) return false;
  return payload.entries.every((item) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) return false;
    const entry = item as Record<string, unknown>;
    if (Object.keys(entry).some((key) => !["title", "artist", "provider_id", "page_url", "artwork_url", "duration_ms", "started_at_ms", "play_count", "played_ms"].includes(key))) return false;
    return typeof entry.title === "string" && [...entry.title].length <= 300 &&
      (entry.artist === null || (typeof entry.artist === "string" && [...entry.artist].length <= 200)) &&
      typeof entry.provider_id === "string" && entry.provider_id.length > 0 && entry.provider_id.length <= 64 &&
      (entry.page_url === null || (typeof entry.page_url === "string" && entry.page_url.length <= 16_384)) &&
      (entry.artwork_url === null || (typeof entry.artwork_url === "string" && entry.artwork_url.length <= 16_384)) &&
      (entry.duration_ms === null || (Number.isSafeInteger(entry.duration_ms) && Number(entry.duration_ms) >= 0)) &&
      Number.isSafeInteger(entry.started_at_ms) && Number(entry.started_at_ms) >= 0 && Number(entry.started_at_ms) <= 8_640_000_000_000_000 &&
      Number.isSafeInteger(entry.play_count) && Number(entry.play_count) >= 1 &&
      Number.isSafeInteger(entry.played_ms) && Number(entry.played_ms) >= 0;
  });
}

function sanitizeHistoryUrls(payload: SessionHistoryPayload): SessionHistoryPayload {
  return {
    ...payload,
    entries: payload.entries.map((entry) => ({
      ...entry,
      page_url: entry.page_url && validHistoryUrl(entry.page_url) ? entry.page_url : null,
      artwork_url: entry.artwork_url && validHistoryUrl(entry.artwork_url, true) ? entry.artwork_url : null,
    })),
  };
}

async function readBoundedJson(request: Request, limit: number): Promise<unknown> {
  const reader = request.body?.getReader();
  if (!reader) throw new HttpError(400, "invalid_body");
  const chunks: Uint8Array[] = [];
  let size = 0;
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > limit) {
      await reader.cancel();
      throw new HttpError(413, "body_too_large");
    }
    chunks.push(value);
  }
  const bytes = new Uint8Array(size);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  try {
    return JSON.parse(new TextDecoder().decode(bytes)) as unknown;
  } catch {
    throw new HttpError(400, "invalid_json");
  }
}

async function putSessionHistory(request: Request, env: Env, id: string): Promise<Response> {
  const token = env.SESSION_HISTORY_TOKEN ?? "";
  const supplied = request.headers.get("Authorization")?.replace(/^Bearer\s+/iu, "") ?? "";
  if (token.length < 32 || token === env.INTERNAL_BOT_TOKEN || !constantTimeSecretEqual(supplied, token)) {
    throw new HttpError(401, "unauthorized");
  }
  if (!HISTORY_ID_PATTERN.test(id)) throw new HttpError(400, "invalid_session_id");
  if ((request.headers.get("Content-Type") ?? "").split(";", 1)[0]?.trim().toLowerCase() !== "application/json") {
    throw new HttpError(415, "unsupported_media_type");
  }
  const rawPayload = await readBoundedJson(request, HISTORY_MAX_BYTES);
  if (!validSessionHistory(rawPayload)) throw new HttpError(400, "invalid_session_history");
  const payload = sanitizeHistoryUrls(rawPayload);
  const now = Date.now();
  await env.DB.prepare(`INSERT INTO session_histories (id, revision, created_at_ms, updated_at_ms, payload_json)
    VALUES (?1, ?2, ?3, ?4, ?5)
    ON CONFLICT(id) DO UPDATE SET revision=excluded.revision, created_at_ms=excluded.created_at_ms,
      updated_at_ms=excluded.updated_at_ms, payload_json=excluded.payload_json
    WHERE excluded.revision >= session_histories.revision`)
    .bind(id, payload.revision, payload.created_at_ms, Math.max(payload.created_at_ms, Math.min(payload.updated_at_ms, now)), JSON.stringify(payload)).run();
  return json({ ok: true });
}

function escapeHtml(value: string): string {
  return value.replace(/[&<>"']/gu, (character) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[character]!);
}

function formatPlayedDuration(milliseconds: number): string {
  const minutes = Math.floor(milliseconds / 60_000);
  if (minutes < 60) return `${minutes}分`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  return rest ? `${hours}時間${rest}分` : `${hours}時間`;
}

function formatTrackDuration(milliseconds: number): string {
  const totalSeconds = Math.floor(milliseconds / 1000);
  const seconds = totalSeconds % 60;
  const totalMinutes = Math.floor(totalSeconds / 60);
  const minutes = totalMinutes % 60;
  const hours = Math.floor(totalMinutes / 60);
  return hours > 0
    ? `${hours}:${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`
    : `${totalMinutes}:${String(seconds).padStart(2, "0")}`;
}

function formatSessionSummary(count: number, milliseconds: number): string {
  return milliseconds < 60_000
    ? `${count}曲を再生しました`
    : `${count}曲を${formatPlayedDuration(milliseconds)}再生しました`;
}

function formatTokyoDateTime(milliseconds: number): string {
  const local = new Intl.DateTimeFormat("sv-SE", {
    timeZone: "Asia/Tokyo", year: "numeric", month: "2-digit", day: "2-digit",
    hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23",
  }).format(milliseconds).replace(" ", "T");
  return `${local}+09:00`;
}

function sessionHistoryNotFound(request: Request): Response {
  const nonceBytes = crypto.getRandomValues(new Uint8Array(18));
  const nonce = btoa(String.fromCharCode(...nonceBytes)).replace(/\+/gu, "-").replace(/\//gu, "_").replace(/=+$/u, "");
  const html = `<!doctype html><html lang="ja"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta name="robots" content="noindex"><title>履歴が見つかりません | 音葉</title><style nonce="${nonce}">:root{color-scheme:light dark;font-family:system-ui,-apple-system,"Noto Sans JP",sans-serif;background:#101013;color:#f5f4f7}body{margin:0;padding:32px 16px}.wrap{max-width:640px;margin:12vh auto}.brand{color:#9be8ff;display:inline-flex;align-items:center;gap:10px}.brand img{width:36px;height:36px;border-radius:9px}h1{font-size:1.5rem;margin-top:32px}.message{color:#aaa7b0}@media(prefers-color-scheme:light){:root{background:#f5f4f7;color:#17171b}.brand{color:#245c70}.message{color:#6e6b75}}</style></head><body><main class="wrap"><a class="brand" href="/"><img src="/wotoha-icon.webp" alt="">音葉</a><h1>セッション履歴</h1><p class="message">このセッション履歴は見つかりません</p></main></body></html>`;
  return new Response(request.method === "HEAD" ? null : html, {
    status: 404,
    headers: {
      "Content-Type": "text/html; charset=utf-8",
      "Cache-Control": "private, no-store",
      "Content-Security-Policy": `default-src 'none'; img-src 'self'; style-src 'nonce-${nonce}'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none'`,
      "X-Content-Type-Options": "nosniff",
      "Referrer-Policy": "no-referrer",
      "X-Robots-Tag": "noindex",
    },
  });
}

async function getSessionHistory(request: Request, env: Env, id: string): Promise<Response> {
  if (!HISTORY_ID_PATTERN.test(id)) throw new HttpError(404, "このセッション履歴は見つかりません");
  const row = await env.DB.prepare("SELECT payload_json FROM session_histories WHERE id = ?1").bind(id).first<{ payload_json: string }>();
  if (!row) throw new HttpError(404, "このセッション履歴は見つかりません");
  let payload: unknown;
  try { payload = JSON.parse(row.payload_json) as unknown; } catch { payload = null; }
  if (!validSessionHistory(payload)) throw new HttpError(404, "このセッション履歴は見つかりません");
  const history = sanitizeHistoryUrls(payload);
  const nonceBytes = crypto.getRandomValues(new Uint8Array(18));
  const nonce = btoa(String.fromCharCode(...nonceBytes)).replace(/\+/gu, "-").replace(/\//gu, "_").replace(/=+$/u, "");
  const count = history.play_count;
  const sessionTime = formatTokyoDateTime(history.created_at_ms);
  const sessionDate = new Intl.DateTimeFormat("ja-JP", {
    timeZone: "Asia/Tokyo", dateStyle: "long",
  }).format(history.created_at_ms);
  let previousTrackDate = sessionDate;
  const tracks = history.entries.map((entry) => {
    const title = escapeHtml(entry.title);
    const titleHtml = entry.page_url
      ? `<a href="${escapeHtml(entry.page_url)}" rel="noopener noreferrer">${title}</a>`
      : title;
    const art = entry.artwork_url
      ? `<span class="art-wrap"><span class="art placeholder" aria-hidden="true">音</span><img class="art${entry.provider_id === "youtube" ? " youtube-art" : ""}" src="${escapeHtml(entry.artwork_url)}" alt="" loading="lazy"></span>`
      : `<div class="art placeholder" aria-hidden="true">音</div>`;
    const artist = entry.artist ? `<p class="artist"><bdi dir="auto">${escapeHtml(entry.artist)}</bdi></p>` : "";
    const length = entry.duration_ms === null ? "" : formatTrackDuration(entry.duration_ms);
    const repeated = entry.play_count > 1 ? `×${entry.play_count}` : "";
    const time = formatTokyoDateTime(entry.started_at_ms);
    const date = new Intl.DateTimeFormat("ja-JP", { timeZone: "Asia/Tokyo", dateStyle: "long" }).format(entry.started_at_ms);
    const clock = new Intl.DateTimeFormat("ja-JP", { timeZone: "Asia/Tokyo", hour: "2-digit", minute: "2-digit", hourCycle: "h23" }).format(entry.started_at_ms);
    const dateChanged = date !== previousTrackDate;
    previousTrackDate = date;
    const meta = [length, repeated].filter(Boolean).map((value) => `<span>${escapeHtml(value)}</span>`).join("");
    const startTime = `${dateChanged ? `${escapeHtml(date)} ` : ""}${escapeHtml(clock)}`;
    return `<li>${art}<div class="track-copy"><h2 dir="auto"><bdi>${titleHtml}</bdi></h2>${artist}<p class="meta">${meta}<time datetime="${time}" class="start-time">${startTime}</time></p></div></li>`;
  }).join("");
  const html = `<!doctype html>
<html lang="ja">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width,initial-scale=1">
  <meta name="robots" content="noindex">
  <meta property="og:title" content="音葉のセッション履歴">
  <meta property="og:description" content="音葉で再生した曲のセッション履歴です。">
  <title>セッション履歴 | 音葉</title>
  <style nonce="${nonce}">
    :root { color-scheme: light dark; font-family: system-ui, -apple-system, "Noto Sans JP", sans-serif; background: #101013; color: #f5f4f7; }
    * { box-sizing: border-box; }
    body { margin: 0; padding: 32px 16px; }
    .wrap { max-width: 760px; margin: auto; }
    .brand { display: inline-flex; align-items: center; gap: 10px; color: #9be8ff; font-size: .9rem; letter-spacing: .12em; }
    .brand-icon { width: 36px; height: 36px; border-radius: 9px; }
    h1 { font-size: clamp(1.6rem, 5vw, 2.4rem); margin: .4rem 0; }
    .summary, .meta, .artist, .date { color: #aaa7b0; }
    .summary { margin-bottom: 4px; }
    .meta { display: flex; flex-wrap: wrap; align-items: center; gap: 16px; }
    .start-time { margin-left: auto; }
    ol { list-style: none; padding: 0; margin: 0; display: grid; gap: 12px; }
    li { display: flex; align-items: center; gap: 16px; background: #19191e; border: 1px solid #2a2a30; border-radius: 14px; padding: 12px; min-width: 0; }
    .art { width: 64px; height: 64px; flex: none; object-fit: cover; border-radius: 9px; }
    .art-wrap { position: relative; display: block; width: 64px; height: 64px; flex: none; overflow: hidden; border-radius: 9px; }
    .art-wrap .art { position: absolute; inset: 0; }
    .youtube-art { transform: scale(1.28); }
    .placeholder { display: grid; place-items: center; background: #24242b; color: #9be8ff; }
    .track-copy { flex: 1; min-width: 0; }
    h2 { font-size: 1rem; margin: 0; overflow-wrap: anywhere; }
    a { color: inherit; }
    p { margin: .35rem 0 0; overflow-wrap: anywhere; }
    .dropped { color: #aaa7b0; margin-top: 20px; }
    .timezone { color: #aaa7b0; font-size: .9rem; margin-bottom: 24px; }
    footer { color: #77737e; font-size: .85rem; margin-top: 28px; }
    @media (prefers-color-scheme: light) {
      :root { background: #f5f4f7; color: #17171b; }
      .summary, .meta, .artist, .date, .dropped, .timezone { color: #6e6b75; }
      .brand { color: #245c70; }
      li { background: #fff; border-color: #e2e0e7; }
      .placeholder { background: #e9e8ee; color: #28748a; }
    }
  </style>
</head>
<body>
  <main class="wrap">
    <a class="brand" href="/"><img class="brand-icon" src="/wotoha-icon.webp" alt="">音葉</a>
    <h1>セッション履歴</h1>
    <p class="date"><time datetime="${sessionTime}">${escapeHtml(sessionDate)}</time></p>
    <p class="summary">${escapeHtml(formatSessionSummary(count, history.total_played_ms))}</p>
    <p class="timezone">時刻は日本時間です。</p>
    <ol>${tracks}</ol>
    ${history.dropped_count ? `<p class="dropped">古い曲 ${history.dropped_count} 件は表示上限のため省略しました。</p>` : ""}
    <footer>このページは、リンクを知っている人なら誰でも見られます。</footer>
  </main>
  <script nonce="${nonce}">document.querySelectorAll("img.art").forEach((image) => { const hideBroken = () => { if (image instanceof HTMLImageElement && image.complete && image.naturalWidth === 0) image.hidden = true; }; image.addEventListener("error", hideBroken); hideBroken(); });</script>
</body>
</html>`;
  const headers = new Headers({
    "Content-Type": "text/html; charset=utf-8", "Cache-Control": "private, no-store", "Referrer-Policy": "no-referrer",
    "X-Robots-Tag": "noindex", "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": `default-src 'none'; img-src 'self' https:; style-src 'nonce-${nonce}'; script-src 'nonce-${nonce}'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none'`,
  });
  return new Response(request.method === "HEAD" ? null : html, { status: 200, headers });
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const path = new URL(request.url).pathname;
    if (path.startsWith("/s/")) {
      const id = path.slice(3);
      if (request.method !== "GET" && request.method !== "HEAD") {
        return new Response(null, { status: 405, headers: { Allow: "GET, HEAD", "Cache-Control": "private, no-store" } });
      }
      try {
        return await getSessionHistory(request, env, id);
      } catch (error) {
        if (error instanceof HttpError && error.status === 404) {
          return sessionHistoryNotFound(request);
        }
        return errorResponse(error);
      }
    }
    const historyPut = path.match(/^\/internal\/session-history\/([^/]+)$/u);
    if (historyPut && request.method === "PUT") {
      try {
        return await putSessionHistory(request, env, historyPut[1]!);
      } catch (error) {
        return errorResponse(error);
      }
    }
    const isApiOrInternal = path === "/api" || path.startsWith("/api/") ||
      path === "/internal" || path.startsWith("/internal/");
    if (env.WEB_APP_ENABLED !== "true") {
      if (isApiOrInternal) return new Response(null, { status: 404, headers: { "Cache-Control": "no-store" } });
      if (path === "/") {
        const introUrl = new URL(request.url);
        introUrl.pathname = "/intro/";
        return env.ASSETS.fetch(new Request(introUrl, request));
      }
      if (PARKED_PAGES.has(path.replace(/\/$/u, ""))) {
        return new Response(null, { status: 302, headers: { Location: "/", "Cache-Control": "no-store" } });
      }
    }
    const isWorkerRoute = isApiOrInternal;
    if (!isWorkerRoute) return env.ASSETS.fetch(request);

    const origin = request.headers.get("Origin");
    let result: Response;
    try {
      result = await handle(request, env);
    } catch (error) {
      result = errorResponse(error);
    }
    if (result.status === 101) return result;
    const headers = new Headers(result.headers);
    if (isAllowedWebOrigin(origin, env, request.url)) {
      headers.set("Access-Control-Allow-Origin", origin!);
      headers.set("Access-Control-Allow-Credentials", "true");
      headers.set("Access-Control-Allow-Headers", "Authorization, Content-Type, X-CSRF-Token");
      headers.set("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS");
      headers.append("Vary", "Origin");
    }
    return new Response(result.body, { status: result.status, statusText: result.statusText, headers });
  },
};
