import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { randomBytes, randomUUID } from "node:crypto";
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

function readLocalHistoryToken(text) {
  const value = text.split(/\r?\n/u).find((line) => line.startsWith("SESSION_HISTORY_TOKEN="));
  return value?.slice("SESSION_HISTORY_TOKEN=".length) ?? "";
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
  const historyToken = readLocalHistoryToken(localVars);
  assert.ok(botToken.length >= 32, "local internal token must be configured");
  assert.ok(historyToken.length >= 32, "local session history token must be configured");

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

  const historyId = randomBytes(16).toString("base64url");
  assert.equal(historyId.length, 22);
  const historyHeaders = { Authorization: `Bearer ${historyToken}`, "Content-Type": "application/json" };
  const historyCreatedAt = Date.UTC(2026, 0, 1, 14);
  const historyPayload = (revision, title) => ({
    schema_version: 1,
    revision,
    created_at_ms: historyCreatedAt,
    updated_at_ms: historyCreatedAt + 125_000,
    total_played_ms: 125_000,
    play_count: 2,
    dropped_count: 2,
    entries: [{
      title, artist: "Artist & band", provider_id: "youtube",
      page_url: "https://www.youtube.com/watch?v=abcdefghijk", artwork_url: "https://i.ytimg.com/vi/abcdefghijk/hqdefault.jpg",
      duration_ms: 213_000, started_at_ms: historyCreatedAt + 10 * 60_000, play_count: 2, played_ms: 125_000,
    }, {
      title: "Long track", artist: null, provider_id: "youtube", page_url: "https://youtube.com:8443/watch?v=abcdefghijk",
      artwork_url: "https://cdn.discordapp.com/attachments/1/2/cover.jpg?token=private", duration_ms: 3_725_000, started_at_ms: historyCreatedAt + 2 * 60 * 60_000, play_count: 1, played_ms: 20_000,
    }],
  });
  const historyPath = `${base}/internal/session-history/${historyId}`;
  assert.equal((await fetch(historyPath, { method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify(historyPayload(1, "unauthorized")) })).status, 401);
  assert.equal((await fetch(`${base}/s/${historyId}`)).status, 404);
  assert.equal((await fetch(historyPath, { method: "PUT", headers: historyHeaders, body: JSON.stringify(historyPayload(2, "<script>alert(\"x\")</script> & song")) })).status, 200);
  assert.equal((await fetch(historyPath, { method: "PUT", headers: historyHeaders, body: JSON.stringify(historyPayload(1, "older revision")) })).status, 200);
  const publicHistory = await fetch(`${base}/s/${historyId}`);
  assert.equal(publicHistory.status, 200);
  const publicHtml = await publicHistory.text();
  assert.match(publicHtml, /&lt;script&gt;alert\(&quot;x&quot;\)&lt;\/script&gt; &amp; song/u);
  assert.match(publicHtml, /title="&lt;script&gt;alert\(&quot;x&quot;\)&lt;\/script&gt; &amp; song"/u);
  assert.doesNotMatch(publicHtml, /<script>alert/u);
  assert.doesNotMatch(publicHtml, /older revision/u);
  assert.match(publicHtml, /wotoha-icon\.webp/u);
  assert.match(publicHtml, /Artist &amp; band/u);
  assert.match(publicHtml, /title="Artist &amp; band"/u);
  assert.match(publicHtml, /古い曲 2 件/u);
  assert.match(publicHtml, /https:\/\/www\.youtube\.com\/watch\?v=abcdefghijk/u);
  assert.match(publicHtml, /3:33/u);
  assert.match(publicHtml, /1:02:05/u);
  assert.doesNotMatch(publicHtml, /track-start-time|23:10|2026年1月2日 01:00/u);
  assert.match(publicHtml, /<meta property="og:title" content="音葉のセッション履歴">/u);
  assert.match(publicHtml, /prefers-reduced-motion: reduce\).*animation: none/su);
  assert.match(publicHtml, /<header class="page-header"><a class="brand" href="\/">/u);
  assert.match(publicHtml, /<section class="page-intro"><h1>セッション履歴<\/h1><p class="page-summary-line"><time class="session-date" datetime="\d{4}-\d{2}-\d{2}T[^"]+\+09:00">2026年1月1日<\/time> <span class="summary">2曲を2分再生しました<\/span><\/p><\/section>/u);
  assert.match(publicHtml, /<ol class="track-list">/u);
  assert.match(publicHtml, /<span class="track-number">1<\/span>/u);
  assert.match(publicHtml, /<span class="track-art-placeholder" aria-hidden="true"><svg viewBox="0 0 24 24"/u);
  assert.match(publicHtml, /class="track-image youtube-art"/u);
  assert.match(publicHtml, /data-marble-source="https:\/\/i\.ytimg\.com\/vi\/abcdefghijk\/mqdefault\.jpg"/u);
  assert.match(publicHtml, /src="https:\/\/i\.ytimg\.com\/vi\/abcdefghijk\/hqdefault\.jpg"/u);
  assert.match(publicHtml, /loading="lazy"/u);
  assert.match(publicHtml, /querySelectorAll\("img\.track-image"\).*naturalWidth === 0.*image\.hidden = true/su);
  assert.doesNotMatch(publicHtml, /時刻は日本時間です。|このページは、リンクを知っている人なら誰でも見られます。/u);
  assert.doesNotMatch(publicHtml, / style="/u);
  assert.doesNotMatch(publicHtml, /cdn\.discordapp\.com/u);
  assert.doesNotMatch(publicHtml, /youtube\.com:8443/u);
  assert.doesNotMatch(publicHtml, / · /u);
  const shortHistoryId = randomBytes(16).toString("base64url");
  const shortPayload = {
    ...historyPayload(1, "Short session"),
    total_played_ms: 30_000,
    play_count: 1,
    entries: [{
      title: "Short track", artist: null, provider_id: "youtube", page_url: null, artwork_url: null,
      duration_ms: null, started_at_ms: Date.now(), play_count: 1, played_ms: 30_000,
    }],
  };
  assert.equal((await fetch(`${base}/internal/session-history/${shortHistoryId}`, {
    method: "PUT", headers: historyHeaders, body: JSON.stringify(shortPayload),
  })).status, 200);
  const shortHtml = await (await fetch(`${base}/s/${shortHistoryId}`)).text();
  assert.match(shortHtml, /1曲を再生しました/u);
  assert.doesNotMatch(shortHtml, /0分/u);
  assert.doesNotMatch(shortHtml, /長さ不明/u);
  assert.match(shortHtml, /class="track-meta track-meta--empty"/u);
  const largeHistoryId = randomBytes(16).toString("base64url");
  const largePayload = {
    ...shortPayload,
    play_count: 100,
    entries: Array.from({ length: 100 }, (_, index) => ({
      ...shortPayload.entries[0],
      title: "Track " + (index + 1),
      started_at_ms: Date.now() + index,
    })),
  };
  assert.equal((await fetch(base + "/internal/session-history/" + largeHistoryId, {
    method: "PUT", headers: historyHeaders, body: JSON.stringify(largePayload),
  })).status, 200);
  const largeHtml = await (await fetch(base + "/s/" + largeHistoryId)).text();
  assert.match(largeHtml, /<ol class="track-list track-list--many">/u);
  assert.equal(publicHistory.headers.get("referrer-policy"), "no-referrer");
  const publicCsp = publicHistory.headers.get("content-security-policy") ?? "";
  assert.match(publicCsp, /frame-ancestors 'none'/u);
  assert.match(publicCsp, /style-src 'nonce-[^']+'; script-src 'nonce-[^']+'/u);
  assert.match(publicCsp, /img-src 'self' https:/u);
  assert.doesNotMatch(publicCsp, /unsafe-inline/u);
  assert.equal(publicHistory.headers.get("x-robots-tag"), "noindex");
  assert.equal(publicHistory.headers.get("x-content-type-options"), "nosniff");
  assert.equal(publicHistory.headers.get("cache-control"), "private, no-store");
  const headHistory = await fetch(`${base}/s/${historyId}`, { method: "HEAD" });
  assert.equal(headHistory.status, 200);
  assert.equal(await headHistory.text(), "");
  const badHistory = await fetch(`${base}/s/not-an-id`);
  assert.equal(badHistory.status, 404);
  const badHistoryHtml = await badHistory.text();
  assert.match(badHistoryHtml, /<!doctype html>/iu);
  assert.match(badHistoryHtml, /このセッション履歴は見つかりません/u);
  assert.match(badHistoryHtml, /<header class="page-header"><a class="brand" href="\/">/u);
  assert.match(badHistoryHtml, /<h1>セッション履歴<\/h1>/u);
  assert.doesNotMatch(badHistoryHtml, /<time\b/u);
  const publicStyles = publicHtml.match(/<style nonce="[^"]+">([\s\S]*?)<\/style>/u)?.[1];
  const notFoundStyles = badHistoryHtml.match(/<style nonce="[^"]+">([\s\S]*?)<\/style>/u)?.[1];
  assert.equal(notFoundStyles, publicStyles);
  assert.doesNotMatch(badHistory.headers.get("content-security-policy") ?? "", /script-src/u);

  assert.equal(badHistory.headers.get("content-type"), "text/html; charset=utf-8");
  const badHistoryHead = await fetch(`${base}/s/not-an-id`, { method: "HEAD" });
  assert.equal(badHistoryHead.status, 404);
  assert.equal(await badHistoryHead.text(), "");
  const oversizedHistory = await fetch(historyPath, {
    method: "PUT", headers: historyHeaders, body: `"${"x".repeat(1024 * 1024)}"`,
  });
  assert.equal(oversizedHistory.status, 413);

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
  assert.equal(loopResponse.status, 503);
  assert.equal((await loopResponse.json()).error, "bot_offline");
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

test("parked Worker leaves the intro and public history available", {
  skip: !process.env.WOTOHA_TEST_PARKED_BASE_URL,
}, async () => {
  const parked = process.env.WOTOHA_TEST_PARKED_BASE_URL;
  assert.equal((await fetch(`${parked}/`)).status, 200);
  assert.equal((await fetch(`${parked}/api/auth/discord`, { redirect: "manual" })).status, 404);
  for (const path of ["/intro", "/intro/"]) {
    for (const method of ["GET", "HEAD"]) {
      const redirect = await fetch(`${parked}${path}`, { method, redirect: "manual" });
      assert.equal(redirect.status, 301, `${method} ${path} should redirect to the canonical landing page`);
      assert.equal(redirect.headers.get("location"), "/");
    }
  }
  for (const path of ["/login", "/login/", "/servers", "/history", "/likes", "/replay", "/discover", "/activity"]) {
    const redirect = await fetch(`${parked}${path}`, { redirect: "manual" });
    assert.equal(redirect.status, 302, `${path} should redirect while the app is parked`);
    assert.equal(redirect.headers.get("location"), "/");
  }
  const missing = await fetch(`${parked}/s/AAAAAAAAAAAAAAAAAAAAAA`);
  assert.equal(missing.status, 404);
  assert.match(await missing.text(), /このセッション履歴は見つかりません/u);
  const upload = await fetch(`${parked}/internal/session-history/AAAAAAAAAAAAAAAAAAAAAA`, {
    method: "PUT", headers: { "Content-Type": "application/json" }, body: "{}",
  });
  assert.equal(upload.status, 401);
});

test("public pages have one address, cacheable files and a real 404 page", {
  skip: !process.env.WOTOHA_TEST_PARKED_BASE_URL,
}, async () => {
  const parked = process.env.WOTOHA_TEST_PARKED_BASE_URL;
  const sitemap = await fetch(`${parked}/sitemap.xml`);
  assert.equal(sitemap.status, 200);
  const locations = [...(await sitemap.text()).matchAll(/<loc>https:\/\/wotoha\.ncamoq\.com([^<]+)<\/loc>/gu)].map((match) => match[1]);
  assert.ok(locations.includes("/"));
  for (const path of locations) {
    const page = await fetch(`${parked}${path}`, { redirect: "manual" });
    assert.equal(page.status, 200, `${path} should answer without a redirect`);
    assert.match(await page.text(), new RegExp(`<link rel="canonical" href="https://wotoha\\.ncamoq\\.com${path}"`, "u"));
  }
  for (const path of ["/guide", "/faq"]) {
    const redirect = await fetch(`${parked}${path}`, { redirect: "manual" });
    assert.equal(redirect.status, 301, `${path} should redirect permanently`);
    assert.equal(redirect.headers.get("location"), `${path}/`);
  }
  for (const path of ["/no-such-page", "/guide/no-such-page"]) {
    const missing = await fetch(`${parked}${path}`, { redirect: "manual" });
    assert.equal(missing.status, 404);
    assert.match(await missing.text(), /<meta name="robots" content="noindex"/u);
  }
  const home = await (await fetch(`${parked}/`)).text();
  const font = home.match(/\/_astro\/[^"' )]+\.woff2/u)?.[0];
  assert.ok(font);
  assert.equal((await fetch(`${parked}${font}`)).headers.get("cache-control"), "public, max-age=31536000, immutable");
});
