import { For, Show, createEffect, createMemo, createSignal, onCleanup, onMount } from "solid-js";
import { Portal } from "solid-js/web";
import { ArrowUpRight, LoaderCircle, Music2, Play, Radio, Repeat, Shuffle, SkipForward } from "lucide-solid";
import type { MusicTrack } from "../lib/music";
import {
  ApiError,
  createActivityAuthSession,
  enqueueActivityTrack,
  discordGuildIconUrl,
  discordLoginUrl,
  enqueueTrack,
  getActivityClientId,
  getActivityRoomProfiles,
  getActivityRoomSnapshot,
  getCurrentUser,
  getGuilds,
  getRoomProfiles,
  getRoomSnapshot,
  skipTrack,
  skipActivityTrack,
  subscribeToRoom,
  toggleActivityLoop,
  toggleActivityShuffle,
  toggleLoop,
  toggleShuffle,
  toQueueEntries,
  toRoomTrack,
  type DiscordGuild,
  type MusicRoomSnapshot,
  type RoomUserProfile,
} from "../lib/music-service";

function errorText(error: unknown): string {
  if (!(error instanceof ApiError)) return "音葉に接続できませんでした。通信状態を確認してください。";
  switch (error.code) {
    case "voice_channel_required": return "曲を追加するには、まずボイスチャンネルに参加してください。";
    case "bot_offline": return "音葉に接続できません。";
    case "bot_in_another_voice": return "音葉は別のボイスチャンネルで再生中です。";
    case "voice_join_failed": return "音葉がボイスチャンネルに参加できませんでした。";
    case "stale_revision": return "セッションの状態が更新されました。もう一度お試しください。";
    case "command_uncertain": return "追加結果を確認できませんでした。キューを確認してください。";
    case "room_state_unavailable": return "このサーバーのセッションを取得できません。";
    case "activity_session_expired": return "Activityの接続期限が切れました。Activityを開き直してください。";
    case "activity_auth_not_configured": return "ActivityのDiscord認証設定がまだ完了していません。";
    case "activity_session_invalid": return "Activityの認証を確認できません。Activityを開き直してください。";
    case "activity_authorization_denied": return "Discordの許可が必要です。許可してからActivityを開き直してください。";
    case "activity_instance_forbidden": return "起動したDiscordサーバーを確認できませんでした。Activityを開き直してください。";
    case "activity_authorization_failed":
    case "activity_identity_unavailable":
    case "activity_identity_invalid": return "Discordの認証を確認できませんでした。Activityを開き直してください。";
    default: return error.status === 401 ? "Discordにログインしてください。" : "リクエストを完了できませんでした。";
  }
}

function safeGuildId(value: string | null): string | null {
  return value && /^\d{1,20}$/u.test(value) ? value : null;
}

function activityUrl(guildId: string): string {
  const url = new URL("/activity/", window.location.origin);
  url.searchParams.set("guild_id", guildId);
  return `${url.pathname}${url.search}`;
}

function formatDuration(durationMs: number | null | undefined): string {
  if (durationMs == null || !Number.isFinite(durationMs)) return "—";
  const totalSeconds = Math.floor(durationMs / 1000);
  return `${Math.floor(totalSeconds / 60)}:${String(totalSeconds % 60).padStart(2, "0")}`;
}

function formatPlaybackTime(durationMs: number | null): string {
  if (durationMs === null || !Number.isFinite(durationMs)) return "—:——";
  const totalSeconds = Math.floor(Math.max(0, durationMs) / 1000);
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor(totalSeconds / 60) % 60;
  const seconds = totalSeconds % 60;
  return hours > 0
    ? `${hours}:${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`
    : `${minutes}:${String(seconds).padStart(2, "0")}`;
}

function initials(name: string): string {
  return name.trim().slice(0, 1) || "?";
}

function activityArtworkUrl(source: string): string {
  const url = new URL("/api/artwork", window.location.origin);
  url.searchParams.set("url", source);
  return url.href;
}

function defaultDiscordAvatarUrl(userId: string): string {
  let index = 0;
  try { index = Number((BigInt(userId) >> 22n) % 6n); } catch { /* Use Discord's first default avatar. */ }
  return `https://cdn.discordapp.com/embed/avatars/${index}.png`;
}

type ArtworkPalette = readonly [string, string, string];
const DEFAULT_ARTWORK_PALETTE: ArtworkPalette = ["#36506b", "#53596a", "#755d64"];

function rgbToHex(red: number, green: number, blue: number): string {
  return `#${[red, green, blue].map((value) => Math.round(value).toString(16).padStart(2, "0")).join("")}`;
}

function sampledColor(data: Uint8ClampedArray, width: number, height: number, xRatio: number, yRatio: number, fallback: string): string {
  const centerX = Math.round(width * xRatio);
  const centerY = Math.round(height * yRatio);
  let red = 0;
  let green = 0;
  let blue = 0;
  let count = 0;
  for (let y = Math.max(0, centerY - 3); y <= Math.min(height - 1, centerY + 3); y += 1) {
    for (let x = Math.max(0, centerX - 3); x <= Math.min(width - 1, centerX + 3); x += 1) {
      const offset = (y * width + x) * 4;
      red += data[offset] ?? 0;
      green += data[offset + 1] ?? 0;
      blue += data[offset + 2] ?? 0;
      count += 1;
    }
  }
  if (!count) return fallback;

  let r = red / count / 255;
  let g = green / count / 255;
  let b = blue / count / 255;
  const max = Math.max(r, g, b);
  const min = Math.min(r, g, b);
  const delta = max - min;
  let hue = 0;
  if (delta > 0) {
    if (max === r) hue = 60 * (((g - b) / delta) % 6);
    else if (max === g) hue = 60 * ((b - r) / delta + 2);
    else hue = 60 * ((r - g) / delta + 4);
  }
  if (hue < 0) hue += 360;
  const originalLightness = (max + min) / 2;
  const originalSaturation = delta === 0 ? 0 : delta / (1 - Math.abs(2 * originalLightness - 1));
  const saturation = Math.min(.84, originalSaturation * 1.1);
  const lightness = Math.min(.68, Math.max(.1, .42 + (originalLightness - .42) * 1.08));
  const chroma = (1 - Math.abs(2 * lightness - 1)) * saturation;
  const secondary = chroma * (1 - Math.abs((hue / 60) % 2 - 1));
  const offset = lightness - chroma / 2;
  if (hue < 60) [r, g, b] = [chroma, secondary, 0];
  else if (hue < 120) [r, g, b] = [secondary, chroma, 0];
  else if (hue < 180) [r, g, b] = [0, chroma, secondary];
  else if (hue < 240) [r, g, b] = [0, secondary, chroma];
  else if (hue < 300) [r, g, b] = [secondary, 0, chroma];
  else [r, g, b] = [chroma, 0, secondary];
  r += offset;
  g += offset;
  b += offset;

  const toLinear = (channel: number) => channel <= .04045 ? channel / 12.92 : ((channel + .055) / 1.055) ** 2.4;
  const luminance = .2126 * toLinear(r) + .7152 * toLinear(g) + .0722 * toLinear(b);
  const luminanceScale = luminance > .16 ? .16 / luminance : 1;
  const toSrgb = (channel: number) => {
    const scaled = toLinear(channel) * luminanceScale;
    return (scaled <= .0031308 ? scaled * 12.92 : 1.055 * scaled ** (1 / 2.4) - .055) * 255;
  };
  return rgbToHex(toSrgb(r), toSrgb(g), toSrgb(b));
}

async function extractArtworkPalette(source: string): Promise<ArtworkPalette> {
  const image = new Image();
  image.crossOrigin = "anonymous";
  image.src = source;
  await image.decode();

  const canvas = document.createElement("canvas");
  canvas.width = 48;
  canvas.height = 48;
  const context = canvas.getContext("2d", { willReadFrequently: true });
  if (!context) return DEFAULT_ARTWORK_PALETTE;
  context.drawImage(image, 0, 0, canvas.width, canvas.height);
  const pixels = context.getImageData(0, 0, canvas.width, canvas.height).data;
  return [
    sampledColor(pixels, canvas.width, canvas.height, .2, .25, DEFAULT_ARTWORK_PALETTE[0]),
    sampledColor(pixels, canvas.width, canvas.height, .78, .28, DEFAULT_ARTWORK_PALETTE[1]),
    sampledColor(pixels, canvas.width, canvas.height, .52, .78, DEFAULT_ARTWORK_PALETTE[2]),
  ];
}

function artworkCandidates(source?: string): string[] {
  if (!source) return [];
  try {
    const url = new URL(source);
    const candidates: string[] = [];

    if ((url.hostname === "i.ytimg.com" || url.hostname === "img.youtube.com") && /\/(?:vi|vi_webp)\/[^/]+\/[^/]+$/u.test(url.pathname)) {
      const basePath = url.pathname.replace(/\/[^/]+$/u, "");
      const usesWebp = /\/vi_webp\//u.test(url.pathname) || /\.webp$/iu.test(url.pathname);
      const extension = usesWebp ? "webp" : "jpg";
      // Keep yt-dlp's known-good thumbnail first. maxresdefault can return a
      // successful HTTP response containing YouTube's generic gray fallback.
      candidates.push(source);
      candidates.push(`${url.origin}${basePath}/maxresdefault.${extension}`);
      candidates.push(`${url.origin}${basePath}/sddefault.${extension}`);
    }

    if (url.hostname.endsWith("sndcdn.com")) {
      const upgradedPath = url.pathname
        .replace(/-large(?=\.[a-z\d]+$)/iu, "-t500x500")
        .replace(/\/large(?=\.[a-z\d]+$)/iu, "/t500x500");
      if (upgradedPath !== url.pathname) {
        url.pathname = upgradedPath;
        candidates.push(url.href);
      }
    }

    if (url.hostname === "pbs.twimg.com") {
      url.searchParams.set("name", "orig");
      candidates.push(url.href);
    }

    candidates.push(source);
    return [...new Set(candidates)];
  } catch {
    return [source];
  }
}

function Artwork(props: { url?: string; title: string; compact?: boolean; onPaletteChange?: (palette: ArtworkPalette) => void }) {
  const [failed, setFailed] = createSignal(false);
  const [sourceIndex, setSourceIndex] = createSignal(0);
  const candidates = createMemo(() => artworkCandidates(props.url));
  let previousUrl: string | undefined;

  createEffect(() => {
    const url = props.url;
    if (url !== previousUrl) {
      previousUrl = url;
      setSourceIndex(0);
      setFailed(false);
    }
    const candidate = candidates()[sourceIndex()];
    const onPaletteChange = props.onPaletteChange;
    if (!onPaletteChange) return;
    if (!candidate) {
      onPaletteChange(DEFAULT_ARTWORK_PALETTE);
      return;
    }

    let cancelled = false;
    void extractArtworkPalette(activityArtworkUrl(candidate))
      .then((palette) => { if (!cancelled) onPaletteChange(palette); })
      .catch(() => { if (!cancelled) onPaletteChange(DEFAULT_ARTWORK_PALETTE); });
    onCleanup(() => { cancelled = true; });
  });

  return (
    <div class={`activity-artwork ${props.compact ? "activity-artwork--compact" : ""}`}>
      <Show when={props.url && !failed()} fallback={<span class="activity-artwork-placeholder" aria-label="アートワークなし"><Music2 size={props.compact ? 19 : 30} /></span>}>
        <img
          src={activityArtworkUrl(candidates()[sourceIndex()]!)}
          alt={`${props.title}のアートワーク`}
          loading="lazy"
          decoding="async"
          onError={() => {
            if (sourceIndex() + 1 < candidates().length) setSourceIndex(sourceIndex() + 1);
            else setFailed(true);
          }}
        />
      </Show>
    </div>
  );
}

function Avatar(props: { userId?: string; url?: string; name: string; size?: "small" | "large" }) {
  const [primaryFailed, setPrimaryFailed] = createSignal(false);
  const [fallbackFailed, setFallbackFailed] = createSignal(false);
  const fallbackUrl = () => props.userId ? defaultDiscordAvatarUrl(props.userId) : undefined;
  const source = () => {
    if (props.url && !primaryFailed()) return props.url;
    const fallback = fallbackUrl();
    return fallback && !fallbackFailed() ? fallback : undefined;
  };
  return (
    <span class={`activity-avatar ${props.size === "large" ? "activity-avatar--large" : ""}`} title={props.name}>
      <Show when={source()} fallback={initials(props.name)}>
        {(url) => <img src={url()} alt="" loading="lazy" onError={() => {
          if (props.url && url() === props.url) setPrimaryFailed(true);
          else setFallbackFailed(true);
        }} />}
      </Show>
    </span>
  );
}

export default function ActivityRoom() {
  const [csrfToken, setCsrfToken] = createSignal("");
  const [activityToken, setActivityToken] = createSignal("");
  const [guilds, setGuilds] = createSignal<DiscordGuild[]>([]);
  const [guildId, setGuildId] = createSignal("");
  const [snapshot, setSnapshot] = createSignal<MusicRoomSnapshot | null>(null);
  const [profiles, setProfiles] = createSignal<RoomUserProfile[]>([]);
  const [loading, setLoading] = createSignal(true);
  const [url, setUrl] = createSignal("");
  const [submitting, setSubmitting] = createSignal(false);
  const [pendingControl, setPendingControl] = createSignal<"skip" | "loop" | "shuffle" | null>(null);
  const [error, setError] = createSignal("");
  const [notice, setNotice] = createSignal("");
  const [loginRequired, setLoginRequired] = createSignal(false);
  const [marblePalette, setMarblePalette] = createSignal<ArtworkPalette>(DEFAULT_ARTWORK_PALETTE);
  const [playbackClock, setPlaybackClock] = createSignal(Date.now());
  const canControl = createMemo(() => Boolean(csrfToken() || activityToken()));

  const selectedGuild = createMemo(() => guilds().find((guild) => guild.id === guildId()) ?? null);
  const currentTrack = createMemo(() => {
    const room = snapshot();
    return room?.connected && room.state === "playing" ? toRoomTrack(room) : null;
  });
  const playbackProgress = createMemo(() => {
    const room = snapshot();
    const current = room?.current;
    const durationMs = current?.duration_ms ?? null;
    const positionMs = current?.position_ms ?? null;
    if (!room || !current || durationMs === null || durationMs <= 0 || positionMs === null) {
      return { positionMs: null, durationMs, percent: 0 };
    }
    const elapsedSinceSnapshot = room.state === "playing"
      ? Math.max(0, playbackClock() - room.updated_at_ms) * current.playback_rate
      : 0;
    const position = Math.min(durationMs, Math.max(0, positionMs + elapsedSinceSnapshot));
    return { positionMs: position, durationMs, percent: position / durationMs * 100 };
  });
  const marbleStyle = createMemo(() => {
    const [first, second, third] = marblePalette();
    return `--marble-a:${first};--marble-b:${second};--marble-c:${third};`;
  });
  const queue = createMemo(() => snapshot() ? toQueueEntries(snapshot()!) : []);
  const profileById = createMemo(() => new Map(profiles().map((profile) => [profile.user_id, profile])));
  const voiceMembers = createMemo(() => snapshot()?.voice_members ?? []);
  const visibleMembers = createMemo(() => voiceMembers().slice(0, 8));

  let stopRoom: (() => void) | undefined;
  let subscribedGuildId = "";
  let loadGeneration = 0;
  let profileGeneration = 0;
  let profileQueryKey = "";

  createEffect(() => {
    if (!notice() && !error()) return;
    const timer = window.setTimeout(() => {
      setNotice("");
      setError("");
    }, 4_500);
    onCleanup(() => window.clearTimeout(timer));
  });

  function applySnapshot(next: MusicRoomSnapshot) {
    setSnapshot(next);
  }

  function roomSnapshot(guild: string) {
    const token = activityToken();
    return token ? getActivityRoomSnapshot(guild, token) : getRoomSnapshot(guild);
  }

  function roomProfiles(guild: string, userIds: string[]) {
    const token = activityToken();
    return token ? getActivityRoomProfiles(guild, userIds, token) : getRoomProfiles(guild, userIds);
  }

  function queueTrack(guild: string, room: MusicRoomSnapshot, track: MusicTrack) {
    const token = activityToken();
    return token
      ? enqueueActivityTrack(guild, token, room, track)
      : enqueueTrack(guild, csrfToken(), room, track);
  }

  function watchRoom(nextGuildId: string, initial: MusicRoomSnapshot) {
    stopRoom?.();
    setGuildId(nextGuildId);
    setSnapshot(initial);
    setProfiles([]);
    subscribedGuildId = nextGuildId;
    const token = activityToken();
    if (token) {
      let stopped = false;
      let timer: number | undefined;
      const poll = async () => {
        try {
          const latest = await getActivityRoomSnapshot(nextGuildId, token);
          if (!stopped) applySnapshot(latest);
        } catch {
          // Keep the last room state visible through short Worker/network interruptions.
        } finally {
          if (!stopped) timer = window.setTimeout(() => void poll(), 2_500);
        }
      };
      timer = window.setTimeout(() => void poll(), 1_500);
      stopRoom = () => {
        stopped = true;
        if (timer !== undefined) window.clearTimeout(timer);
      };
    } else {
      stopRoom = subscribeToRoom(nextGuildId, applySnapshot, () => undefined);
    }
  }

  async function loadGuild(nextGuildId: string) {
    const generation = ++loadGeneration;
    stopRoom?.();
    stopRoom = undefined;
    subscribedGuildId = "";
    setGuildId(nextGuildId);
    setSnapshot(null);
    setProfiles([]);
    setError("");
    setLoading(true);
    try {
      const initial = await roomSnapshot(nextGuildId);
      if (generation !== loadGeneration) return;
      watchRoom(nextGuildId, initial);
    } catch (reason) {
      if (generation === loadGeneration) setError(errorText(reason));
    } finally {
      if (generation === loadGeneration) setLoading(false);
    }
  }

  async function loadInitialRoom(availableGuilds: DiscordGuild[]) {
    const requestedGuild = safeGuildId(new URLSearchParams(window.location.search).get("guild_id"));
    if (requestedGuild) {
      if (!availableGuilds.some((guild) => guild.id === requestedGuild)) {
        setError("このサーバーのセッションを開く権限がありません。");
        setLoading(false);
        return;
      }
      await loadGuild(requestedGuild);
      return;
    }

    const candidates = await Promise.all(availableGuilds.map(async (guild) => {
      try { return { guild, snapshot: await roomSnapshot(guild.id) }; }
      catch { return { guild, snapshot: null }; }
    }));
    // `connected` also reflects the Bot-to-Worker socket. A non-offline room
    // state is the signal that the Bot is actually attached to voice.
    const activeRooms = candidates.filter(({ snapshot: room }) => room?.connected && room.state !== "offline");
    const selected = activeRooms.find(({ snapshot: room }) => room?.state === "playing") ?? activeRooms[0];
    if (!selected) {
      setGuildId("");
      setSnapshot(null);
      setLoading(false);
      return;
    }
    watchRoom(selected.guild.id, selected.snapshot!);
    window.history.replaceState({ wotohaActivityGuild: selected.guild.id }, "", activityUrl(selected.guild.id));
    setLoading(false);
  }

  async function submitUrl(event: SubmitEvent) {
    event.preventDefault();
    setError("");
    setNotice("");
    const raw = url().trim();
    if (!raw || submitting()) return;
    if (raw.length > 2048) {
      setError("URLは2048文字以内で入力してください。");
      return;
    }

    let parsed: URL;
    try {
      parsed = new URL(raw);
      if (parsed.protocol !== "https:" && parsed.protocol !== "http:") throw new Error("unsupported protocol");
    } catch {
      setError("http:// または https:// から始まるURLを入力してください。");
      return;
    }

    setSubmitting(true);
    try {
      const track: MusicTrack = {
        id: raw,
        title: parsed.hostname,
        artist: "URLから追加",
        album: "セッション",
        duration: "—",
        art: "blue-hour",
        sourceUrl: raw,
      };
      const candidates = guilds().slice().sort((left, right) => {
        if (left.id === guildId()) return -1;
        if (right.id === guildId()) return 1;
        return 0;
      });
      let lastRoomError: unknown;
      let queuedGuild: DiscordGuild | undefined;
      let queuedSnapshot: MusicRoomSnapshot | undefined;

      for (const guild of candidates) {
        let room: MusicRoomSnapshot;
        try {
          room = guild.id === guildId() && snapshot() ? snapshot()! : await roomSnapshot(guild.id);
        } catch (reason) {
          lastRoomError = reason;
          continue;
        }
        try {
          await queueTrack(guild.id, room, track);
          queuedGuild = guild;
          queuedSnapshot = room;
          break;
        } catch (reason) {
          if (reason instanceof ApiError && reason.code === "stale_revision") {
            try {
              room = await roomSnapshot(guild.id);
              await queueTrack(guild.id, room, track);
              queuedGuild = guild;
              queuedSnapshot = room;
              break;
            } catch (retryError) {
              reason = retryError;
            }
          }
          if (reason instanceof ApiError && ["voice_channel_required", "bot_offline", "room_state_unavailable", "bot_in_another_voice"].includes(reason.code)) {
            lastRoomError = reason;
            continue;
          }
          throw reason;
        }
      }

      if (!queuedGuild || !queuedSnapshot) {
        throw lastRoomError ?? new ApiError(409, "voice_channel_required");
      }

      setGuildId(queuedGuild.id);
      if (subscribedGuildId !== queuedGuild.id) {
        watchRoom(queuedGuild.id, queuedSnapshot);
        window.history.replaceState({ wotohaActivityGuild: queuedGuild.id }, "", activityUrl(queuedGuild.id));
      }
      setUrl("");
      setNotice("キューに追加しました。");
      void roomSnapshot(queuedGuild.id).then((next) => setSnapshot(next)).catch(() => undefined);
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      setSubmitting(false);
    }
  }

  async function runPlaybackControl(action: "skip" | "loop" | "shuffle") {
    const currentGuildId = guildId();
    const room = snapshot();
    if (!currentGuildId || !room || !canControl() || pendingControl()) return;

    setError("");
    setNotice("");
    setPendingControl(action);
    try {
      const token = activityToken();
      const csrf = csrfToken();
      if (token) {
        if (action === "skip") await skipActivityTrack(currentGuildId, token, room);
        else if (action === "loop") await toggleActivityLoop(currentGuildId, token, room);
        else await toggleActivityShuffle(currentGuildId, token, room);
      } else if (action === "skip") await skipTrack(currentGuildId, csrf, room);
      else if (action === "loop") await toggleLoop(currentGuildId, csrf, room);
      else await toggleShuffle(currentGuildId, csrf, room);

      try { setSnapshot(await roomSnapshot(currentGuildId)); }
      catch { /* Polling or the room WebSocket will deliver the updated state. */ }
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      setPendingControl(null);
    }
  }

  onMount(() => {
    let disposed = false;
    let launchedInDiscord = false;
    let progressFrame = 0;
    const updatePlaybackClock = () => {
      setPlaybackClock(Date.now());
      progressFrame = window.requestAnimationFrame(updatePlaybackClock);
    };
    progressFrame = window.requestAnimationFrame(updatePlaybackClock);
    const onPopState = () => {
      const routeGuildId = safeGuildId(new URLSearchParams(window.location.search).get("guild_id"));
      if (routeGuildId && routeGuildId !== guildId() && guilds().some((guild) => guild.id === routeGuildId)) {
        void loadGuild(routeGuildId);
      }
    };
    window.addEventListener("popstate", onPopState);

    void (async () => {
      try {
        const launchParams = new URLSearchParams(window.location.search);
        launchedInDiscord = launchParams.has("frame_id") && launchParams.has("instance_id");
        if (launchedInDiscord) {
          const clientId = await getActivityClientId();
          const { DiscordSDK } = await import("@discord/embedded-app-sdk");
          const discordSdk = new DiscordSDK(clientId);
          await discordSdk.ready();
          const context = {
            guild_id: discordSdk.guildId ?? "",
            channel_id: discordSdk.channelId ?? "",
            instance_id: discordSdk.instanceId ?? "",
          };
          if (!/^\d{1,20}$/u.test(context.guild_id) || !/^\d{1,20}$/u.test(context.channel_id) || !context.instance_id) {
            throw new ApiError(400, "activity_context_unavailable");
          }

          const authorizationArgs = {
            client_id: clientId,
            response_type: "code" as const,
            state: window.crypto.randomUUID(),
            scope: ["identify" as const],
          };
          let authorization: { code: string };
          try {
            authorization = await discordSdk.commands.authorize({ ...authorizationArgs, prompt: "none" });
          } catch {
            // Discord shows its own consent UI when this scope has no existing grant.
            throw new ApiError(403, "activity_authorization_denied");
          }

          const session = await createActivityAuthSession(authorization.code, context);
          if (disposed) return;
          setActivityToken(session.activity_token);
          setGuilds([session.guild]);
          await loadGuild(session.guild.id);
          return;
        }

        const session = await getCurrentUser();
        if (disposed) return;
        setCsrfToken(session.csrfToken);
        const availableGuilds = await getGuilds();
        if (disposed) return;
        setGuilds(availableGuilds);
        if (availableGuilds.length === 0) {
          setLoading(false);
          return;
        }
        await loadInitialRoom(availableGuilds);
      } catch (reason) {
        if (disposed) return;
        if (reason instanceof ApiError && reason.status === 401 && !launchedInDiscord) setLoginRequired(true);
        else setError(errorText(reason));
        setLoading(false);
      }
    })();

    onCleanup(() => {
      disposed = true;
      loadGeneration += 1;
      stopRoom?.();
      window.cancelAnimationFrame(progressFrame);
      window.removeEventListener("popstate", onPopState);
    });
  });

  createEffect(() => {
    const currentGuildId = guildId();
    const room = snapshot();
    const requesterIds = [room?.current?.requester_id, ...(room?.queue.map((item) => item.requester_id) ?? [])];
    const ids = [...new Set([...voiceMembers(), ...requesterIds].filter((id): id is string => Boolean(id)))].sort().slice(0, 32);
    const queryKey = `${currentGuildId ?? ""}:${ids.join(",")}`;
    if (queryKey === profileQueryKey) return;
    profileQueryKey = queryKey;
    const generation = ++profileGeneration;
    let retryTimer: number | undefined;
    onCleanup(() => { if (retryTimer !== undefined) window.clearTimeout(retryTimer); });
    if (!currentGuildId || ids.length === 0) {
      setProfiles([]);
      return;
    }
    void roomProfiles(currentGuildId, ids)
      .then((next) => {
        if (generation !== profileGeneration) return;
        setProfiles(next);
        const found = new Set(next.map((profile) => profile.user_id));
        const missingIds = ids.filter((id) => !found.has(id));
        if (missingIds.length === 0) return;

        // Discord profile lookup can briefly miss during a rate limit or a room
        // membership update. Retry only those IDs once so their default avatar
        // can be replaced without repeatedly requesting profiles that loaded.
        retryTimer = window.setTimeout(() => {
          void roomProfiles(currentGuildId, missingIds)
            .then((retried) => {
              if (generation !== profileGeneration || retried.length === 0) return;
              setProfiles((current) => {
                const byId = new Map(current.map((profile) => [profile.user_id, profile]));
                for (const profile of retried) byId.set(profile.user_id, profile);
                return [...byId.values()];
              });
            })
            .catch(() => undefined);
        }, 2_000);
      })
      .catch(() => {
        if (generation !== profileGeneration) return;
        setProfiles([]);
        retryTimer = window.setTimeout(() => {
          if (generation === profileGeneration) profileQueryKey = "";
        }, 60_000);
      });
  });

  const selectedGuildIcon = createMemo(() => selectedGuild() ? discordGuildIconUrl(selectedGuild()!) : undefined);
  const roomIsConnected = createMemo(() => snapshot()?.connected === true && snapshot()?.state !== "offline");

  return (
    <main class="activity-app" style={marbleStyle()}>
      <div class="activity-content">
        <Show when={notice() || error()}>
          <Portal>
            <div class="app-notice-region activity-notice-region" aria-live="polite">
              <p class="app-notice" role="status">{notice() || error()}</p>
            </div>
          </Portal>
        </Show>
        <Show when={!loading()} fallback={
          <div class="activity-skeleton" aria-label="セッションを読み込み中">
            <div class="activity-skeleton-current"><span /><div><i /><i /></div></div>
            <div class="activity-skeleton-add"><i /><i /></div>
            <div class="activity-skeleton-queue"><i /><i /><i /></div>
          </div>
        }>
        <Show when={!loginRequired()} fallback={
          <section class="activity-message-card">
            <div class="activity-message-icon"><Music2 size={22} /></div>
            <div class="activity-message-copy">
              <h1>Discordにログイン</h1>
              <p>セッションを見るには、音葉のDiscordアカウントでログインしてください。</p>
            </div>
            <a class="activity-primary-link" href={discordLoginUrl()}>ログイン <ArrowUpRight size={16} /></a>
          </section>
        }>
          <Show when={guilds().length > 0} fallback={
            <section class="activity-message-card">
              <div class="activity-message-icon"><Radio size={22} /></div>
              <div class="activity-message-copy">
                <h1>サーバーがありません</h1>
                <p>セッションを利用できるサーバーが表示されます。</p>
              </div>
              <a class="activity-primary-link" href="/">ホームへ戻る <ArrowUpRight size={16} /></a>
            </section>
          }>
            <section class="activity-main-card" aria-label="現在の再生曲と曲追加">
                  <div class="activity-members-row">
                    <Show when={selectedGuild()}>
                      {(guild) => (
                        <div class="activity-room-context">
                          <Show when={selectedGuildIcon()} fallback={<span class="activity-guild-placeholder"><Radio size={17} /></span>}>
                            {(icon) => <img src={icon()} alt="" />}
                          </Show>
                          <strong>{guild().name}</strong>
                        </div>
                      )}
                    </Show>
                    <Show when={visibleMembers().length > 0} fallback={<span class="activity-muted">参加者なし</span>}>
                      <div class="activity-member-list" aria-label={`${voiceMembers().length}人が参加中`}>
                        <For each={visibleMembers()}>{(id) => {
                          const profile = () => profileById().get(id);
                          return <Avatar userId={id} name={profile()?.display_name || "参加者"} url={profile()?.avatar_url ?? undefined} />;
                        }}</For>
                        <Show when={voiceMembers().length > visibleMembers().length}>
                          <span class="activity-member-overflow">+{voiceMembers().length - visibleMembers().length}</span>
                        </Show>
                      </div>
                    </Show>
                  </div>

                  <Show when={currentTrack()} fallback={
                    <div class="activity-empty-current">
                      <p>{roomIsConnected() ? "次の曲を待っています" : "VCに接続すると、ここに曲が表示されます"}</p>
                    </div>
                  }>
                    {(track) => (
                      <div class="activity-current-track">
                        <Artwork url={track().artworkUrl} title={track().title} onPaletteChange={(palette) => setMarblePalette(palette)} />
                        <div class="activity-track-copy">
                          <h3>{track().title}</h3>
                          <p>{track().artist} · {track().album}</p>
                          <Show when={track().requestedBy}>
                            {(id) => {
                              const requester = () => profileById().get(id());
                              return <span class="activity-requester"><Avatar size="small" userId={id()} name={requester()?.display_name || "リクエストした人"} url={requester()?.avatar_url ?? undefined} />{requester()?.display_name || "リクエスト"}</span>;
                            }}
                          </Show>
                        </div>
                        <div class="activity-artwork-progress">
                          <div
                            class="activity-progress-track"
                            role="progressbar"
                            aria-label="再生位置"
                            aria-valuemin={0}
                            aria-valuemax={100}
                            aria-valuenow={playbackProgress().percent}
                          >
                            <span class="activity-progress-fill" style={{ width: `${playbackProgress().percent}%` }} />
                          </div>
                          <div class="activity-progress-times">
                            <span>{formatPlaybackTime(playbackProgress().positionMs)}</span>
                            <span>{(() => {
                              const progress = playbackProgress();
                              return progress.durationMs === null || progress.positionMs === null
                                ? "—:——"
                                : `−${formatPlaybackTime(progress.durationMs - progress.positionMs)}`;
                            })()}</span>
                          </div>
                        </div>
                      </div>
                    )}
                  </Show>

                  <div class="activity-add-row">
                    <div class="activity-playback-controls" role="group" aria-label="再生操作">
                      <button
                        type="button"
                        aria-label="スキップ"
                        title="スキップ"
                        disabled={!currentTrack() || !roomIsConnected() || pendingControl() !== null || !canControl()}
                        onClick={() => void runPlaybackControl("skip")}
                      ><SkipForward size={18} /><span>スキップ</span></button>
                      <button
                        type="button"
                        aria-label="ループ"
                        title="ループ"
                        aria-pressed={snapshot()?.loop_enabled === true}
                        classList={{ "is-active": snapshot()?.loop_enabled === true }}
                        disabled={!currentTrack() || !roomIsConnected() || pendingControl() !== null || !canControl()}
                        onClick={() => void runPlaybackControl("loop")}
                      ><Repeat size={18} /><span>ループ</span></button>
                      <button
                        type="button"
                        aria-label="シャッフル"
                        title="シャッフル"
                        aria-pressed={snapshot()?.shuffle_enabled === true}
                        classList={{ "is-active": snapshot()?.shuffle_enabled === true }}
                        disabled={!currentTrack() || !roomIsConnected() || pendingControl() !== null || !canControl()}
                        onClick={() => void runPlaybackControl("shuffle")}
                      ><Shuffle size={18} /><span>シャッフル</span></button>
                    </div>
                    <form class="activity-add-form" onSubmit={submitUrl}>
                      <div class="activity-input-wrap">
                        <input
                          id="activity-track-url"
                          type="url"
                          inputmode="url"
                          autocomplete="url"
                          aria-label="URLを入力して曲を追加"
                          placeholder="URLを入力して曲を追加"
                          value={url()}
                          onInput={(event) => setUrl(event.currentTarget.value)}
                          maxlength="2048"
                        />
                        <button type="submit" aria-label="キューに追加" title="キューに追加" disabled={!url().trim() || submitting() || !canControl()}>
                          <Show when={!submitting()} fallback={<LoaderCircle size={19} class="activity-spinner" />}>
                          <Play size={15} fill="currentColor" />
                          </Show>
                        </button>
                      </div>
                    </form>
                  </div>

                <section class="activity-queue-section" aria-labelledby="activity-queue-title">
                  <div class="activity-card-heading">
                    <div class="activity-section-title"><h2 id="activity-queue-title">次の曲</h2></div>
                  </div>
                  <Show when={queue().length > 0} fallback={
                    <div class="activity-empty-queue">
                      <p>キューは空です</p>
                    </div>
                  }>
                    <ol class="activity-queue-list">
                      <For each={queue()}>{(entry, index) => {
                        const requester = () => entry.track.requestedBy ? profileById().get(entry.track.requestedBy) : undefined;
                        return (
                          <li class="activity-queue-item">
                            <span class="activity-queue-index">{index() + 1}</span>
                            <Artwork compact url={entry.track.artworkUrl} title={entry.track.title} />
                            <div class="activity-queue-copy">
                              <strong>{entry.track.title}</strong>
                              <span>{entry.track.artist} · {entry.track.album}</span>
                            </div>
                            <Show when={entry.track.requestedBy}>
                              {(id) => <Avatar size="small" userId={id()} name={requester()?.display_name || "リクエストした人"} url={requester()?.avatar_url ?? undefined} />}
                            </Show>
                            <span class="activity-queue-duration">{formatDuration(entry.track.durationMs)}</span>
                          </li>
                        );
                      }}</For>
                    </ol>
                  </Show>
                </section>
            </section>
          </Show>
        </Show>
        </Show>

      </div>
    </main>
  );
}
