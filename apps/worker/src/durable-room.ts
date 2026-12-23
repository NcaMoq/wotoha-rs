import type { Env, RoomSnapshot } from "./types";
import { DurableObject } from "cloudflare:workers";

type StoredCommand = {
  commandId: string;
  bodyHash: string;
  status: "processing" | "completed";
  response: unknown | null;
};

type Pending = { resolve: (response: Response) => void; timer: ReturnType<typeof setTimeout> };

const encoder = new TextEncoder();

async function digest(value: string): Promise<string> {
  const bytes = await crypto.subtle.digest("SHA-256", encoder.encode(value));
  return [...new Uint8Array(bytes)].map((item) => item.toString(16).padStart(2, "0")).join("");
}

function response(value: unknown, status = 200): Response {
  return new Response(JSON.stringify(value), {
    status,
    headers: { "Content-Type": "application/json; charset=utf-8", "Cache-Control": "no-store" },
  });
}

function safeArtworkUrl(value: unknown): boolean {
  if (value === null || value === undefined) return true;
  if (typeof value !== "string" || value.length > 2048) return false;
  try {
    const url = new URL(value);
    if (url.protocol !== "https:" || url.username || url.password) return false;
    for (const key of url.searchParams.keys()) {
      const normalized = key.toLowerCase();
      if (["token", "sig", "signature", "auth", "auth_key", "key", "secret", "credential", "policy", "jwt", "hdnea"].includes(normalized) || normalized.startsWith("x-amz-") || normalized.startsWith("x-goog-")) return false;
    }
    return true;
  } catch { return false; }
}

function validSnapshot(value: unknown, guildId: string): value is RoomSnapshot {
  if (!value || typeof value !== "object") return false;
  const snapshot = value as Partial<RoomSnapshot>;
  return snapshot.schema_version === 1 && snapshot.guild_id === guildId &&
    typeof snapshot.process_epoch === "string" && snapshot.process_epoch.length > 0 && snapshot.process_epoch.length <= 100 &&
    Number.isSafeInteger(snapshot.revision) && Number(snapshot.revision) >= 0 &&
    Number.isSafeInteger(snapshot.updated_at_ms) && Array.isArray(snapshot.queue) && snapshot.queue.length <= 500 &&
    snapshot.queue.every((entry) => entry && safeArtworkUrl(entry.artwork_url) &&
      (entry.requester_id === undefined || entry.requester_id === null || /^\d{1,20}$/u.test(entry.requester_id))) &&
    (snapshot.current === null || (snapshot.current !== undefined && safeArtworkUrl(snapshot.current.artwork_url) &&
      (snapshot.current.requester_id === undefined || snapshot.current.requester_id === null || /^\d{1,20}$/u.test(snapshot.current.requester_id)))) &&
    (snapshot.voice_members === undefined || (Array.isArray(snapshot.voice_members) && snapshot.voice_members.length <= 200 &&
      snapshot.voice_members.every((userId) => typeof userId === "string" && /^\d{1,20}$/u.test(userId)))) &&
    typeof snapshot.connected === "boolean" && ["playing", "idle", "offline"].includes(String(snapshot.state));
}

export class GuildRoom extends DurableObject<Env> {
  private readonly pending = new Map<string, Pending>();

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    ctx.blockConcurrencyWhile(async () => {
      ctx.storage.sql.exec(`CREATE TABLE IF NOT EXISTS room_state (
        guild_id TEXT PRIMARY KEY NOT NULL,
        snapshot_json TEXT NOT NULL,
        snapshot_updated_at_ms INTEGER NOT NULL
      )`);
      ctx.storage.sql.exec(`CREATE TABLE IF NOT EXISTS command_ledger (
        command_id TEXT PRIMARY KEY NOT NULL,
        body_hash TEXT NOT NULL,
        status TEXT NOT NULL CHECK(status IN ('processing', 'completed')),
        response_json TEXT,
        created_at_ms INTEGER NOT NULL,
        updated_at_ms INTEGER NOT NULL
      )`);
      ctx.storage.sql.exec("CREATE INDEX IF NOT EXISTS idx_command_ledger_age ON command_ledger(updated_at_ms)");
      ctx.storage.sql.exec("DELETE FROM command_ledger WHERE updated_at_ms < ?", Date.now() - 7 * 86400_000);
    });
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const guildId = url.searchParams.get("guild_id") ?? "";
    if (!/^\d{1,20}$/u.test(guildId)) return response({ error: "invalid_guild_id" }, 400);
    if (url.pathname === "/bot") return this.acceptBot(request, guildId);
    if (url.pathname === "/client") return this.acceptClient(request, guildId);
    if (url.pathname === "/snapshot" && request.method === "GET") return this.getSnapshot(guildId);
    if (url.pathname === "/command" && request.method === "POST") return this.command(request, guildId);
    return response({ error: "not_found" }, 404);
  }

  private async acceptBot(request: Request, guildId: string): Promise<Response> {
    if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") return response({ error: "websocket_required" }, 426);
    const existing = this.ctx.getWebSockets("bot");
    for (const socket of existing) socket.close(1012, "bot_reconnected");
    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server, ["bot", guildId]);
    server.serializeAttachment({ role: "bot", guildId });
    const snapshot = await this.readSnapshot(guildId);
    server.send(JSON.stringify({ type: "hello", schema_version: 1, guild_id: guildId, snapshot }));
    return new Response(null, { status: 101, webSocket: client });
  }

  private async acceptClient(request: Request, guildId: string): Promise<Response> {
    if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") return response({ error: "websocket_required" }, 426);
    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server, ["client", guildId]);
    server.serializeAttachment({ role: "client", guildId });
    server.send(JSON.stringify({ type: "snapshot", snapshot: await this.snapshotWithConnection(guildId) }));
    return new Response(null, { status: 101, webSocket: client });
  }

  private async readSnapshot(guildId: string): Promise<RoomSnapshot | null> {
    const rows = this.ctx.storage.sql.exec<{ snapshot_json: string }>(
      "SELECT snapshot_json FROM room_state WHERE guild_id = ?", guildId,
    );
    const row = rows.next().value;
    if (!row) return null;
    try { return JSON.parse(row.snapshot_json) as RoomSnapshot; } catch { return null; }
  }

  private async getSnapshot(guildId: string): Promise<Response> {
    const snapshot = await this.snapshotWithConnection(guildId);
    if (!snapshot) return response({
      schema_version: 1,
      guild_id: guildId,
      process_epoch: "",
      revision: 0,
      updated_at_ms: Date.now(),
      connected: false,
      state: "offline",
      current: null,
      queue: [],
      voice_members: [],
      queue_count: 0,
      loop_enabled: false,
      shuffle_enabled: false,
      automix_enabled: false,
      stale: true,
    });
    return response({ ...snapshot, stale: !snapshot.connected });
  }

  private async snapshotWithConnection(guildId: string): Promise<RoomSnapshot | null> {
    const snapshot = await this.readSnapshot(guildId);
    if (!snapshot) return null;
    const connected = this.ctx.getWebSockets("bot").some((socket) => socket.readyState === WebSocket.OPEN);
    const state = connected ? snapshot.state : "offline";
    return {
      ...snapshot,
      connected,
      state,
      current: state === "playing" ? snapshot.current : null,
      queue: connected ? snapshot.queue : [],
      queue_count: connected ? snapshot.queue_count : 0,
      voice_members: connected ? (snapshot.voice_members ?? []) : [],
    };
  }

  private async command(request: Request, guildId: string): Promise<Response> {
    let body: Record<string, unknown>;
    try { body = await request.json() as Record<string, unknown>; } catch { return response({ error: "invalid_json" }, 400); }
    const commandId = body.command_id;
    if (typeof commandId !== "string" || !/^[0-9a-f-]{36}$/iu.test(commandId) ||
        typeof body.user_id !== "string" || !/^\d{1,20}$/u.test(body.user_id) ||
        !["enqueue", "skip", "stop", "toggle_loop", "toggle_shuffle"].includes(String(body.type)) ||
        typeof body.process_epoch !== "string" || !Number.isSafeInteger(body.revision)) return response({ error: "invalid_command" }, 400);
    if (body.type === "enqueue" && (typeof body.url !== "string" || body.url.length > 2048)) return response({ error: "invalid_command" }, 400);
    const normalized = JSON.stringify(body, Object.keys(body).sort());
    const bodyHash = await digest(normalized);
    const existing = this.ctx.storage.sql.exec<{ body_hash: string; status: string; response_json: string | null }>(
      "SELECT body_hash, status, response_json FROM command_ledger WHERE command_id = ?", commandId,
    ).next().value;
    if (existing) {
      if (existing.body_hash !== bodyHash) return response({ error: "command_id_conflict" }, 409);
      if (existing.status === "completed" && existing.response_json) return new Response(existing.response_json, { headers: { "Content-Type": "application/json", "Cache-Control": "no-store" } });
      return response({ error: "command_uncertain", command_id: commandId }, 409);
    }
    const snapshot = await this.readSnapshot(guildId);
    if (!snapshot || !this.ctx.getWebSockets("bot").some((socket) => socket.readyState === WebSocket.OPEN)) return response({ error: "bot_offline" }, 503);
    if (snapshot.process_epoch !== body.process_epoch || snapshot.revision !== body.revision) {
      return response({ error: "stale_revision", snapshot }, 409);
    }
    const bot = this.ctx.getWebSockets("bot").find((socket) => socket.readyState === WebSocket.OPEN);
    if (!bot) return response({ error: "bot_offline" }, 503);
    const now = Date.now();
    this.ctx.storage.sql.exec(
      "INSERT INTO command_ledger(command_id, body_hash, status, response_json, created_at_ms, updated_at_ms) VALUES (?, ?, 'processing', NULL, ?, ?)",
      commandId, bodyHash, now, now,
    );
    const command: Record<string, unknown> = { ...body, guild_id: guildId };
    return new Promise<Response>((resolve) => {
      const timer = setTimeout(() => {
        this.pending.delete(commandId);
        resolve(response({ error: "command_uncertain", command_id: commandId }, 504));
      }, 10_000);
      this.pending.set(commandId, { resolve, timer });
      try { bot.send(JSON.stringify({ type: "command", command })); }
      catch {
        clearTimeout(timer);
        this.pending.delete(commandId);
        this.ctx.storage.sql.exec("DELETE FROM command_ledger WHERE command_id = ?", commandId);
        resolve(response({ error: "bot_offline" }, 503));
      }
    });
  }

  async webSocketMessage(socket: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const tags = this.ctx.getTags(socket);
    if (!tags.includes("bot")) {
      socket.close(1008, "client_commands_not_supported");
      return;
    }
    const raw = typeof message === "string" ? message : new TextDecoder().decode(message);
    if (raw.length > 1_000_000) { socket.close(1009, "message_too_large"); return; }
    let payload: Record<string, unknown>;
    try { payload = JSON.parse(raw) as Record<string, unknown>; } catch { socket.close(1007, "invalid_json"); return; }
    if (payload.type === "snapshot" || payload.type === "state") {
      const snapshot = payload.snapshot;
      const guildId = tags[1] ?? "";
      if (!validSnapshot(snapshot, guildId)) { socket.close(1008, "invalid_snapshot"); return; }
      const current = await this.readSnapshot(guildId);
      if (current && current.process_epoch === snapshot.process_epoch && snapshot.revision < current.revision) return;
      const json = JSON.stringify(snapshot);
      this.ctx.storage.sql.exec(
        "INSERT INTO room_state(guild_id, snapshot_json, snapshot_updated_at_ms) VALUES (?, ?, ?) ON CONFLICT(guild_id) DO UPDATE SET snapshot_json=excluded.snapshot_json, snapshot_updated_at_ms=excluded.snapshot_updated_at_ms",
        guildId, json, snapshot.updated_at_ms,
      );
      this.broadcast({ type: "snapshot", snapshot });
      return;
    }
    if (payload.type === "command_result" && payload.command_id && typeof payload.command_id === "string") {
      const commandId = payload.command_id;
      const result = { command_id: commandId, ok: payload.ok === true, result: payload.result ?? null, error: typeof payload.error === "string" ? payload.error : null };
      const serialized = JSON.stringify(result);
      this.ctx.storage.sql.exec("UPDATE command_ledger SET status='completed', response_json=?, updated_at_ms=? WHERE command_id=?", serialized, Date.now(), commandId);
      const pending = this.pending.get(commandId);
      if (pending) {
        clearTimeout(pending.timer);
        this.pending.delete(commandId);
        pending.resolve(new Response(serialized, { status: result.ok ? 200 : 409, headers: { "Content-Type": "application/json", "Cache-Control": "no-store" } }));
      }
      this.broadcast({ type: "command_result", ...result });
      return;
    }
    socket.close(1008, "unsupported_message");
  }

  async webSocketClose(socket: WebSocket, code: number, reason: string, wasClean: boolean): Promise<void> {
    const tags = this.ctx.getTags(socket);
    if (tags.includes("bot")) {
      const guildId = tags[1];
      if (guildId) {
        const anotherBotIsOpen = this.ctx.getWebSockets("bot").some((candidate) => candidate !== socket && candidate.readyState === WebSocket.OPEN);
        if (!anotherBotIsOpen) {
          const snapshot = await this.readSnapshot(guildId);
          if (snapshot) {
            const disconnected = {
              ...snapshot,
              connected: false,
              state: "offline" as const,
              current: null,
              queue: [],
              queue_count: 0,
              voice_members: [],
            };
            this.ctx.storage.sql.exec(
              "UPDATE room_state SET snapshot_json = ?, snapshot_updated_at_ms = ? WHERE guild_id = ?",
              JSON.stringify(disconnected), Date.now(), guildId,
            );
          }
          this.broadcast({ type: "connection", connected: false, guild_id: guildId, stale: true, at_ms: Date.now() });
        }
      }
    }
    try { socket.close(code, reason); } catch { /* already closed */ }
    void wasClean;
  }

  async webSocketError(socket: WebSocket): Promise<void> {
    try { socket.close(1011, "websocket_error"); } catch { /* already closed */ }
  }

  private broadcast(value: unknown): void {
    const serialized = JSON.stringify(value);
    for (const socket of this.ctx.getWebSockets("client")) {
      if (socket.readyState === WebSocket.OPEN) {
        try { socket.send(serialized); } catch { /* a closing listener will be cleaned up by DO */ }
      }
    }
  }
}
