use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use serenity::cache::Cache;
use tokio::{sync::broadcast, task::JoinSet};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        http::HeaderValue,
        http::header::{AUTHORIZATION, USER_AGENT},
    },
};
use tracing::{debug, info, warn};
use uuid::Uuid;
use wotoha_contracts::{
    GuildKey, PlaybackService, UserKey, VoiceActionAccess, VoiceGatewayRuntime,
};
use wotoha_control::ControlService;
use wotoha_runtime::DiscordGateway;
use wotoha_telemetry::{
    PendingSyncEvent, acknowledge_outbox_event, defer_target_event, mark_target_delivered,
    outbox_batch_for_target, safe_artwork_url,
};

const CLOUDFLARE_USER_AGENT: &str = concat!("wotoha-rs/", env!("CARGO_PKG_VERSION"));

#[derive(Clone)]
struct BridgeConfig {
    endpoint: String,
    token: String,
}

struct SyncConfig {
    database: std::path::PathBuf,
    endpoint: String,
    token: String,
    target: String,
    acknowledge: bool,
}

enum BridgeSetup {
    NotConfigured,
    InvalidConfiguration,
    Configured {
        bridge: BridgeConfig,
        sync: Option<SyncConfig>,
    },
}

pub fn spawn_if_configured<P: PlaybackService, R: VoiceGatewayRuntime>(
    control: ControlService<P>,
    gateway: DiscordGateway<P, R>,
    cache: Arc<Cache>,
    state_updates: broadcast::Receiver<GuildKey>,
    telemetry_enabled: bool,
) -> Option<tokio::task::JoinHandle<()>> {
    let endpoint = std::env::var("WOTOHA_CLOUDFLARE_URL").ok();
    let token = std::env::var("WOTOHA_CLOUDFLARE_BOT_TOKEN").ok();
    let database = std::env::var_os("WOTOHA_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/wotoha"))
        .join("telemetry.sqlite3");
    let target = std::env::var("WOTOHA_CLOUDFLARE_SYNC_TARGET")
        .unwrap_or_else(|_| "cloudflare-primary".to_owned());
    let acknowledge = std::env::var("WOTOHA_CLOUDFLARE_ACK_OUTBOX")
        .is_ok_and(|value| value.eq_ignore_ascii_case("true"));
    match bridge_setup(
        telemetry_enabled,
        endpoint,
        token,
        database,
        target,
        acknowledge,
    ) {
        BridgeSetup::Configured { bridge, sync } => {
            info!("Cloudflare backend bridge enabled");
            Some(tokio::spawn(async move {
                let live_bridge = run(
                    control,
                    gateway,
                    cache,
                    bridge.endpoint.clone(),
                    bridge.token.clone(),
                    state_updates,
                );
                if let Some(sync) = sync {
                    tokio::join!(live_bridge, run_sync(sync));
                } else {
                    live_bridge.await;
                }
            }))
        }
        BridgeSetup::NotConfigured => {
            info!("Cloudflare backend bridge disabled; endpoint is not configured");
            None
        }
        BridgeSetup::InvalidConfiguration => {
            warn!("Cloudflare backend bridge disabled; endpoint or token configuration is invalid");
            None
        }
    }
}

fn bridge_setup(
    telemetry_enabled: bool,
    endpoint: Option<String>,
    token: Option<String>,
    database: std::path::PathBuf,
    target: String,
    acknowledge: bool,
) -> BridgeSetup {
    match (endpoint, token) {
        (Some(endpoint), Some(token)) if !endpoint.trim().is_empty() && token.len() >= 32 => {
            let bridge = BridgeConfig { endpoint, token };
            let sync = telemetry_enabled.then(|| SyncConfig {
                database,
                endpoint: bridge.endpoint.clone(),
                token: bridge.token.clone(),
                target,
                acknowledge,
            });
            BridgeSetup::Configured { bridge, sync }
        }
        (None, None) => BridgeSetup::NotConfigured,
        _ => BridgeSetup::InvalidConfiguration,
    }
}

async fn run_sync(config: SyncConfig) {
    let client = match reqwest::Client::builder()
        .user_agent(CLOUDFLARE_USER_AGENT)
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(client) => client,
        Err(_) => {
            warn!("Cloudflare telemetry sync HTTP client could not be initialized");
            return;
        }
    };
    let url = format!(
        "{}/internal/telemetry/batch",
        config.endpoint.trim_end_matches('/')
    );
    loop {
        let path = config.database.clone();
        let sync_target = config.target.clone();
        let now = unix_ms_now();
        let pending = match tokio::task::spawn_blocking(move || {
            outbox_batch_for_target(path, &sync_target, 25, now)
        })
        .await
        {
            Ok(Ok(events)) => events,
            Ok(Err(_)) | Err(_) => {
                warn!("Cloudflare telemetry sync could not read the local outbox");
                tokio::time::sleep(Duration::from_secs(15)).await;
                continue;
            }
        };
        if pending.is_empty() {
            tokio::time::sleep(Duration::from_secs(15)).await;
            continue;
        }
        let blocked = send_outbox_batches(
            &client,
            &url,
            &config.token,
            &config.database,
            &config.target,
            pending,
            config.acknowledge,
        )
        .await;
        if blocked {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    }
}

async fn send_outbox_batches(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    database: &std::path::Path,
    target: &str,
    events: Vec<PendingSyncEvent>,
    acknowledge: bool,
) -> bool {
    let mut batches = VecDeque::from([events]);
    while let Some(batch) = batches.pop_front() {
        if batch.is_empty() {
            continue;
        }
        let request_events = batch
            .iter()
            .map(|pending| &pending.event)
            .collect::<Vec<_>>();
        let result = client
            .post(url)
            .bearer_auth(token)
            .json(&json!({"events": request_events}))
            .send()
            .await;
        let Ok(response) = result else {
            defer_batch(database, target, &batch, "network_error", false).await;
            continue;
        };
        let status = response.status();
        if status.is_success() {
            for pending in &batch {
                let path = database.to_path_buf();
                let target = target.to_owned();
                let event_id = pending.event.playback.playback_id.clone();
                let now = unix_ms_now();
                let delivered = tokio::task::spawn_blocking(move || {
                    mark_target_delivered(path, &target, &event_id, now)
                })
                .await;
                if !matches!(delivered, Ok(Ok(()))) {
                    warn!(
                        "remote telemetry batch succeeded but its local checkpoint failed; the idempotent batch will retry"
                    );
                    continue;
                }
                if acknowledge {
                    let path = database.to_path_buf();
                    let event_id = pending.event.playback.playback_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        acknowledge_outbox_event(path, &event_id)
                    })
                    .await;
                }
            }
            continue;
        }
        if status.as_u16() == 401 || status.as_u16() == 403 {
            warn!(
                status = status.as_u16(),
                "Cloudflare telemetry sync authentication was rejected; outbox retained"
            );
            return true;
        }
        if status.as_u16() == 408 || status.as_u16() == 429 || status.is_server_error() {
            defer_batch(
                database,
                target,
                &batch,
                &format!("http_{}", status.as_u16()),
                false,
            )
            .await;
            continue;
        }
        if batch.len() > 1 {
            let right = batch[batch.len() / 2..].to_vec();
            let left = batch[..batch.len() / 2].to_vec();
            batches.push_front(right);
            batches.push_front(left);
        } else if let Some(pending) = batch.first() {
            defer_one(
                database,
                target,
                pending,
                &format!("http_{}", status.as_u16()),
                true,
            )
            .await;
        }
    }
    false
}

async fn defer_batch(
    database: &std::path::Path,
    target: &str,
    events: &[PendingSyncEvent],
    reason: &str,
    permanent: bool,
) {
    for event in events {
        defer_one(database, target, event, reason, permanent).await;
    }
}

async fn defer_one(
    database: &std::path::Path,
    target: &str,
    pending: &PendingSyncEvent,
    reason: &str,
    permanent: bool,
) {
    let attempt = pending.attempt_count.min(11);
    let backoff = (1_000_i64.saturating_mul(1_i64 << attempt)).min(3_600_000);
    let jitter = Uuid::new_v4().as_bytes()[0] as i64 * 4;
    let retry_at = unix_ms_now().saturating_add(backoff + jitter);
    let path = database.to_path_buf();
    let target = target.to_owned();
    let event_id = pending.event.playback.playback_id.clone();
    let reason = reason.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        defer_target_event(path, &target, &event_id, &reason, retry_at, permanent)
    })
    .await;
}

fn unix_ms_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

async fn run<P: PlaybackService, R: VoiceGatewayRuntime>(
    control: ControlService<P>,
    gateway: DiscordGateway<P, R>,
    cache: Arc<Cache>,
    endpoint: String,
    token: String,
    mut state_updates: broadcast::Receiver<GuildKey>,
) {
    let config = GuildBridgeConfig {
        endpoint,
        token,
        process_epoch: Uuid::new_v4().to_string(),
    };
    let mut guilds = HashSet::new();
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            update = state_updates.recv() => match update {
                Ok(guild_id) if guilds.insert(guild_id) => {
                    tasks.spawn(run_guild(
                        control.clone(), gateway.clone(), cache.clone(), config.clone(),
                        guild_id, state_updates.resubscribe(),
                    ));
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(skipped, "Cloudflare state bridge lagged; next updates will publish fresh snapshots");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            completed = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Ok(guild_id)) = completed {
                    guilds.remove(&guild_id);
                    debug!(guild_id = guild_id.get(), "Cloudflare guild bridge stopped");
                }
            }
        }
    }
    tasks.abort_all();
}

#[derive(Clone)]
struct GuildBridgeConfig {
    endpoint: String,
    token: String,
    process_epoch: String,
}

async fn run_guild<P: PlaybackService, R: VoiceGatewayRuntime>(
    control: ControlService<P>,
    gateway: DiscordGateway<P, R>,
    cache: Arc<Cache>,
    config: GuildBridgeConfig,
    guild_id: GuildKey,
    mut state_updates: broadcast::Receiver<GuildKey>,
) -> GuildKey {
    let guild = guild_id.get().to_string();
    let mut revision = 0_u64;
    let mut retry = 0_u32;
    loop {
        let ws_url = match websocket_url(&config.endpoint, &guild) {
            Some(value) => value,
            None => {
                warn!(
                    guild_id = guild_id.get(),
                    "invalid Cloudflare backend URL; retrying later"
                );
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
        };
        let mut request = match ws_url.into_client_request() {
            Ok(request) => request,
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
        };
        request
            .headers_mut()
            .insert(USER_AGENT, HeaderValue::from_static(CLOUDFLARE_USER_AGENT));
        let Ok(value) = config.token.parse() else {
            warn!("Cloudflare backend token is not a valid HTTP header value");
            return guild_id;
        };
        request.headers_mut().insert(AUTHORIZATION, value);
        match connect_async(request).await {
            Ok((mut socket, _response)) => {
                retry = 0;
                revision = revision.wrapping_add(1);
                let snapshot =
                    build_snapshot(&control, guild_id, &config.process_epoch, revision).await;
                if socket
                    .send(Message::Text(
                        json!({"type":"snapshot", "snapshot":snapshot})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .is_err()
                {
                    continue;
                }
                info!(
                    guild_id = guild_id.get(),
                    "connected to Cloudflare guild room"
                );
                loop {
                    tokio::select! {
                        update = state_updates.recv() => match update {
                            Ok(updated_guild) if updated_guild == guild_id => {
                                revision = revision.wrapping_add(1);
                                let snapshot = build_snapshot(&control, guild_id, &config.process_epoch, revision).await;
                                if send_json(&mut socket, json!({"type":"state", "snapshot":snapshot})).await.is_err() { break; }
                            }
                            Ok(_) => {}
                            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                warn!(guild_id = guild_id.get(), skipped, "guild bridge missed state notifications; publishing current snapshot");
                                revision = revision.wrapping_add(1);
                                let snapshot = build_snapshot(&control, guild_id, &config.process_epoch, revision).await;
                                if send_json(&mut socket, json!({"type":"state", "snapshot":snapshot})).await.is_err() { break; }
                            }
                            Err(broadcast::error::RecvError::Closed) => return guild_id,
                        },
                        message = socket.next() => match message {
                            Some(Ok(Message::Text(text))) => {
                                let reply = handle_bot_message(&control, &gateway, &cache, guild_id, &config.process_epoch, revision, &text).await;
                                if let Some((message, changed)) = reply {
                                    if send_json(&mut socket, message).await.is_err() { break; }
                                    if changed {
                                        revision = revision.wrapping_add(1);
                                        let snapshot = build_snapshot(&control, guild_id, &config.process_epoch, revision).await;
                                        if send_json(&mut socket, json!({"type":"state", "snapshot":snapshot})).await.is_err() { break; }
                                    }
                                }
                            }
                            Some(Ok(Message::Ping(payload))) => {
                                if socket.send(Message::Pong(payload)).await.is_err() { break; }
                            }
                            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                            Some(Ok(_)) => {}
                        }
                    }
                }
                warn!(
                    guild_id = guild_id.get(),
                    "Cloudflare guild room disconnected; reconnecting"
                );
            }
            Err(error) => {
                debug!(guild_id = guild_id.get(), error = %error, "Cloudflare guild room connection failed");
            }
        }
        retry = retry.saturating_add(1).min(6);
        let backoff_ms = (500_u64.saturating_mul(1_u64 << retry)).min(30_000);
        let jitter = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_millis() as u64
            % 501;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(backoff_ms + jitter)) => {}
            update = state_updates.recv() => match update {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {},
                Err(broadcast::error::RecvError::Closed) => return guild_id,
            }
        }
    }
}

fn websocket_url(endpoint: &str, guild_id: &str) -> Option<String> {
    let base = endpoint.trim_end_matches('/');
    let base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if base.starts_with("wss://") || base.starts_with("ws://") {
        base.to_owned()
    } else {
        return None;
    };
    Some(format!("{base}/internal/bot/ws?guild_id={guild_id}"))
}

async fn build_snapshot<P: PlaybackService>(
    control: &ControlService<P>,
    guild_id: GuildKey,
    process_epoch: &str,
    revision: u64,
) -> Value {
    let connected = control.voice_connected(guild_id);
    let now_playing = control.now_playing_snapshot(guild_id).await;
    let preview = control.queue_preview(guild_id, 500);
    let voice_members = if connected {
        control
            .voice_member_ids(guild_id)
            .into_iter()
            .map(|user_id| user_id.get().to_string())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let current = now_playing.as_ref().map(|current| {
        json!({
            "playback_id": format!("{process_epoch}:{}", current.playback_id.get()),
            "requester_id": control.requester_for(guild_id, current.request_id).map(|user_id| user_id.get().to_string()),
            "title": nonempty(&current.metadata.title),
            "artist": nonempty(&current.metadata.author),
            "artwork_url": current.metadata.thumbnail_url.as_deref().and_then(safe_artwork_url),
            "source": current.provider_id.as_ref(),
            "duration_ms": current.metadata.duration.map(|value| value.as_millis().min(i64::MAX as u128) as i64),
            "position_ms": current.position.map(|value| value.as_millis().min(i64::MAX as u128) as i64),
            "position_quality": if current.position.is_some() { "runtime_position" } else { "unavailable" },
            "playback_rate": 1
        })
    });
    let queue = preview.as_ref().map(|value| {
        value.upcoming().iter().map(|track| json!({
            "entry_id": format!("{:016x}", track.request_id.get()),
            "requester_id": control.requester_for(guild_id, track.request_id).map(|user_id| user_id.get().to_string()),
            "title": nonempty(&track.metadata.title),
            "artist": nonempty(&track.metadata.author),
            "artwork_url": track.metadata.thumbnail_url.as_deref().and_then(safe_artwork_url),
            "source": track.provider_id.as_ref(),
            "duration_ms": track.metadata.duration.map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        })).collect::<Vec<_>>()
    }).unwrap_or_default();
    json!({
        "schema_version": 1,
        "guild_id": guild_id.get().to_string(),
        "process_epoch": process_epoch,
        "revision": revision,
        "updated_at_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis().min(i64::MAX as u128),
        "connected": connected,
        "state": if !connected { "offline" } else if current.is_some() { "playing" } else { "idle" },
        "current": current,
        "queue": queue,
        "voice_members": voice_members,
        "queue_count": preview.as_ref().map_or(0, |value| value.total_queued()),
        "loop_enabled": control.loop_enabled(guild_id),
        "shuffle_enabled": control.shuffle_enabled(guild_id),
        "automix_enabled": control.automix_enabled(guild_id)
    })
}

fn nonempty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

async fn handle_bot_message<P: PlaybackService, R: VoiceGatewayRuntime>(
    control: &ControlService<P>,
    gateway: &DiscordGateway<P, R>,
    cache: &Cache,
    guild_id: GuildKey,
    process_epoch: &str,
    revision: u64,
    text: &str,
) -> Option<(Value, bool)> {
    let message: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return None,
    };
    if message.get("type").and_then(Value::as_str) != Some("command") {
        return None;
    }
    let command = message.get("command")?;
    let command_id = command.get("command_id")?.as_str()?;
    let action = command.get("type")?.as_str()?;
    let command_epoch = command.get("process_epoch")?.as_str()?;
    let command_revision = command.get("revision")?.as_u64()?;
    let user_id = command.get("user_id")?.as_str()?.parse::<u64>().ok()?;
    if command_epoch != process_epoch || command_revision != revision {
        return Some((
            json!({"type":"command_result", "command_id":command_id, "ok":false, "error":"stale_revision"}),
            false,
        ));
    }

    if action == "enqueue" {
        let Some(url) = command.get("url").and_then(Value::as_str) else {
            return Some((
                json!({"type":"command_result", "command_id":command_id, "ok":false, "error":"invalid_url"}),
                false,
            ));
        };
        if url.len() > 2048 || !wotoha_core::url::is_allowed_track_url(url) {
            return Some((
                json!({"type":"command_result", "command_id":command_id, "ok":false, "error":"invalid_url"}),
                false,
            ));
        }
        if let Err(error) = gateway
            .prepare_remote_enqueue(cache, guild_id, UserKey::new(user_id))
            .await
        {
            return Some((
                json!({"type":"command_result", "command_id":command_id, "ok":false, "error":error}),
                false,
            ));
        }

        return Some(
            match control.play_as(guild_id, url, UserKey::new(user_id)).await {
                Ok(outcome) => (
                    json!({"type":"command_result", "command_id":command_id, "ok":true, "result":{"now_playing": outcome.now_playing, "title": nonempty(&outcome.request.metadata.title)}}),
                    true,
                ),
                Err(_) => (
                    json!({"type":"command_result", "command_id":command_id, "ok":false, "error":"playback_failed"}),
                    false,
                ),
            },
        );
    }

    if !matches!(
        control.voice_action_access_for_user(guild_id, UserKey::new(user_id)),
        VoiceActionAccess::SameChannel { .. }
    ) {
        return Some((
            json!({"type":"command_result", "command_id":command_id, "ok":false, "error":"voice_channel_required"}),
            false,
        ));
    }
    let outcome = match action {
        "skip" => control
            .skip(guild_id)
            .await
            .map(|was_looping| json!({"skipped": true, "was_looping": was_looping}))
            .ok_or("no_track_playing"),
        "toggle_loop" => control
            .toggle_loop(guild_id)
            .await
            .map(|enabled| json!({"enabled": enabled}))
            .ok_or("no_track_playing"),
        "toggle_shuffle" => control
            .toggle_shuffle(guild_id)
            .await
            .map(|enabled| json!({"enabled": enabled}))
            .ok_or("no_track_playing"),
        "stop" => {
            control.disconnect_guild(guild_id).await;
            Ok(json!({"stopped": true}))
        }
        _ => Err("unsupported_operation"),
    };
    match outcome {
        Ok(result) => Some((
            json!({"type":"command_result", "command_id":command_id, "ok":true, "result":result}),
            true,
        )),
        Err(error) => Some((
            json!({"type":"command_result", "command_id":command_id, "ok":false, "error":error}),
            false,
        )),
    }
}

async fn send_json<S>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    value: Value,
) -> Result<(), tokio_tungstenite::tungstenite::Error>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    socket.send(Message::Text(value.to_string().into())).await
}

#[cfg(test)]
mod tests {
    use super::{BridgeSetup, bridge_setup};

    #[test]
    fn telemetry_disabled_skips_sync_even_with_cloudflare_configured() {
        let setup = bridge_setup(
            false,
            Some("http://127.0.0.1:8787".to_owned()),
            Some("x".repeat(32)),
            "telemetry.sqlite3".into(),
            "local-dev".to_owned(),
            false,
        );

        assert!(matches!(setup, BridgeSetup::Configured { sync: None, .. }));
    }

    #[test]
    fn telemetry_enabled_without_cloudflare_configuration_skips_sync() {
        let setup = bridge_setup(
            true,
            None,
            None,
            "telemetry.sqlite3".into(),
            "local-dev".to_owned(),
            false,
        );

        assert!(matches!(setup, BridgeSetup::NotConfigured));
    }

    #[test]
    fn telemetry_enabled_with_cloudflare_configuration_starts_sync() {
        let setup = bridge_setup(
            true,
            Some("http://127.0.0.1:8787".to_owned()),
            Some("x".repeat(32)),
            "telemetry.sqlite3".into(),
            "local-dev".to_owned(),
            true,
        );

        let BridgeSetup::Configured {
            bridge,
            sync: Some(sync),
        } = setup
        else {
            panic!("valid enabled bridge setup should include telemetry sync");
        };

        assert_eq!(sync.endpoint, "http://127.0.0.1:8787");
        assert_eq!(bridge.endpoint, "http://127.0.0.1:8787");
        assert_eq!(sync.target, "local-dev");
        assert!(sync.acknowledge);
    }
}
