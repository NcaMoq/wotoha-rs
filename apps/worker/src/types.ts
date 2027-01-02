export interface Env {
  ASSETS: { fetch(request: Request): Promise<Response> };
  DB: D1Database;
  GUILD_ROOM: DurableObjectNamespace<import("./durable-room").GuildRoom>;
  ENVIRONMENT?: string;
  DEV_AUTH_ENABLED?: string;
  DEV_USER_ID?: string;
  DEV_USERNAME?: string;
  DEV_GUILD_IDS?: string;
  INTERNAL_BOT_TOKEN?: string;
  DISCORD_BOT_TOKEN?: string;
  DISCORD_CLIENT_ID?: string;
  DISCORD_CLIENT_SECRET?: string;
  DISCORD_REDIRECT_URI?: string;
  DISCORD_LAN_REDIRECT_URI?: string;
  SESSION_ENCRYPTION_KEY?: string;
  WEB_ORIGIN?: string;
  LOCAL_WEB_ORIGINS?: string;
  SESSION_TTL_SECONDS?: string;
  SESSION_HISTORY_TOKEN?: string;
  WEB_APP_ENABLED?: string;
}

export interface ActivitySession {
  userId: string;
  username: string;
  avatar: string | null;
  guildId: string;
  channelId: string;
  instanceId: string;
  expiresAtMs: number;
}

export interface Session {
  sessionHash: string;
  userId: string;
  username: string;
  avatar: string | null;
  csrfToken: string;
  accessTokenCiphertext: string | null;
  accessTokenIv: string | null;
  devGuildIds: string[] | null;
  expiresAtMs: number;
  authMode: "discord" | "development";
}

export interface ListenerEvent {
  user_id: string;
  listened_ms: number;
}

export interface PlaybackEvent {
  schema_version: number;
  event_type: string;
  playback: {
    playback_id: string;
    guild_id: string;
    source: string;
    source_id: string | null;
    request_source: string | null;
    request_source_id: string | null;
    request_url?: string | null;
    source_url?: string | null;
    title: string | null;
    artist: string | null;
    artwork_url?: string | null;
    duration_ms: number | null;
    isrc: string | null;
    requested_by: string | null;
    started_at_ms: number;
    ended_at_ms: number;
    played_ms: number;
    end_reason: string;
    enqueue_type: string;
    played_ms_quality: string;
  };
  listeners: ListenerEvent[];
}

export interface RoomSnapshot {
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
    playback_rate: 1;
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

export type RoomCommand =
  | { type: "enqueue"; command_id: string; user_id: string; url: string; process_epoch: string; revision: number }
  | { type: "skip" | "stop" | "toggle_loop" | "toggle_shuffle"; command_id: string; user_id: string; process_epoch: string; revision: number };

export type ApiErrorCode =
  | "unauthorized"
  | "forbidden"
  | "not_found"
  | "invalid_request"
  | "csrf_failed"
  | "oauth_not_configured"
  | "bot_offline"
  | "stale_revision"
  | "command_uncertain"
  | "unsupported_operation"
  | "internal_error";
