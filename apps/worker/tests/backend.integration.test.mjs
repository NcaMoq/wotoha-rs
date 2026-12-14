import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { randomUUID } from "node:crypto";
import test from "node:test";
import WebSocket from "ws";

const base = process.env.WOTOHA_TEST_BASE_URL ?? "http://127.0.0.1:8787";
const origin = "http://localhost:4321";
const guildId = "1497533791348985866";
const userId = "987654321012345678";

function readLocalToken(text) {
  const value = text.split(/\r?\n/u).find((line) => line.startsWith("INTERNAL_BOT_TOKEN="));
  return value?.slice("INTERNAL_BOT_TOKEN=".length) ?? "";
}

function waitForMessage(socket, predicate, timeoutMs = 4000) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("WebSocket message timed out")), timeoutMs);
    const onMessage = (data) => {
      let message;
      try { message = JSON.parse(data.toString()); } catch { return; }
      if (!predicate(message)) return;
      clearTimeout(timer);
      socket.off("message", onMessage);
      resolve(message);
    };
    socket.on("message", onMessage);
  });
}

test("local API, D1 idempotency, access control, recap, and hibernatable room", {
  skip: !process.env.WOTOHA_TEST_BASE_URL,
}, async () => {
  const localVars = await readFile(new URL("../.dev.vars", import.meta.url), "utf8");
  const botToken = readLocalToken(localVars);
  assert.ok(botToken.length >= 32, "local internal token must be configured");

  const unauthorized = await fetch(`${base}/api/me`);
  assert.equal(unauthorized.status, 401);

  const aliasOrigin = await fetch(`${base}/api/me`, { headers: { Origin: "http://127.0.0.1:4321" } });
  assert.equal(aliasOrigin.status, 401);
  assert.equal(aliasOrigin.headers.get("access-control-allow-origin"), "http://127.0.0.1:4321");

  const login = await fetch(`${base}/api/auth/dev`, {
    method: "POST",
    headers: { Origin: origin },
  });
  assert.equal(login.status, 201);
  const cookie = login.headers.get("set-cookie")?.split(";")[0];
  const loginData = await login.json();
  assert.ok(cookie);
  assert.ok(loginData.csrf_token);

  const me = await fetch(`${base}/api/me`, { headers: { Cookie: cookie } });
  assert.equal(me.status, 200);
  assert.equal((await me.json()).user.id, userId);

  const internalUnauthorized = await fetch(`${base}/internal/telemetry/batch`, {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ events: [] }),
  });
  assert.equal(internalUnauthorized.status, 401);

  const now = Date.now();
  const playbackId = `integration-${randomUUID()}`;
  const event = {
    schema_version: 1,
    event_type: "playback.ended",
    playback: {
      playback_id: playbackId,
      guild_id: guildId,
      source: "youtube",
      source_id: "test-video-1",
      request_source: "spotify",
      request_source_id: "test-track-1",
      request_url: "https://open.spotify.com/track/test-track-1",
      source_url: "https://www.youtube.com/watch?v=test-video-1",
      title: "Local integration track",
      artist: "Integration artist",
      artwork_url: "https://example.com/cover.jpg",
      duration_ms: 60_000,
      isrc: null,
      requested_by: userId,
      started_at_ms: now - 10_000,
      ended_at_ms: now,
      played_ms: 10_000,
      end_reason: "completed",
      enqueue_type: "loop",
      played_ms_quality: "legacy_estimate",
    },
    listeners: [{ user_id: userId, listened_ms: 8_000 }],
  };
  const internalHeaders = {
    Authorization: `Bearer ${botToken}`,
    "Content-Type": "application/json",
  };
  const ingest = async (events) => fetch(`${base}/internal/telemetry/batch`, {
    method: "POST", headers: internalHeaders, body: JSON.stringify({ events }),
  });
  const firstIngest = await ingest([event]);
  assert.equal(firstIngest.status, 200);
  assert.deepEqual(await firstIngest.json(), { accepted: 1, inserted: 1, duplicates: 0, rejected: 0 });
  const duplicateIngest = await ingest([event]);
  assert.equal(duplicateIngest.status, 200);
  assert.deepEqual(await duplicateIngest.json(), { accepted: 0, inserted: 0, duplicates: 1, rejected: 0 });
  const duplicateInBatch = await ingest([event, event]);
  assert.equal(duplicateInBatch.status, 400);
  const secretUrl = structuredClone(event);
  secretUrl.playback.request_url = "https://open.spotify.com/track/test-track-1?token=secret";
  assert.equal((await ingest([secretUrl])).status, 400);
  const changed = structuredClone(event);
  changed.playback.title = "different payload";
  const conflictingIngest = await ingest([changed]);
  assert.equal(conflictingIngest.status, 409);

  const guilds = await fetch(`${base}/api/guilds`, { headers: { Cookie: cookie } });
  assert.equal(guilds.status, 200);
  assert.ok((await guilds.json()).guilds.some((guild) => guild.id === guildId));
  const roomResponse = await fetch(`${base}/api/guilds/${guildId}`, { headers: { Cookie: cookie } });
  assert.equal(roomResponse.status, 200);
  const room = await roomResponse.json();
  assert.equal(typeof room.process_epoch, "string");
  const loopResponse = await fetch(`${base}/api/guilds/${guildId}/playback/loop`, {
    method: "POST",
    headers: { Cookie: cookie, Origin: "http://127.0.0.1:4321", "Content-Type": "application/json", "X-CSRF-Token": loginData.csrf_token },
    body: JSON.stringify({ command_id: randomUUID(), process_epoch: room.process_epoch, revision: room.revision }),
  });
  assert.equal(loopResponse.status, 409);
  assert.equal((await loopResponse.json()).error, "voice_channel_required");
  const history = await fetch(`${base}/api/guilds/${guildId}/history?limit=1`, { headers: { Cookie: cookie } });
  assert.equal(history.status, 200);
  const historyData = await history.json();
  assert.ok(historyData.items.some((item) => item.playback_id === playbackId));
  assert.equal(historyData.items.find((item) => item.playback_id === playbackId).loop_count, 1);
  assert.equal(historyData.items.find((item) => item.playback_id === playbackId).loop_count_quality, "measured");
  assert.equal(historyData.items.find((item) => item.playback_id === playbackId).request_url, "https://open.spotify.com/track/test-track-1");
  assert.equal(historyData.items.find((item) => item.playback_id === playbackId).source_url, "https://www.youtube.com/watch?v=test-video-1");

  const year = new Date().getUTCFullYear();
  const recap = {
    schema_version: 1,
    algorithm_version: "integration-test-v1",
    guild_id: guildId,
    user_id: userId,
    year,
    generated_at_ms: now,
    period_start_ms: Date.UTC(year, 0, 1),
    period_end_ms: now,
    data_available_from_ms: now - 10_000,
    is_final: false,
    summary: { requests: { request_count: 1 }, listening: { available: true, total_listened_ms: 8000 } },
  };
  const saveRecap = await fetch(`${base}/internal/recaps/guild`, {
    method: "POST", headers: internalHeaders, body: JSON.stringify(recap),
  });
  assert.equal(saveRecap.status, 201);
  const serverRecap = await fetch(`${base}/api/guilds/${guildId}/recaps/${year}`, { headers: { Cookie: cookie } });
  assert.equal(serverRecap.status, 200);
  assert.equal((await serverRecap.json()).recap.summary.requests.request_count, 1);

  const userRecapPayload = { ...recap, user_id: undefined, summary: { listening: { available: false, total_listened_ms: null } } };
  const saveUserRecap = await fetch(`${base}/internal/recaps/user`, {
    method: "POST", headers: internalHeaders, body: JSON.stringify({ ...userRecapPayload, user_id: userId }),
  });
  assert.equal(saveUserRecap.status, 201);
  const ownRecap = await fetch(`${base}/api/guilds/${guildId}/recaps/${year}/me`, { headers: { Cookie: cookie } });
  assert.equal(ownRecap.status, 200);
  assert.equal((await ownRecap.json()).recap.summary.listening.available, false);

  const initial = await fetch(`${base}/api/guilds/${guildId}`, { headers: { Cookie: cookie } });
  assert.equal(initial.status, 200);
  assert.equal((await initial.json()).state, "offline");

  const bot = new WebSocket(`${base.replace(/^http/u, "ws")}/internal/bot/ws?guild_id=${guildId}`, {
    headers: { Authorization: `Bearer ${botToken}` },
  });
  const botHello = waitForMessage(bot, (message) => message.type === "hello");
  await new Promise((resolve, reject) => {
    bot.once("open", resolve);
    bot.once("error", reject);
  });
  await botHello;
  const snapshot = {
    schema_version: 1,
    guild_id: guildId,
    process_epoch: `test-${randomUUID()}`,
    revision: 7,
    updated_at_ms: Date.now(),
    connected: true,
    state: "playing",
    current: {
      playback_id: "test-playback",
      title: "Room snapshot track",
      artist: "Room artist",
      artwork_url: "https://example.com/room.jpg",
      source: "youtube",
      duration_ms: 120_000,
      position_ms: 5000,
      position_quality: "runtime_position",
      playback_rate: 1,
    },
    queue: [],
    queue_count: 0,
    loop_enabled: false,
    shuffle_enabled: false,
    automix_enabled: false,
  };
  bot.send(JSON.stringify({ type: "snapshot", snapshot }));
  const browser = new WebSocket(`${base.replace(/^http/u, "ws")}/api/guilds/${guildId}/ws`, {
    headers: { Cookie: cookie, Origin: origin },
  });
  const browserSnapshot = waitForMessage(browser, (message) => message.type === "snapshot");
  await new Promise((resolve, reject) => {
    browser.once("open", resolve);
    browser.once("error", reject);
  });
  assert.equal((await browserSnapshot).snapshot.current.title, "Room snapshot track");

  const current = await fetch(`${base}/api/guilds/${guildId}/playback`, { headers: { Cookie: cookie } });
  assert.equal(current.status, 200);
  assert.equal((await current.json()).playback.playback_id, "test-playback");

  const commandId = randomUUID();
  const command = fetch(`${base}/api/guilds/${guildId}/playback/skip`, {
    method: "POST",
    headers: { Cookie: cookie, Origin: origin, "X-CSRF-Token": loginData.csrf_token, "Content-Type": "application/json" },
    body: JSON.stringify({ command_id: commandId, process_epoch: snapshot.process_epoch, revision: snapshot.revision }),
  });
  const forwarded = await waitForMessage(bot, (message) => message.type === "command");
  assert.equal(forwarded.command.command_id, commandId);
  bot.send(JSON.stringify({ type: "command_result", command_id: commandId, ok: true, result: { skipped: true } }));
  const commandResponse = await command;
  assert.equal(commandResponse.status, 200);
  assert.equal((await commandResponse.json()).result.skipped, true);

  const replayed = await fetch(`${base}/api/guilds/${guildId}/playback/skip`, {
    method: "POST",
    headers: { Cookie: cookie, Origin: origin, "X-CSRF-Token": loginData.csrf_token, "Content-Type": "application/json" },
    body: JSON.stringify({ command_id: commandId, process_epoch: snapshot.process_epoch, revision: snapshot.revision }),
  });
  assert.equal(replayed.status, 200);
  await new Promise((resolve) => setTimeout(resolve, 100));
  assert.equal(bot.listenerCount("message"), 0);

  bot.terminate();
  browser.terminate();
});
