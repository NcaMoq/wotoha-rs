import type { ActivitySession, Env, Session } from "./types";

export const SESSION_COOKIE = "wotoha_session";
export const OAUTH_STATE_COOKIE = "wotoha_oauth_state";
const PRODUCTION_WEB_ORIGIN = "https://wotoha.ncamoq.com";
const PRODUCTION_ALLOWED_ORIGINS = new Set([
  PRODUCTION_WEB_ORIGIN,
  "https://wotoha-web.ncamoqi.workers.dev",
]);
const DISCORD_API = "https://discord.com/api/v10";
const DISCORD_TOKEN_URL = "https://discord.com/api/v10/oauth2/token";
const SESSION_TTL_DEFAULT_SECONDS = 7 * 24 * 60 * 60;
const GUILD_MEMBERSHIP_CACHE_TTL_MS = 90_000;
const GUILD_MEMBERSHIP_STALE_TTL_MS = 3 * 60_000;
const GUILD_MEMBERSHIP_RETRY_COOLDOWN_MS = 15_000;
const GUILD_MEMBERSHIP_CACHE_LIMIT = 1_000;

type DiscordGuild = { id: string; name: string; icon: string | null; permissions: string };
type CachedGuildMembership = {
  fetchedAtMs: number;
  expiresAtMs: number;
  guilds: DiscordGuild[];
};
const guildMembershipCache = new Map<string, CachedGuildMembership>();
const guildMembershipInFlight = new Map<string, Promise<DiscordGuild[]>>();
const guildMembershipRetryAfter = new Map<string, number>();

function setGuildMembershipRetryAfter(sessionHash: string, retryAfterMs: number): void {
  if (guildMembershipRetryAfter.size >= GUILD_MEMBERSHIP_CACHE_LIMIT && !guildMembershipRetryAfter.has(sessionHash)) {
    for (const [key, expiry] of guildMembershipRetryAfter) {
      if (expiry <= nowMs()) guildMembershipRetryAfter.delete(key);
    }
    if (guildMembershipRetryAfter.size >= GUILD_MEMBERSHIP_CACHE_LIMIT) {
      const oldest = guildMembershipRetryAfter.keys().next().value;
      if (oldest) guildMembershipRetryAfter.delete(oldest);
    }
  }
  guildMembershipRetryAfter.set(sessionHash, retryAfterMs);
}

export class HttpError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message = code,
  ) {
    super(message);
  }
}

class RetryableDiscordGuildsError extends HttpError {
  constructor() {
    super(502, "discord_guilds_unavailable");
  }
}

export function isLocalDevelopment(env: Env): boolean {
  return env.ENVIRONMENT === "local" && env.DEV_AUTH_ENABLED === "true";
}

export function isAllowedWebOrigin(origin: string | null, env: Env, requestUrl: string): boolean {
  if (!origin) return false;
  if (env.ENVIRONMENT === "production") {
    try {
      const requestOrigin = new URL(requestUrl).origin;
      return origin === requestOrigin && PRODUCTION_ALLOWED_ORIGINS.has(requestOrigin);
    } catch {
      return false;
    }
  }
  const configured = env.WEB_ORIGIN ?? new URL(requestUrl).origin;
  if (origin === configured) return true;
  if (env.ENVIRONMENT !== "local") return false;
  try {
    if (origin === new URL(requestUrl).origin) return true;
  } catch {
    return false;
  }
  const localOrigins = (env.LOCAL_WEB_ORIGINS ?? "")
    .split(",")
    .map((item) => item.trim())
    .filter(Boolean);
  if (localOrigins.includes(origin)) return true;
  try {
    const expected = new URL(configured);
    const supplied = new URL(origin);
    return expected.port === supplied.port &&
      expected.protocol === supplied.protocol &&
      ["localhost", "127.0.0.1"].includes(expected.hostname) &&
      ["localhost", "127.0.0.1"].includes(supplied.hostname);
  } catch {
    return false;
  }
}

export function nowMs(): number {
  return Date.now();
}

export function randomToken(bytes = 32): string {
  const data = crypto.getRandomValues(new Uint8Array(bytes));
  return base64UrlEncode(data);
}

export async function sha256Hex(value: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(value));
  return [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
}

function base64UrlEncode(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/u, "");
}

function base64UrlDecode(value: string): Uint8Array {
  const base64 = value.replaceAll("-", "+").replaceAll("_", "/");
  const binary = atob(base64 + "=".repeat((4 - (base64.length % 4)) % 4));
  return Uint8Array.from(binary, (character) => character.charCodeAt(0));
}

function cookieName(env: Env): string {
  return env.ENVIRONMENT === "local" ? SESSION_COOKIE : `__Host-${SESSION_COOKIE}`;
}

function stateCookieName(env: Env): string {
  return env.ENVIRONMENT === "local" ? OAUTH_STATE_COOKIE : `__Host-${OAUTH_STATE_COOKIE}`;
}

function cookieOptions(env: Env, maxAgeSeconds: number): string {
  const secure = env.ENVIRONMENT === "local" ? "" : "; Secure";
  return `Path=/; HttpOnly; SameSite=Lax; Max-Age=${maxAgeSeconds}${secure}`;
}

function readCookie(request: Request, name: string): string | null {
  const cookie = request.headers.get("Cookie");
  if (!cookie) return null;
  for (const item of cookie.split(";")) {
    const separator = item.indexOf("=");
    if (separator < 0) continue;
    if (item.slice(0, separator).trim() === name) {
      try {
        return decodeURIComponent(item.slice(separator + 1).trim());
      } catch {
        return null;
      }
    }
  }
  return null;
}

export function setSessionCookie(env: Env, token: string): string {
  const configuredTtl = Number(env.SESSION_TTL_SECONDS ?? SESSION_TTL_DEFAULT_SECONDS);
  const maxAge = Number.isFinite(configuredTtl)
    ? Math.max(60, Math.min(configuredTtl, SESSION_TTL_DEFAULT_SECONDS))
    : SESSION_TTL_DEFAULT_SECONDS;
  return `${cookieName(env)}=${encodeURIComponent(token)}; ${cookieOptions(env, maxAge)}`;
}

export function clearSessionCookie(env: Env): string {
  return `${cookieName(env)}=; ${cookieOptions(env, 0)}`;
}

export function setOAuthStateCookie(env: Env, state: string): string {
  const secure = env.ENVIRONMENT === "local" ? "" : "; Secure";
  return `${stateCookieName(env)}=${encodeURIComponent(state)}; Path=/; HttpOnly; SameSite=Lax; Max-Age=600${secure}`;
}

export function clearOAuthStateCookie(env: Env): string {
  const secure = env.ENVIRONMENT === "local" ? "" : "; Secure";
  return `${stateCookieName(env)}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0${secure}`;
}

export async function readOAuthStateCookie(request: Request, env: Env): Promise<string | null> {
  return readCookie(request, stateCookieName(env));
}

export async function resolveSession(request: Request, env: Env): Promise<Session | null> {
  const rawToken = readCookie(request, cookieName(env));
  if (!rawToken || rawToken.length > 256) return null;
  const sessionHash = await sha256Hex(rawToken);
  const row = await env.DB.prepare(
    `SELECT session_id_hash, user_id, username, avatar, csrf_token,
            access_token_ciphertext, access_token_iv, dev_guild_ids_json,
            auth_mode, expires_at_ms
       FROM sessions WHERE session_id_hash = ?1`,
  )
    .bind(sessionHash)
    .first<{
      session_id_hash: string;
      user_id: string;
      username: string;
      avatar: string | null;
      csrf_token: string;
      access_token_ciphertext: string | null;
      access_token_iv: string | null;
      dev_guild_ids_json: string | null;
      auth_mode: "discord" | "development";
      expires_at_ms: number;
    }>();
  if (!row) return null;
  if (!Number.isSafeInteger(row.expires_at_ms) || row.expires_at_ms <= nowMs()) {
    await env.DB.prepare("DELETE FROM sessions WHERE session_id_hash = ?1")
      .bind(sessionHash)
      .run();
    return null;
  }
  let devGuildIds: string[] | null = null;
  if (row.dev_guild_ids_json) {
    try {
      const parsed: unknown = JSON.parse(row.dev_guild_ids_json);
      if (Array.isArray(parsed) && parsed.every((item) => typeof item === "string")) {
        devGuildIds = parsed;
      }
    } catch {
      devGuildIds = [];
    }
  }
  return {
    sessionHash: row.session_id_hash,
    userId: row.user_id,
    username: row.username,
    avatar: row.avatar,
    csrfToken: row.csrf_token,
    accessTokenCiphertext: row.access_token_ciphertext,
    accessTokenIv: row.access_token_iv,
    devGuildIds,
    expiresAtMs: row.expires_at_ms,
    authMode: row.auth_mode,
  };
}

export function requireSession(session: Session | null): Session {
  if (!session) throw new HttpError(401, "unauthorized");
  return session;
}

export async function verifyCsrf(request: Request, env: Env, session: Session): Promise<void> {
  const origin = request.headers.get("Origin");
  if (!isAllowedWebOrigin(origin, env, request.url)) throw new HttpError(403, "csrf_failed");
  const supplied = request.headers.get("X-CSRF-Token") ?? "";
  if (!constantTimeEqual(supplied, session.csrfToken)) throw new HttpError(403, "csrf_failed");
}

function constantTimeEqual(left: string, right: string): boolean {
  const a = new TextEncoder().encode(left);
  const b = new TextEncoder().encode(right);
  let difference = a.length ^ b.length;
  const length = Math.max(a.length, b.length);
  for (let index = 0; index < length; index += 1) {
    difference |= (a[index] ?? 0) ^ (b[index] ?? 0);
  }
  return difference === 0;
}

function importAesKey(encodedKey: string): Promise<CryptoKey> {
  let raw: Uint8Array;
  try {
    raw = base64UrlDecode(encodedKey);
  } catch {
    throw new HttpError(500, "session_encryption_misconfigured");
  }
  if (raw.byteLength !== 32) throw new HttpError(500, "session_encryption_misconfigured");
  return crypto.subtle.importKey("raw", new Uint8Array(raw).buffer as ArrayBuffer, "AES-GCM", false, ["encrypt", "decrypt"]);
}

export async function encryptAccessToken(
  token: string,
  encodedKey: string,
): Promise<{ ciphertext: string; iv: string }> {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const key = await importAesKey(encodedKey);
  const encrypted = await crypto.subtle.encrypt({ name: "AES-GCM", iv: new Uint8Array(iv).buffer as ArrayBuffer }, key, new TextEncoder().encode(token));
  return { ciphertext: base64UrlEncode(new Uint8Array(encrypted)), iv: base64UrlEncode(iv) };
}

export async function decryptAccessToken(
  ciphertext: string,
  iv: string,
  encodedKey: string,
): Promise<string> {
  try {
    const key = await importAesKey(encodedKey);
    const plaintext = await crypto.subtle.decrypt(
      { name: "AES-GCM", iv: new Uint8Array(base64UrlDecode(iv)).buffer as ArrayBuffer },
      key,
      new Uint8Array(base64UrlDecode(ciphertext)).buffer as ArrayBuffer,
    );
    return new TextDecoder().decode(plaintext);
  } catch {
    throw new HttpError(401, "reauthentication_required");
  }
}

const ACTIVITY_SESSION_TTL_MS = 6 * 60 * 60 * 1000;

export async function createActivitySessionToken(
  env: Env,
  session: Omit<ActivitySession, "expiresAtMs">,
): Promise<{ token: string; expiresAtMs: number }> {
  if (!env.SESSION_ENCRYPTION_KEY) throw new HttpError(503, "activity_auth_not_configured");
  const now = nowMs();
  const expiresAtMs = now + ACTIVITY_SESSION_TTL_MS;
  const encrypted = await encryptAccessToken(JSON.stringify({ ...session, issuedAtMs: now, expiresAtMs }), env.SESSION_ENCRYPTION_KEY);
  return { token: `${encrypted.iv}.${encrypted.ciphertext}`, expiresAtMs };
}

export async function resolveActivitySession(request: Request, env: Env): Promise<ActivitySession | null> {
  const authorization = request.headers.get("Authorization");
  if (!authorization) return null;
  const match = authorization.match(/^Bearer ([A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)$/u);
  if (!match || match[1]!.length > 4096 || !env.SESSION_ENCRYPTION_KEY) {
    throw new HttpError(401, "activity_session_invalid");
  }
  const [iv, ciphertext] = match[1]!.split(".");
  if (!iv || !ciphertext) throw new HttpError(401, "activity_session_invalid");
  let plaintext: string;
  try {
    plaintext = await decryptAccessToken(ciphertext, iv, env.SESSION_ENCRYPTION_KEY);
  } catch {
    throw new HttpError(401, "activity_session_invalid");
  }
  let value: unknown;
  try { value = JSON.parse(plaintext) as unknown; } catch { throw new HttpError(401, "activity_session_invalid"); }
  if (!value || typeof value !== "object" || Array.isArray(value)) throw new HttpError(401, "activity_session_invalid");
  const claims = value as Record<string, unknown>;
  const now = nowMs();
  if (
    typeof claims.userId !== "string" || !/^\d{1,20}$/u.test(claims.userId) ||
    typeof claims.username !== "string" || claims.username.length < 1 || claims.username.length > 128 ||
    (claims.avatar !== null && typeof claims.avatar !== "string") ||
    typeof claims.guildId !== "string" || !/^\d{1,20}$/u.test(claims.guildId) ||
    typeof claims.channelId !== "string" || !/^\d{1,20}$/u.test(claims.channelId) ||
    typeof claims.instanceId !== "string" || claims.instanceId.length < 1 || claims.instanceId.length > 256 ||
    !Number.isSafeInteger(claims.issuedAtMs) || !Number.isSafeInteger(claims.expiresAtMs) ||
    Number(claims.issuedAtMs) > now + 30_000 || Number(claims.expiresAtMs) <= now ||
    Number(claims.expiresAtMs) - Number(claims.issuedAtMs) > ACTIVITY_SESSION_TTL_MS
  ) throw new HttpError(401, "activity_session_expired");
  return {
    userId: claims.userId,
    username: claims.username,
    avatar: typeof claims.avatar === "string" ? claims.avatar : null,
    guildId: claims.guildId,
    channelId: claims.channelId,
    instanceId: claims.instanceId,
    expiresAtMs: Number(claims.expiresAtMs),
  };
}

function oauthRedirectUri(request: Request, env: Env): string {
  if (env.ENVIRONMENT === "local" && env.DISCORD_LAN_REDIRECT_URI) {
    const lanRedirect = new URL(env.DISCORD_LAN_REDIRECT_URI);
    if (new URL(request.url).hostname === lanRedirect.hostname) return lanRedirect.toString();
  }
  if (env.ENVIRONMENT === "local") return new URL("/api/auth/discord/callback", request.url).toString();
  const requestOrigin = new URL(request.url).origin;
  if (!PRODUCTION_ALLOWED_ORIGINS.has(requestOrigin)) throw new HttpError(503, "oauth_not_configured");
  return new URL("/api/auth/discord/callback", requestOrigin).toString();
}

function oauthWebOrigin(request: Request, env: Env): string {
  if (env.ENVIRONMENT === "local") {
    const callbackHost = new URL(request.url).hostname;
    const matchingOrigin = (env.LOCAL_WEB_ORIGINS ?? "")
      .split(",")
      .map((item) => item.trim())
      .find((item) => {
        try { return new URL(item).hostname === callbackHost; } catch { return false; }
      });
    if (matchingOrigin) return new URL(matchingOrigin).origin;
  }
  if (env.ENVIRONMENT === "production") {
    const requestOrigin = new URL(request.url).origin;
    if (PRODUCTION_ALLOWED_ORIGINS.has(requestOrigin)) return requestOrigin;
    throw new HttpError(503, "oauth_not_configured");
  }
  return env.WEB_ORIGIN ?? new URL(request.url).origin;
}

export async function beginDiscordOAuth(request: Request, env: Env): Promise<Response> {
  if (!env.DISCORD_CLIENT_ID) throw new HttpError(503, "oauth_not_configured");
  if (env.ENVIRONMENT === "production" && new URL(request.url).origin !== PRODUCTION_WEB_ORIGIN) {
    return new Response(null, {
      status: 302,
      headers: {
        Location: new URL("/api/auth/discord", PRODUCTION_WEB_ORIGIN).toString(),
        "Cache-Control": "no-store",
      },
    });
  }
  const state = randomToken(24);
  const authorize = new URL("https://discord.com/oauth2/authorize");
  authorize.searchParams.set("client_id", env.DISCORD_CLIENT_ID);
  authorize.searchParams.set("redirect_uri", oauthRedirectUri(request, env));
  authorize.searchParams.set("response_type", "code");
  authorize.searchParams.set("scope", "identify guilds");
  authorize.searchParams.set("state", state);
  return new Response(null, {
    status: 302,
    headers: {
      Location: authorize.toString(),
      "Cache-Control": "no-store",
      "Set-Cookie": setOAuthStateCookie(env, state),
    },
  });
}

export async function completeDiscordOAuth(request: Request, env: Env): Promise<Response> {
  if (!env.DISCORD_CLIENT_ID || !env.DISCORD_CLIENT_SECRET || !env.SESSION_ENCRYPTION_KEY) {
    throw new HttpError(503, "oauth_not_configured");
  }
  const url = new URL(request.url);
  const code = url.searchParams.get("code");
  const suppliedState = url.searchParams.get("state") ?? "";
  const cookieState = await readOAuthStateCookie(request, env);
  if (!code || code.length > 2048 || !cookieState || !constantTimeEqual(suppliedState, cookieState)) {
    throw new HttpError(400, "oauth_state_invalid");
  }
  const redirectUri = oauthRedirectUri(request, env);
  const tokenResponse = await fetch(DISCORD_TOKEN_URL, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      client_id: env.DISCORD_CLIENT_ID,
      client_secret: env.DISCORD_CLIENT_SECRET,
      grant_type: "authorization_code",
      code,
      redirect_uri: redirectUri,
    }),
  });
  if (!tokenResponse.ok) throw new HttpError(502, "oauth_exchange_failed");
  const tokenBody = await tokenResponse.json<{
    access_token?: unknown;
    token_type?: unknown;
    expires_in?: unknown;
    scope?: unknown;
  }>();
  if (
    typeof tokenBody.access_token !== "string" ||
    typeof tokenBody.expires_in !== "number" ||
    typeof tokenBody.scope !== "string" ||
    !tokenBody.scope.split(" ").includes("identify") ||
    !tokenBody.scope.split(" ").includes("guilds")
  ) {
    throw new HttpError(502, "oauth_response_invalid");
  }
  const meResponse = await fetch(`${DISCORD_API}/users/@me`, {
    headers: { Authorization: `Bearer ${tokenBody.access_token}` },
  });
  if (!meResponse.ok) throw new HttpError(502, "discord_profile_unavailable");
  const user = await meResponse.json<{ id?: unknown; username?: unknown; avatar?: unknown }>();
  if (
    typeof user.id !== "string" ||
    !/^\d{1,20}$/u.test(user.id) ||
    typeof user.username !== "string" ||
    user.username.length > 128 ||
    (user.avatar !== null && user.avatar !== undefined && typeof user.avatar !== "string")
  ) {
    throw new HttpError(502, "discord_profile_invalid");
  }

  const encrypted = await encryptAccessToken(tokenBody.access_token, env.SESSION_ENCRYPTION_KEY);
  const rawSession = randomToken(32);
  const sessionHash = await sha256Hex(rawSession);
  const csrfToken = randomToken(24);
  const configuredTtl = Number(env.SESSION_TTL_SECONDS ?? SESSION_TTL_DEFAULT_SECONDS);
  const sessionTtl = Math.max(
    60,
    Math.min(
      Number.isFinite(configuredTtl) ? configuredTtl : SESSION_TTL_DEFAULT_SECONDS,
      tokenBody.expires_in,
      SESSION_TTL_DEFAULT_SECONDS,
    ),
  );
  const now = nowMs();
  await env.DB.batch([
    env.DB.prepare("DELETE FROM sessions WHERE expires_at_ms <= ?1").bind(now),
    env.DB.prepare(
      `INSERT INTO sessions
        (session_id_hash, user_id, username, avatar, csrf_token, access_token_ciphertext,
         access_token_iv, dev_guild_ids_json, auth_mode, created_at_ms, expires_at_ms)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 'discord', ?8, ?9)`,
    ).bind(
      sessionHash,
      user.id,
      user.username,
      typeof user.avatar === "string" ? user.avatar : null,
      csrfToken,
      encrypted.ciphertext,
      encrypted.iv,
      now,
      now + sessionTtl * 1000,
    ),
  ]);
  return new Response(null, {
    status: 302,
    headers: [
      ["Location", oauthWebOrigin(request, env)],
      ["Set-Cookie", setSessionCookie(env, rawSession)],
      ["Set-Cookie", clearOAuthStateCookie(env)],
      ["Cache-Control", "no-store"],
    ],
  });
}

export async function createDevelopmentSession(env: Env): Promise<{ token: string; csrfToken: string; expiresAtMs: number }> {
  if (!isLocalDevelopment(env)) throw new HttpError(404, "not_found");
  const userId = env.DEV_USER_ID ?? "987654321012345678";
  if (!/^\d{1,20}$/u.test(userId)) throw new HttpError(500, "development_auth_misconfigured");
  const guildIds = (env.DEV_GUILD_IDS ?? "")
    .split(",")
    .map((item) => item.trim())
    .filter((item) => /^\d{1,20}$/u.test(item))
    .slice(0, 100);
  const token = randomToken(32);
  const sessionHash = await sha256Hex(token);
  const csrfToken = randomToken(24);
  const now = nowMs();
  const expiresAtMs = now + 12 * 60 * 60 * 1000;
  await env.DB.prepare(
    `INSERT INTO sessions
      (session_id_hash, user_id, username, avatar, csrf_token, access_token_ciphertext,
       access_token_iv, dev_guild_ids_json, auth_mode, created_at_ms, expires_at_ms)
     VALUES (?1, ?2, ?3, NULL, ?4, NULL, NULL, ?5, 'development', ?6, ?7)`,
  )
    .bind(
      sessionHash,
      userId,
      (env.DEV_USERNAME ?? "Local Developer").slice(0, 128),
      csrfToken,
      JSON.stringify(guildIds),
      now,
      expiresAtMs,
    )
    .run();
  return { token, csrfToken, expiresAtMs };
}

export async function discordGuildsForSession(
  env: Env,
  session: Session,
  options: { allowStaleOnFailure?: boolean; requireFresh?: boolean } = {},
): Promise<Array<{
  id: string;
  name: string;
  icon: string | null;
  permissions: string;
}>> {
  if (session.authMode === "development") {
    return (session.devGuildIds ?? []).map((id) => ({
      id,
      name: `Local Guild ${id}`,
      icon: null,
      permissions: "0",
    }));
  }
  const now = nowMs();
  let cached = guildMembershipCache.get(session.sessionHash);
  if (cached && cached.expiresAtMs > now && options.requireFresh !== true) return cached.guilds;
  if (cached && now - cached.fetchedAtMs > GUILD_MEMBERSHIP_STALE_TTL_MS) {
    guildMembershipCache.delete(session.sessionHash);
    cached = undefined;
  }
  const retryAfterMs = guildMembershipRetryAfter.get(session.sessionHash);
  if (retryAfterMs && retryAfterMs > now) {
    if (options.allowStaleOnFailure === true && cached) return cached.guilds;
    throw new RetryableDiscordGuildsError();
  }
  if (retryAfterMs) guildMembershipRetryAfter.delete(session.sessionHash);
  if (!env.SESSION_ENCRYPTION_KEY || !session.accessTokenCiphertext || !session.accessTokenIv) {
    throw new HttpError(401, "reauthentication_required");
  }
  let refresh = guildMembershipInFlight.get(session.sessionHash);
  if (!refresh) {
    refresh = fetchDiscordGuilds(env, session)
      .then((guilds) => {
        const fetchedAtMs = nowMs();
        guildMembershipRetryAfter.delete(session.sessionHash);
        if (guildMembershipCache.size >= GUILD_MEMBERSHIP_CACHE_LIMIT && !guildMembershipCache.has(session.sessionHash)) {
          const oldest = guildMembershipCache.keys().next().value;
          if (oldest) guildMembershipCache.delete(oldest);
        }
        guildMembershipCache.set(session.sessionHash, {
          fetchedAtMs,
          expiresAtMs: fetchedAtMs + GUILD_MEMBERSHIP_CACHE_TTL_MS,
          guilds,
        });
        return guilds;
      })
      .catch((error: unknown) => {
        if (error instanceof RetryableDiscordGuildsError) {
          setGuildMembershipRetryAfter(session.sessionHash, nowMs() + GUILD_MEMBERSHIP_RETRY_COOLDOWN_MS);
        }
        throw error;
      })
      .finally(() => {
        if (guildMembershipInFlight.get(session.sessionHash) === refresh) {
          guildMembershipInFlight.delete(session.sessionHash);
        }
      });
    guildMembershipInFlight.set(session.sessionHash, refresh);
  }
  try {
    return await refresh;
  } catch (error) {
    const latest = guildMembershipCache.get(session.sessionHash);
    if (
      options.allowStaleOnFailure === true &&
      error instanceof RetryableDiscordGuildsError &&
      latest &&
      nowMs() - latest.fetchedAtMs <= GUILD_MEMBERSHIP_STALE_TTL_MS
    ) return latest.guilds;
    throw error;
  }
}

async function fetchDiscordGuilds(env: Env, session: Session): Promise<DiscordGuild[]> {
  const token = await decryptAccessToken(
    session.accessTokenCiphertext!,
    session.accessTokenIv!,
    env.SESSION_ENCRYPTION_KEY!,
  );
  for (let attempt = 0; attempt < 2; attempt += 1) {
    let response: Response;
    try {
      response = await fetch(`${DISCORD_API}/users/@me/guilds?limit=200`, {
        headers: { Authorization: `Bearer ${token}` },
      });
    } catch {
      if (attempt === 0) {
        await new Promise((resolve) => setTimeout(resolve, 250));
        continue;
      }
      console.warn("Discord guild list request failed after retry", { failure: "network" });
      throw new RetryableDiscordGuildsError();
    }
    if (response.status === 401) throw new HttpError(401, "reauthentication_required");
    if (!response.ok) {
      const retryable = response.status === 429 || response.status >= 500;
      if (retryable && attempt === 0) {
        const retryAfter = Number(response.headers.get("Retry-After") ?? response.headers.get("X-RateLimit-Reset-After"));
        const delayMs = Number.isFinite(retryAfter)
          ? Math.max(100, Math.min(1_200, retryAfter * 1_000))
          : 250;
        await new Promise((resolve) => setTimeout(resolve, delayMs));
        continue;
      }
      console.warn("Discord guild list API returned an error", { status: response.status });
      if (retryable) throw new RetryableDiscordGuildsError();
      throw new HttpError(502, "discord_guilds_unavailable");
    }
    let guilds: unknown;
    try {
      guilds = await response.json<unknown>();
    } catch {
      throw new HttpError(502, "discord_guilds_invalid");
    }
    if (!Array.isArray(guilds) || guilds.length > 200) throw new HttpError(502, "discord_guilds_invalid");
    return guilds.flatMap((guild) => {
      if (
        typeof guild !== "object" ||
        guild === null ||
        typeof (guild as Record<string, unknown>).id !== "string" ||
        !/^\d{1,20}$/u.test((guild as Record<string, unknown>).id as string) ||
        typeof (guild as Record<string, unknown>).name !== "string" ||
        typeof (guild as Record<string, unknown>).permissions !== "string"
      ) return [];
      const value = guild as Record<string, unknown>;
      return [{
        id: value.id as string,
        name: (value.name as string).slice(0, 128),
        icon: typeof value.icon === "string" ? value.icon : null,
        permissions: value.permissions as string,
      }];
    });
  }
  throw new RetryableDiscordGuildsError();
}

export function invalidateGuildMembershipCache(sessionHash: string): void {
  guildMembershipCache.delete(sessionHash);
  guildMembershipRetryAfter.delete(sessionHash);
}

export function hasManageGuildPermission(permissions: string): boolean {
  try {
    const bits = BigInt(permissions);
    return (bits & (1n << 5n)) !== 0n || (bits & (1n << 3n)) !== 0n;
  } catch {
    return false;
  }
}

export function constantTimeSecretEqual(left: string, right: string): boolean {
  return constantTimeEqual(left, right);
}
