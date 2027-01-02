use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use dashmap::DashMap;
use futures::{
    future::join_all,
    stream::{self, StreamExt},
};
use serenity::{
    all::{
        ActivityData, ChannelId, Colour, Command, CommandDataOptionValue, CommandInteraction,
        CommandOptionType, CommandType, ComponentInteraction, Context, CreateAllowedMentions,
        CreateCommand, CreateCommandOption, CreateEmbed, CreateInteractionResponse,
        CreateInteractionResponseFollowup, CreateInteractionResponseMessage,
        EditInteractionResponse, Guild, Interaction, MessageFlags, MessageId, Permissions, Ready,
        ResolvedTarget, UnavailableGuild, VoiceServerUpdateEvent, VoiceState,
    },
    async_trait,
    builder::CreateMessage,
    cache::Cache,
    cache::Settings as CacheSettings,
    client::{Client, EventHandler},
    http::Http,
};
use songbird::{SerenityInit, Songbird};
use tokio::sync::broadcast;
use tracing::{debug, error, info, warn};
use wotoha_contracts::{
    ChannelKey, GuildKey, PlaybackFailureKind, PlaybackNotice, PlaybackService, UserKey,
    VoiceActionAccess, VoiceGatewayEvent, VoiceGatewayRuntime, VoiceGatewayServerUpdate,
    VoiceGatewayStateUpdate, VoicePeerSnapshot, VoiceUpdateDecision,
};
use wotoha_control::{ComponentAction, ComponentOutcome, ControlService};
use wotoha_core::{
    QueuePreview, TrackRequest,
    debug::{append_debug_log, sanitize_log_message},
    operational_metrics,
    ui::{
        BUTTON_AUTOMIX, BUTTON_LOOP, BUTTON_QUEUE, BUTTON_SHUFFLE, BUTTON_SKIP, COLOR_ERROR,
        COLOR_INFO, MSG_JOIN_ACTIVE_VOICE, MSG_JOIN_VOICE_FIRST, MSG_NO_TRACK_PLAYING,
        MSG_PLAYING_IN_ANOTHER_VOICE, MSG_QUEUE_EMPTY, MSG_UNSUPPORTED_PLAY_SOURCE,
        PLAY_COMMAND_DESCRIPTION, PLAY_COMMAND_FILE_OPTION, PLAY_COMMAND_NAME,
        PLAY_COMMAND_URL_MAX_LENGTH, PLAY_COMMAND_URL_OPTION,
    },
    url::summarize_url_for_logs,
};
use wotoha_telemetry::SessionHistory;

use crate::{
    SongbirdRuntime,
    avatar_emoji::{
        AvatarDeleteOutcome, AvatarEmojiApi, AvatarEmojiManager, AvatarRequestSource,
        SerenityAvatarEmojiApi, now_unix_millis,
    },
    play_request::{
        AttachmentInput, CommandSyncAction, DirectPlayInputError, ExistingCommandShape,
        KnownCommand, MESSAGE_PLAY_COMMAND_NAME, PlaySource, choose_direct_play_source,
        command_sync_plan, select_message_payload,
    },
    player_panel::{
        IdlePlayerPanel, PanelEditDecision, PanelHttpFailureAction, PlayReplyVisibility,
        PlayerPanelEntry, PlayerPanelRegistry, PlayerPanelView, display_text, edit_or_repost,
        escape_markdown, idle_panel_should_delete_on_play, panel_http_failure_action,
        play_reply_visibility, player_panel_edit, player_panel_history_idle_edit,
        player_panel_history_idle_render_key, player_panel_idle_edit, player_panel_message,
        publication_is_current, render_player_panel, repost_failure_should_edit_old_panel,
        track_changed,
    },
    reconnect::{ReconnectStore, SavedPlayerPanel},
    update_notes::{UpdateNotes, should_mention_here},
};

const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const QUEUE_PREVIEW_LIMIT: usize = 10;
const MAX_RESTART_NOTIFICATIONS: usize = 64;
const RESTART_NOTIFICATION_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_RESTART_SNAPSHOTS: usize = 128;
const PLAYER_PANEL_DEBOUNCE: Duration = Duration::from_secs(1);
const PLAYER_PANEL_NO_PLAYBACK_GRACE: Duration = Duration::from_millis(1_500);
const PLAYER_PANEL_END_FOLLOWUP_INTERVAL: Duration = Duration::from_secs(1);
const PLAYER_PANEL_END_FOLLOWUP_LIMIT: usize = 15;
const UPDATE_NOTICE_SEND_TIMEOUT: Duration = Duration::from_secs(3);
const PLAYBACK_NOTICE_SEND_TIMEOUT: Duration = Duration::from_secs(3);
const EPHEMERAL_SUCCESS_REPLY_DELETE_DELAY: Duration = Duration::from_secs(5);
// One-second lookups and four concurrent probes keep ten attachment checks
// to about three seconds of added wait.
const MAX_ATTACHMENT_PREFLIGHT_CONCURRENCY: usize = 4;
const SILENT_PLAY_ACK: &str = "\u{200B}";
const EMBED_FIELD_LIMIT: usize = 1024;
const EMBED_TITLE_LIMIT: usize = 180;
const UPDATE_NOTICE_TITLE: &str = "アップデートのお知らせ";
const UPDATE_NOTICE_DESCRIPTION: &str =
    "最新版へのアップデートのため、まもなく再起動します。再生中の音声は一時的に停止します。";
const MODE_NICKNAME_LOOP: &str = "🔁";
const MODE_NICKNAME_SHUFFLE: &str = "🔀";
const MODE_NICKNAME_AUTOMIX: &str = "🎧";
const BOT_BASE_NICKNAME: &str = "音葉";
const DISCORD_NICKNAME_MAX_CHARS: usize = 32;
const BUILD_VERSION: &str = match option_env!("WOTOHA_BUILD_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

fn version_activity(guild_count: usize) -> ActivityData {
    let version = BUILD_VERSION.strip_prefix('v').unwrap_or(BUILD_VERSION);
    ActivityData::playing(format!("v{version} | in {guild_count} servers"))
}

fn update_notice_message(summary: &str, can_mention: bool) -> CreateMessage {
    let content = if can_mention {
        format!("@here\n{summary}")
    } else {
        summary.to_owned()
    };
    let allowed_mentions = if can_mention {
        CreateAllowedMentions::new().everyone(true)
    } else {
        CreateAllowedMentions::new()
    };
    CreateMessage::new()
        .content(content)
        .allowed_mentions(allowed_mentions)
}

fn should_send_version_activity(
    previous_count: Option<usize>,
    new_count: usize,
    on_ready: bool,
) -> bool {
    on_ready || previous_count != Some(new_count)
}

fn update_version_activity(ctx: &Context, startup: &StartupState, on_ready: bool) {
    let guild_count = ctx.cache.guilds().len();
    if on_ready {
        startup
            .last_status_guild_count
            .store(guild_count, Ordering::Release);
    } else {
        let mut previous = startup.last_status_guild_count.load(Ordering::Acquire);
        loop {
            if !should_send_version_activity(
                (previous != usize::MAX).then_some(previous),
                guild_count,
                false,
            ) {
                return;
            }
            match startup.last_status_guild_count.compare_exchange_weak(
                previous,
                guild_count,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => previous = actual,
            }
        }
    }
    ctx.set_activity(Some(version_activity(guild_count)));
}

pub fn recommended_cache_settings() -> CacheSettings {
    let mut settings = CacheSettings::default();
    settings.time_to_live = CACHE_TTL;
    settings.cache_channels = false;
    settings.cache_users = false;
    settings
}

#[derive(Clone)]
pub struct DiscordGateway<P: PlaybackService, R: VoiceGatewayRuntime> {
    control: ControlService<P>,
    runtime: R,
    startup: Arc<StartupState>,
    notification_channels: Arc<DashMap<GuildKey, ChannelId>>,
    player_panels: Arc<PlayerPanelRegistry>,
    active_voice_channels: Arc<DashMap<GuildKey, ChannelKey>>,
    voice_operation_locks: Arc<DashMap<GuildKey, Arc<tokio::sync::Mutex<()>>>>,
    mode_nickname_states: Arc<DashMap<GuildKey, ModeNicknameState>>,
    mode_nickname_locks: Arc<DashMap<GuildKey, Arc<tokio::sync::Mutex<()>>>>,
    mode_nickname_updates: Arc<tokio::sync::Mutex<Option<broadcast::Receiver<GuildKey>>>>,
    player_panel_updates: Arc<tokio::sync::Mutex<Option<broadcast::Receiver<GuildKey>>>>,
    playback_notices: Arc<tokio::sync::Mutex<Option<broadcast::Receiver<PlaybackNotice>>>>,
    session_history: Option<Arc<SessionHistory>>,
    reconnect_store: ReconnectStore,
    avatar_emojis: AvatarEmojiManager,
    update_notes: UpdateNotes,
    update_notice_locks: Arc<DashMap<GuildKey, Arc<tokio::sync::Mutex<()>>>>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ModeNicknameState {
    looping: bool,
    shuffle: bool,
    automix: bool,
}

#[derive(Default)]
struct StartupState {
    boot_tasks_done: AtomicBool,
    restore_finished: AtomicBool,
    avatar_cleanup_started: AtomicBool,
    last_status_guild_count: AtomicUsize,
    shutting_down: AtomicBool,
}

enum PanelRefreshResult {
    Updated,
    Unchanged,
    NoPanel,
    NoPlayback(u64),
    Retryable { repost: bool, message_missing: bool },
    Permanent(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PanelFinalizationDecision {
    Skip,
    Refresh,
    Finalize,
}

fn panel_finalization_decision(
    shutting_down: bool,
    generation_matches: bool,
    playback_active: bool,
) -> PanelFinalizationDecision {
    if shutting_down || !generation_matches {
        PanelFinalizationDecision::Skip
    } else if playback_active {
        PanelFinalizationDecision::Refresh
    } else {
        PanelFinalizationDecision::Finalize
    }
}

async fn wait_for_gateway_shutdown(startup: Arc<StartupState>) {
    while !startup.shutting_down.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

struct PlayPanelRequest<'a> {
    request: &'a TrackRequest,
    public_defer: bool,
    reported_now_playing: bool,
    private_reply: Option<String>,
    private_reply_outcome: Option<PlayReplyOutcome>,
    original_defer_deleted: bool,
    update_summary_sent: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EphemeralReplyCleanup {
    Keep,
    DeleteAfterDelay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlayReplyOutcome {
    Success,
    PartialFailure,
    Failure,
    LimitOnly,
}

impl PlayReplyOutcome {
    fn color(self) -> u32 {
        match self {
            Self::Success | Self::LimitOnly => COLOR_INFO,
            Self::PartialFailure | Self::Failure => COLOR_ERROR,
        }
    }
}

fn play_reply_embed(message: &str, outcome: PlayReplyOutcome) -> CreateEmbed {
    CreateEmbed::new()
        .description(message)
        .color(Colour::new(outcome.color()))
}

fn batch_reply_outcome(added: usize, failed: usize, omitted: usize) -> PlayReplyOutcome {
    if added == 0 {
        PlayReplyOutcome::Failure
    } else if failed > 0 {
        PlayReplyOutcome::PartialFailure
    } else if omitted > 0 {
        PlayReplyOutcome::LimitOnly
    } else {
        PlayReplyOutcome::Success
    }
}

fn ephemeral_reply_cleanup(has_additional_failure_sentence: bool) -> EphemeralReplyCleanup {
    if has_additional_failure_sentence {
        EphemeralReplyCleanup::Keep
    } else {
        EphemeralReplyCleanup::DeleteAfterDelay
    }
}

#[derive(Clone, Copy)]
enum EphemeralReplyDeleteTarget {
    Original,
    Followup(MessageId),
}

#[derive(Clone, Copy)]
struct BatchReply {
    failed_before_play: usize,
    expired_before_play: usize,
    omitted_count: usize,
    single_playable_attachment: bool,
}

fn panel_request_failure(
    error: &serenity::Error,
    repost: bool,
    message_missing: bool,
    generation: u64,
) -> PanelRefreshResult {
    match panel_http_failure_action(error_status_code(error), false) {
        PanelHttpFailureAction::Retry => PanelRefreshResult::Retryable {
            repost,
            message_missing,
        },
        PanelHttpFailureAction::RepostOnce => PanelRefreshResult::Retryable {
            repost: true,
            message_missing: true,
        },
        PanelHttpFailureAction::Drop => {
            warn!(
                error = %sanitize_log_message(&error.to_string()),
                "permanent player panel request failure"
            );
            PanelRefreshResult::Permanent(generation)
        }
    }
}

fn error_status_code(error: &serenity::Error) -> Option<u16> {
    match error {
        serenity::Error::Http(http_error) => http_error.status_code().map(|status| status.as_u16()),
        _ => None,
    }
}

fn is_unknown_message(error: &serenity::Error) -> bool {
    matches!(
        error,
        serenity::Error::Http(http_error)
            if http_error.status_code().is_some_and(|status| status.as_u16() == 404)
                || http_error.to_string().contains("Unknown Message")
    )
}

fn is_temporary_discord_error(error: &serenity::Error) -> bool {
    panel_http_failure_action(error_status_code(error), is_unknown_message(error))
        == PanelHttpFailureAction::Retry
}

fn reply_title(request: &TrackRequest) -> String {
    escape_markdown(&display_text(&request.metadata.title, 120))
}

fn queue_addition_reply() -> &'static str {
    "キューに追加しました"
}

fn update_restart_embed() -> CreateEmbed {
    CreateEmbed::new()
        .title(UPDATE_NOTICE_TITLE)
        .description(UPDATE_NOTICE_DESCRIPTION)
        .color(Colour::new(COLOR_INFO))
}

fn playback_failure_message(kind: Option<PlaybackFailureKind>) -> &'static str {
    match kind {
        Some(PlaybackFailureKind::NotLive) => "このチャンネルは現在配信していません。",
        Some(PlaybackFailureKind::AgeVerificationRequired) => {
            "この動画はYouTubeで年齢確認が必要なため、現在の設定では再生できません。"
        }
        Some(PlaybackFailureKind::AuthenticationRequired) => {
            "この動画は認証が必要なため、現在の設定では再生できません。"
        }
        Some(PlaybackFailureKind::AccessRestricted) => "この動画は現在の環境から再生できません。",
        Some(PlaybackFailureKind::AttachmentUnavailable) => {
            "ファイルのリンクの有効期限が切れたか、ファイルが削除されています。もう一度アップロードしてください。"
        }
        Some(PlaybackFailureKind::UnsupportedAttachment) => {
            "このファイルは再生できません。音声・動画ファイルを選んでください。"
        }
        Some(PlaybackFailureKind::TemporarySource) | None => {
            "音声の取得に失敗しました。しばらくしてから再試行してください。"
        }
    }
}

impl<P: PlaybackService, R: VoiceGatewayRuntime> DiscordGateway<P, R> {
    pub fn new(control: ControlService<P>, runtime: R) -> Self {
        let (_, mode_nickname_updates) = broadcast::channel(1);
        let (_, player_panel_updates) = broadcast::channel(1);
        Self::new_with_state_updates(
            control,
            runtime,
            mode_nickname_updates,
            player_panel_updates,
        )
    }

    pub fn new_with_state_updates(
        control: ControlService<P>,
        runtime: R,
        mode_nickname_updates: broadcast::Receiver<GuildKey>,
        player_panel_updates: broadcast::Receiver<GuildKey>,
    ) -> Self {
        Self::new_with_state_updates_and_history(
            control,
            runtime,
            mode_nickname_updates,
            player_panel_updates,
            None,
        )
    }

    pub fn new_with_state_updates_and_history(
        control: ControlService<P>,
        runtime: R,
        mode_nickname_updates: broadcast::Receiver<GuildKey>,
        player_panel_updates: broadcast::Receiver<GuildKey>,
        session_history: Option<Arc<SessionHistory>>,
    ) -> Self {
        let playback_notices = control.subscribe_playback_notices();
        let reconnect_store = ReconnectStore::from_env();
        let update_notes = UpdateNotes::new(
            reconnect_store.sidecar_path("update-notices.json"),
            option_env!("WOTOHA_BUILD_VERSION"),
        );
        Self {
            control,
            runtime,
            startup: Arc::new(StartupState {
                boot_tasks_done: AtomicBool::new(false),
                restore_finished: AtomicBool::new(false),
                avatar_cleanup_started: AtomicBool::new(false),
                last_status_guild_count: AtomicUsize::new(usize::MAX),
                shutting_down: AtomicBool::new(false),
            }),
            notification_channels: Arc::default(),
            player_panels: Arc::default(),
            active_voice_channels: Arc::default(),
            voice_operation_locks: Arc::default(),
            mode_nickname_states: Arc::default(),
            mode_nickname_locks: Arc::default(),
            mode_nickname_updates: Arc::new(tokio::sync::Mutex::new(Some(mode_nickname_updates))),
            player_panel_updates: Arc::new(tokio::sync::Mutex::new(Some(player_panel_updates))),
            playback_notices: Arc::new(tokio::sync::Mutex::new(playback_notices)),
            session_history,
            reconnect_store,
            avatar_emojis: AvatarEmojiManager::default(),
            update_notes,
            update_notice_locks: Arc::default(),
        }
    }

    fn record_active_voice_counts(&self) {
        let count = self.active_voice_channels.len();
        operational_metrics().set_active_guilds(count);
        operational_metrics().set_active_voice_sessions(count);
    }

    /// Ensures a web queue request is associated with the authenticated
    /// user's current voice channel, joining it when the bot is not connected.
    /// The channel is always resolved from Serenity's cache rather than from
    /// data supplied by the browser.
    pub async fn prepare_remote_enqueue(
        &self,
        cache: &Cache,
        guild_key: GuildKey,
        user_key: UserKey,
    ) -> Result<(), &'static str> {
        let voice_operation_lock = self
            .voice_operation_locks
            .entry(guild_key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .value()
            .clone();
        let _voice_operation = voice_operation_lock.lock().await;

        let serenity_guild_id = serenity::all::GuildId::new(guild_key.get());
        let serenity_user_id = serenity::all::UserId::new(user_key.get());
        let user_channel = cache
            .guild(serenity_guild_id)
            .and_then(|guild| guild.voice_states.get(&serenity_user_id)?.channel_id)
            .ok_or("voice_channel_required")?;
        let user_channel_key = ChannelKey::new(user_channel.get());

        let bot_user_id = cache.current_user().id;
        let cached_bot_channel = cache
            .guild(serenity_guild_id)
            .and_then(|guild| guild.voice_states.get(&bot_user_id)?.channel_id)
            .map(|channel_id| ChannelKey::new(channel_id.get()));
        let active_channel = self
            .active_voice_channels
            .get(&guild_key)
            .map(|channel_id| *channel_id.value())
            .or(cached_bot_channel);
        if active_channel.is_some_and(|channel_id| channel_id != user_channel_key)
            || matches!(
                self.control
                    .voice_action_access(guild_key, Some(user_channel_key)),
                VoiceActionAccess::DifferentChannel { .. }
            )
        {
            return Err("bot_in_another_voice");
        }

        self.runtime
            .ensure_joined(guild_key, user_channel_key)
            .await
            .map_err(|_| "voice_join_failed")?;

        self.active_voice_channels
            .insert(guild_key, user_channel_key);
        self.record_active_voice_counts();

        let peers = Self::guild_voice_snapshot_from_cache(
            cache,
            serenity_guild_id,
            UserKey::new(bot_user_id.get()),
        );
        let decision = self
            .control
            .bootstrap_voice_state(guild_key, user_channel_key, peers);
        if decision == VoiceUpdateDecision::DisconnectAlone {
            self.active_voice_channels.remove(&guild_key);
            self.record_active_voice_counts();
            self.control.disconnect_guild(guild_key).await;
            return Err("voice_channel_required");
        }

        Ok(())
    }

    async fn refresh_mode_nickname(
        &self,
        ctx: &Context,
        guild_id: serenity::all::GuildId,
        guild_key: GuildKey,
        shuffle_override: Option<bool>,
        looping_override: Option<bool>,
        automix_override: Option<bool>,
    ) {
        let update_lock = self
            .mode_nickname_locks
            .entry(guild_key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .value()
            .clone();
        let _update_guard = update_lock.lock().await;
        let previous = self
            .mode_nickname_states
            .get(&guild_key)
            .map(|state| *state)
            .unwrap_or_default();
        let state = match self.control.restart_snapshot(guild_key).await {
            Some(snapshot) => ModeNicknameState {
                looping: snapshot.looping,
                shuffle: self.control.shuffle_enabled(guild_key),
                automix: snapshot.automix_enabled,
            },
            None => ModeNicknameState {
                shuffle: self.control.shuffle_enabled(guild_key),
                automix: self.control.automix_enabled(guild_key),
                looping: previous.looping,
            },
        };
        let mut state = state;
        if let Some(shuffle) = shuffle_override {
            state.shuffle = shuffle;
        }
        if let Some(looping) = looping_override {
            state.looping = looping;
        }
        if let Some(automix) = automix_override {
            state.automix = automix;
        }
        if self
            .mode_nickname_states
            .get(&guild_key)
            .is_some_and(|current| *current == state)
        {
            return;
        }
        self.mode_nickname_states.insert(guild_key, state);
        self.apply_mode_nickname(ctx, guild_id, state).await;
    }

    async fn start_mode_nickname_updates(&self, ctx: &Context) {
        let Some(mut updates) = self.mode_nickname_updates.lock().await.take() else {
            return;
        };
        let gateway = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            loop {
                match updates.recv().await {
                    Ok(guild_key) => {
                        gateway
                            .refresh_mode_nickname(
                                &ctx,
                                serenity::all::GuildId::new(guild_key.get()),
                                guild_key,
                                None,
                                None,
                                None,
                            )
                            .await;
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            skipped,
                            "mode nickname update listener lagged; reconciling guilds"
                        );
                        for guild_id in ctx.cache.guilds() {
                            let guild_key = GuildKey::new(guild_id.get());
                            gateway
                                .refresh_mode_nickname(&ctx, guild_id, guild_key, None, None, None)
                                .await;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    async fn apply_mode_nickname(
        &self,
        ctx: &Context,
        guild_id: serenity::all::GuildId,
        state: ModeNicknameState,
    ) {
        // `current_user_member` targets Discord's current-user endpoint.  Bot
        // tokens cannot use that endpoint for guild-member nickname updates;
        // fetch the bot's member record by its user id instead.
        let bot_user_id = ctx.cache.current_user().id;
        let member = match guild_id.member(&ctx.http, bot_user_id).await {
            Ok(member) => member,
            Err(error) => {
                warn!(
                    guild_id = guild_id.get(),
                    error = %error,
                    "failed to read bot member before updating mode nickname"
                );
                return;
            }
        };
        let nickname = render_mode_nickname(BOT_BASE_NICKNAME, state);
        if member.nick.as_deref() == Some(nickname.as_str()) {
            return;
        }

        if let Err(error) = guild_id.edit_nickname(&ctx.http, Some(&nickname)).await {
            warn!(
                guild_id = guild_id.get(),
                error = %error,
                "failed to update bot mode nickname"
            );
        }
    }

    async fn reset_disconnected_guild(
        &self,
        ctx: &Context,
        guild_id: serenity::all::GuildId,
        guild_key: GuildKey,
    ) {
        self.mode_nickname_states.remove(&guild_key);
        self.control.disconnect_guild(guild_key).await;
        let (_, panel) = self.player_panels.disconnect_epoch(guild_key);
        if !self.startup.shutting_down.load(Ordering::Acquire)
            && let Some(panel) = panel
        {
            let gateway = self.clone();
            let ctx = ctx.clone();
            tokio::spawn(async move {
                gateway
                    .finalize_disconnected_panel(&ctx, guild_key, panel)
                    .await;
            });
        }
        let gateway = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            gateway
                .apply_mode_nickname(&ctx, guild_id, ModeNicknameState::default())
                .await;
        });
    }

    fn schedule_avatar_emoji_load(&self, ctx: &Context) {
        let gateway = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if gateway.startup.shutting_down.load(Ordering::Acquire) {
                return;
            }
            let api = match SerenityAvatarEmojiApi::new(ctx.clone()) {
                Ok(api) => api,
                Err(_) => {
                    warn!("failed to initialize player avatar emoji service");
                    return;
                }
            };
            if !gateway.avatar_emojis.load_after_ready(&api).await {
                return;
            }
            while !gateway.startup.restore_finished.load(Ordering::Acquire)
                && !gateway.startup.shutting_down.load(Ordering::Acquire)
            {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if gateway.startup.shutting_down.load(Ordering::Acquire) {
                return;
            }
            gateway.refresh_panels_with_known_avatars().await;
            gateway.cleanup_avatar_emojis(&api).await;
        });
    }

    fn start_avatar_emoji_cleanup_task(&self, ctx: &Context) {
        if self
            .startup
            .avatar_cleanup_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let gateway = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let api = match SerenityAvatarEmojiApi::new(ctx) {
                Ok(api) => api,
                Err(_) => {
                    gateway
                        .startup
                        .avatar_cleanup_started
                        .store(false, Ordering::Release);
                    warn!("failed to initialize player avatar cleanup");
                    return;
                }
            };
            loop {
                if gateway.startup.shutting_down.load(Ordering::Acquire) {
                    return;
                }
                if gateway.startup.restore_finished.load(Ordering::Acquire)
                    && gateway.avatar_emojis.is_loaded()
                {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    _ = wait_for_gateway_shutdown(gateway.startup.clone()) => return,
                }
            }
            loop {
                let Some(delay) = gateway.avatar_emojis.cleanup_delay() else {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        _ = wait_for_gateway_shutdown(gateway.startup.clone()) => return,
                    }
                    continue;
                };
                let delay = delay.max(Duration::from_secs(1));
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {
                        tokio::select! {
                            _ = gateway.cleanup_avatar_emojis(&api) => {}
                            _ = wait_for_gateway_shutdown(gateway.startup.clone()) => return,
                        }
                    }
                    _ = wait_for_gateway_shutdown(gateway.startup.clone()) => return,
                }
            }
        });
    }

    fn schedule_avatar_emoji_request(
        &self,
        ctx: &Context,
        user_id: UserKey,
        source: AvatarRequestSource,
    ) {
        let gateway = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if gateway.startup.shutting_down.load(Ordering::Acquire) {
                return;
            }
            let api = match SerenityAvatarEmojiApi::new(ctx) {
                Ok(api) => api,
                Err(_) => {
                    warn!("failed to initialize player avatar emoji service");
                    return;
                }
            };
            let Some(emoji) = gateway
                .avatar_emojis
                .ensure_for_request(&api, user_id.get(), source)
                .await
            else {
                return;
            };
            gateway.notify_panels_for_requester(user_id).await;
            if gateway.startup.restore_finished.load(Ordering::Acquire) {
                let old_emojis = gateway
                    .avatar_emojis
                    .emojis_for_user_except(user_id.get(), emoji.id);
                if !old_emojis.is_empty() {
                    tokio::time::sleep(PLAYER_PANEL_DEBOUNCE + Duration::from_millis(200)).await;
                    for old_emoji in old_emojis {
                        gateway
                            .delete_avatar_emoji_if_unused(&api, old_emoji.id)
                            .await;
                    }
                }
                gateway.cleanup_avatar_emojis(&api).await;
            }
        });
    }

    async fn refresh_panels_with_known_avatars(&self) {
        for guild_key in self.player_panels.guild_ids() {
            let Some(snapshot) = self.control.now_playing_snapshot(guild_key).await else {
                continue;
            };
            let Some(requester) = self.control.requester_for(guild_key, snapshot.request_id) else {
                continue;
            };
            if self.avatar_emojis.lookup(requester.get()).is_some() {
                self.control.notify_state_update(guild_key);
            }
        }
    }

    async fn notify_panels_for_requester(&self, user_id: UserKey) {
        for guild_key in self.player_panels.guild_ids() {
            let Some(snapshot) = self.control.now_playing_snapshot(guild_key).await else {
                continue;
            };
            if self.control.requester_for(guild_key, snapshot.request_id) == Some(user_id) {
                self.control.notify_state_update(guild_key);
            }
        }
    }

    async fn panel_uses_avatar_emoji(&self, id: u64, name: &str) -> bool {
        let marker = format!("<:{name}:{id}>");
        for guild_key in self.player_panels.guild_ids() {
            let _panel_guard = self.player_panels.lock(guild_key).await;
            if self
                .player_panels
                .get(guild_key)
                .is_some_and(|panel| panel.last_payload.contains(&marker))
            {
                return true;
            }
        }
        false
    }

    async fn delete_avatar_emoji_if_unused(&self, api: &dyn AvatarEmojiApi, id: u64) {
        let Some(emoji) = self
            .avatar_emojis
            .registered_emojis()
            .into_iter()
            .find(|emoji| emoji.id == id)
        else {
            return;
        };
        let outcome = self
            .avatar_emojis
            .delete_if_unused(api, id, async {
                self.panel_uses_avatar_emoji(id, &emoji.name).await
            })
            .await;
        if outcome == AvatarDeleteOutcome::Failed {
            warn!("failed to delete old player avatar emoji");
        }
    }

    async fn cleanup_avatar_emojis(&self, api: &dyn AvatarEmojiApi) {
        if !self.avatar_emojis.cleanup_due() {
            return;
        }
        for guild_key in self.player_panels.guild_ids() {
            let _panel_guard = self.player_panels.lock(guild_key).await;
            if self
                .player_panels
                .get(guild_key)
                .is_some_and(|panel| panel.last_payload.is_empty())
            {
                return;
            }
        }
        let registered = self.avatar_emojis.registered_emojis();
        let mut in_use = HashSet::new();
        for emoji in &registered {
            if self.panel_uses_avatar_emoji(emoji.id, &emoji.name).await {
                in_use.insert(emoji.id);
            }
        }
        let candidates = self
            .avatar_emojis
            .cleanup_candidates(&in_use, now_unix_millis());
        for id in candidates {
            self.delete_avatar_emoji_if_unused(api, id).await;
        }
    }

    async fn publish_or_reply_player_panel(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        guild_key: GuildKey,
        play: PlayPanelRequest<'_>,
    ) -> serenity::Result<()> {
        let _panel_guard = self.player_panels.lock(guild_key).await;
        let snapshot = self.control.now_playing_snapshot(guild_key).await;
        if let Some(snapshot) = snapshot.as_ref() {
            self.update_player_panel_end_followup(
                ctx,
                guild_key,
                snapshot.metadata.duration.is_some()
                    && snapshot.expected_end_unix_seconds.is_none(),
                snapshot.request_id,
            );
        }
        let now_playing = snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.request_id == play.request.request_id)
            || play.reported_now_playing;
        let queue = self.control.queue_preview(guild_key, usize::MAX);
        let existing_panel = self.player_panels.get(guild_key);
        let default_reply = if now_playing {
            format!("「{}」を再生中です", reply_title(play.request))
        } else {
            queue_addition_reply().to_owned()
        };
        let cleanup = ephemeral_reply_cleanup(play.private_reply.is_some());
        let reply = play.private_reply.as_deref().unwrap_or(&default_reply);

        if let Some(current_panel) = existing_panel {
            self.control.notify_state_update(guild_key);
            self.schedule_idle_panel_delete(ctx, guild_key, current_panel.message_id);
            drop(_panel_guard);
            let response = if play.public_defer && !play.original_defer_deleted {
                respond_to_public_play_defer_content(
                    ctx,
                    command,
                    reply,
                    play.private_reply_outcome
                        .unwrap_or(PlayReplyOutcome::Success),
                    cleanup,
                    &self.startup,
                )
                .await
            } else if play.original_defer_deleted {
                respond_to_ephemeral_play_followup(
                    ctx,
                    command,
                    reply,
                    play.private_reply_outcome
                        .unwrap_or(PlayReplyOutcome::Success),
                    cleanup,
                    &self.startup,
                )
                .await
            } else {
                respond_to_deferred_play_message(
                    ctx,
                    command,
                    false,
                    reply,
                    play.private_reply_outcome
                        .unwrap_or(PlayReplyOutcome::Success),
                    cleanup,
                    &self.startup,
                )
                .await
            };
            if play.update_summary_sent {
                let gateway = self.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    gateway
                        .refresh_player_panel_reposting(&ctx, guild_key)
                        .await;
                });
            }
            return response;
        }

        let Some(snapshot) = snapshot else {
            return self
                .respond_to_play_panel_failure(
                    ctx,
                    command,
                    play.public_defer,
                    play.private_reply.as_deref(),
                    play.original_defer_deleted,
                )
                .await;
        };
        let preview = queue.as_ref();
        let requesters = self.panel_requesters(guild_key, preview);
        let requested_by = self.control.requester_for(guild_key, snapshot.request_id);
        let requested_avatar = requested_by.and_then(|user| self.avatar_emojis.lookup(user.get()));
        let components = render_player_panel(&PlayerPanelView {
            now_playing: &snapshot,
            queue: preview,
            requesters: &requesters,
            requested_by,
            requested_avatar: requested_avatar.as_ref(),
            looping: self.control.loop_enabled(guild_key),
            shuffle: self.control.shuffle_enabled(guild_key),
            automix: self.control.automix_enabled(guild_key),
        });
        let last_payload = serde_json::to_string(&components).unwrap_or_default();
        let start_epoch = self.player_panels.epoch(guild_key);
        let message_result = if play.public_defer {
            command
                .edit_response(
                    &ctx.http,
                    EditInteractionResponse::new()
                        .flags(MessageFlags::IS_COMPONENTS_V2)
                        .allowed_mentions(CreateAllowedMentions::new())
                        .components_v2(components),
                )
                .await
        } else {
            command
                .channel_id
                .send_message(&ctx.http, player_panel_message(components))
                .await
        };
        let message = match message_result {
            Ok(message) => message,
            Err(error) => {
                let safe_error = sanitize_log_message(&error.to_string());
                warn!(
                    guild_id = guild_key.get(),
                    request_id = play.request.request_id.get(),
                    error = safe_error.as_str(),
                    "failed to publish player panel"
                );
                return self
                    .respond_to_play_panel_failure(
                        ctx,
                        command,
                        play.public_defer,
                        play.private_reply.as_deref(),
                        play.original_defer_deleted,
                    )
                    .await;
            }
        };

        if !publication_is_current(
            start_epoch,
            self.player_panels.epoch(guild_key),
            self.control.has_current_track(guild_key),
        ) {
            if play.public_defer {
                return respond_to_deleted_public_play_defer_content(
                    ctx,
                    command,
                    "再生状態が変わったため、プレイヤーパネルを作成できませんでした。",
                    PlayReplyOutcome::Failure,
                    EphemeralReplyCleanup::Keep,
                    &self.startup,
                )
                .await;
            }
            let _ = message.delete(&ctx.http).await;
            return if play.original_defer_deleted {
                respond_to_ephemeral_play_followup(
                    ctx,
                    command,
                    "再生状態が変わったため、プレイヤーパネルを作成できませんでした。",
                    PlayReplyOutcome::Failure,
                    EphemeralReplyCleanup::Keep,
                    &self.startup,
                )
                .await
            } else {
                respond_to_deferred_play_message(
                    ctx,
                    command,
                    false,
                    "再生状態が変わったため、プレイヤーパネルを作成できませんでした。",
                    PlayReplyOutcome::Failure,
                    EphemeralReplyCleanup::Keep,
                    &self.startup,
                )
                .await
            };
        }

        let Some(generation) = self.player_panels.register_if_absent(
            guild_key,
            PlayerPanelEntry {
                channel_id: message.channel_id,
                message_id: message.id,
                request_id: Some(snapshot.request_id),
                last_payload,
                generation: 0,
                history_session_id: self.active_history_session_id(guild_key),
            },
        ) else {
            self.control.notify_state_update(guild_key);
            if !play.public_defer {
                let _ = message.delete(&ctx.http).await;
                if play.original_defer_deleted {
                    respond_to_ephemeral_play_followup(
                        ctx,
                        command,
                        reply,
                        play.private_reply_outcome
                            .unwrap_or(PlayReplyOutcome::Success),
                        cleanup,
                        &self.startup,
                    )
                    .await?;
                } else {
                    respond_to_deferred_play_message(
                        ctx,
                        command,
                        false,
                        reply,
                        play.private_reply_outcome
                            .unwrap_or(PlayReplyOutcome::Success),
                        cleanup,
                        &self.startup,
                    )
                    .await?;
                }
            } else {
                return respond_to_deleted_public_play_defer_content(
                    ctx,
                    command,
                    reply,
                    play.private_reply_outcome
                        .unwrap_or(PlayReplyOutcome::Success),
                    cleanup,
                    &self.startup,
                )
                .await;
            }
            return Ok(());
        };
        if !publication_is_current(
            start_epoch,
            self.player_panels.epoch(guild_key),
            self.control.has_current_track(guild_key),
        ) {
            self.player_panels.remove_generation(guild_key, generation);
            if play.public_defer {
                return respond_to_deleted_public_play_defer_content(
                    ctx,
                    command,
                    "再生状態が変わったため、プレイヤーパネルを作成できませんでした。",
                    PlayReplyOutcome::Failure,
                    EphemeralReplyCleanup::Keep,
                    &self.startup,
                )
                .await;
            }
            let _ = message.delete(&ctx.http).await;
            return if play.original_defer_deleted {
                respond_to_ephemeral_play_followup(
                    ctx,
                    command,
                    "再生状態が変わったため、プレイヤーパネルを作成できませんでした。",
                    PlayReplyOutcome::Failure,
                    EphemeralReplyCleanup::Keep,
                    &self.startup,
                )
                .await
            } else {
                respond_to_deferred_play_message(
                    ctx,
                    command,
                    false,
                    "再生状態が変わったため、プレイヤーパネルを作成できませんでした。",
                    PlayReplyOutcome::Failure,
                    EphemeralReplyCleanup::Keep,
                    &self.startup,
                )
                .await
            };
        }

        self.schedule_idle_panel_delete(ctx, guild_key, message.id);
        if !play.public_defer && !play.original_defer_deleted {
            respond_to_deferred_play_message(
                ctx,
                command,
                false,
                reply,
                play.private_reply_outcome
                    .unwrap_or(PlayReplyOutcome::Success),
                cleanup,
                &self.startup,
            )
            .await?;
        } else if let Some(private_reply) = play.private_reply.as_deref() {
            respond_to_ephemeral_play_followup(
                ctx,
                command,
                private_reply,
                play.private_reply_outcome
                    .unwrap_or(PlayReplyOutcome::Success),
                EphemeralReplyCleanup::Keep,
                &self.startup,
            )
            .await?;
        }
        self.control.notify_state_update(guild_key);
        Ok(())
    }

    fn schedule_idle_panel_delete(
        &self,
        ctx: &Context,
        guild_key: GuildKey,
        current_message_id: serenity::all::MessageId,
    ) {
        if let Some(mut idle) = self.player_panels.idle(guild_key) {
            let session_ended = idle
                .history_session_id
                .as_deref()
                .and_then(|id| self.session_history.as_ref()?.panel_summary_for_session(id))
                .is_some_and(|summary| summary.session_ended);
            idle.session_ended |= session_ended;
            if !idle_panel_should_delete_on_play(&idle, session_ended) {
                self.player_panels.set_idle(guild_key, idle);
                return;
            }
        }
        let Some(idle) = self.player_panels.remove_idle(guild_key) else {
            return;
        };
        if idle.message_id == current_message_id {
            return;
        }
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if let Err(error) = idle
                .channel_id
                .delete_message(&ctx.http, idle.message_id)
                .await
            {
                if is_unknown_message(&error) {
                    return;
                }
                warn!(
                    guild_id = guild_key.get(),
                    message_id = idle.message_id.get(),
                    error = %sanitize_log_message(&error.to_string()),
                    "failed to delete old idle player panel"
                );
            }
        });
    }

    async fn send_update_summary_if_needed(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        guild_key: GuildKey,
    ) -> bool {
        let Some(claim) = self.update_notes.claim(guild_key.get()).await else {
            return false;
        };
        let can_mention = command.app_permissions.is_some_and(|permissions| {
            should_mention_here(
                permissions.contains(Permissions::ADMINISTRATOR),
                permissions.contains(Permissions::MENTION_EVERYONE),
            )
        });
        let result = tokio::time::timeout(
            UPDATE_NOTICE_SEND_TIMEOUT,
            command.channel_id.send_message(
                &ctx.http,
                update_notice_message(&claim.content, can_mention),
            ),
        )
        .await;
        match result {
            Ok(Ok(_)) => {
                self.update_notes.sent(claim).await;
                true
            }
            Ok(Err(error)) => {
                self.update_notes.failed(claim).await;
                warn!(
                    guild_id = guild_key.get(),
                    error = %sanitize_log_message(&error.to_string()),
                    "failed to send update summary"
                );
                false
            }
            Err(_) => {
                self.update_notes.failed(claim).await;
                warn!(guild_id = guild_key.get(), "update summary send timed out");
                false
            }
        }
    }

    fn panel_requesters(
        &self,
        guild_key: GuildKey,
        queue: Option<&QueuePreview>,
    ) -> HashMap<wotoha_core::TrackRequestId, UserKey> {
        queue
            .into_iter()
            .flat_map(|queue| queue.upcoming())
            .filter_map(|track| {
                self.control
                    .requester_for(guild_key, track.request_id)
                    .map(|requester| (track.request_id, requester))
            })
            .collect()
    }

    async fn respond_to_play_panel_failure(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        public_defer: bool,
        private_reply: Option<&str>,
        original_defer_deleted: bool,
    ) -> serenity::Result<()> {
        let message = private_reply
            .map(|reply| format!("{reply} プレイヤーパネルを送信できませんでした。"))
            .unwrap_or_else(|| {
                "再生は開始しましたが、プレイヤーパネルを送信できませんでした。".to_owned()
            });
        if public_defer {
            respond_to_public_play_defer(ctx, command, error_embed(&message)).await
        } else if original_defer_deleted {
            respond_to_ephemeral_play_followup(
                ctx,
                command,
                &message,
                PlayReplyOutcome::Failure,
                EphemeralReplyCleanup::Keep,
                &self.startup,
            )
            .await
        } else {
            respond_to_deferred_play_message(
                ctx,
                command,
                false,
                &message,
                PlayReplyOutcome::Failure,
                EphemeralReplyCleanup::Keep,
                &self.startup,
            )
            .await
        }
    }

    async fn start_player_panel_updates(&self, ctx: &Context) {
        let Some(mut updates) = self.player_panel_updates.lock().await.take() else {
            return;
        };
        let gateway = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            loop {
                let first = match updates.recv().await {
                    Ok(guild_id) => guild_id,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            skipped,
                            "player panel update listener lagged; refreshing active panels"
                        );
                        for guild_id in gateway.player_panels.guild_ids() {
                            let gateway = gateway.clone();
                            let ctx = ctx.clone();
                            tokio::spawn(async move {
                                gateway.refresh_player_panel(&ctx, guild_id).await;
                            });
                        }
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if gateway.startup.shutting_down.load(Ordering::Acquire) {
                    break;
                }

                let mut guild_ids = HashSet::from([first]);
                let deadline = tokio::time::Instant::now() + PLAYER_PANEL_DEBOUNCE;
                loop {
                    match tokio::time::timeout_at(deadline, updates.recv()).await {
                        Ok(Ok(guild_id)) => {
                            guild_ids.insert(guild_id);
                        }
                        Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                            warn!(
                                skipped,
                                "player panel update listener lagged; refreshing active panels"
                            );
                            guild_ids.extend(gateway.player_panels.guild_ids());
                        }
                        Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => break,
                    }
                }
                for guild_id in guild_ids {
                    let gateway = gateway.clone();
                    let ctx = ctx.clone();
                    tokio::spawn(async move {
                        gateway.refresh_player_panel(&ctx, guild_id).await;
                    });
                }
            }
        });
    }

    async fn start_playback_notice_updates(&self, ctx: &Context) {
        let Some(mut notices) = self.playback_notices.lock().await.take() else {
            return;
        };
        let gateway = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            loop {
                let notice = match notices.recv().await {
                    Ok(notice) => notice,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "playback failure notice listener lagged");
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if gateway.startup.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                gateway.send_playback_notice(&ctx, notice).await;
            }
        });
    }

    async fn send_playback_notice(&self, ctx: &Context, notice: PlaybackNotice) {
        let Some(panel) = self.player_panels.get(notice.guild_id) else {
            info!(
                guild_id = notice.guild_id.get(),
                "playback failure notice has no player panel"
            );
            return;
        };
        let text = playback_failure_notice_message(&notice);
        let result = tokio::time::timeout(
            PLAYBACK_NOTICE_SEND_TIMEOUT,
            panel.channel_id.send_message(
                &ctx.http,
                CreateMessage::new()
                    .embed(error_embed(&text))
                    .allowed_mentions(CreateAllowedMentions::new()),
            ),
        )
        .await;
        match result {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => warn!(
                guild_id = notice.guild_id.get(),
                error = %sanitize_log_message(&error.to_string()),
                "failed to send playback failure notice"
            ),
            Err(_) => warn!(
                guild_id = notice.guild_id.get(),
                "playback failure notice send timed out"
            ),
        }
    }

    async fn start_history_panel_updates(&self, ctx: &Context) {
        let Some(history) = self.session_history.as_ref() else {
            return;
        };
        let mut updates = history.subscribe();
        let gateway = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            loop {
                let guild_id = match updates.recv().await {
                    Ok(guild_id) => guild_id,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        for guild_id in gateway.player_panels.idle_guild_ids() {
                            gateway.refresh_idle_history_panel(&ctx, guild_id).await;
                        }
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if gateway.startup.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                gateway
                    .refresh_idle_history_panel(&ctx, GuildKey::new(guild_id))
                    .await;
            }
        });
    }

    async fn refresh_idle_history_panel(&self, ctx: &Context, guild_id: GuildKey) {
        if self.startup.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Some(idle) = self.player_panels.idle(guild_id) else {
            return;
        };
        let _panel_guard = self.player_panels.lock(guild_id).await;
        if self.startup.shutting_down.load(Ordering::Acquire)
            || (!idle.session_ended
                && (self.control.has_current_track(guild_id)
                    || self.player_panels.contains(guild_id)))
            || self.player_panels.idle(guild_id) != Some(idle.clone())
        {
            return;
        }
        let summary = self.session_history.as_ref().and_then(|history| {
            idle.history_session_id
                .as_deref()
                .and_then(|id| history.panel_summary_for_session(id))
        });
        let mut summary = summary;
        if idle.history_link_rejected
            && let Some(summary) = summary.as_mut()
        {
            summary.public_url = None;
        }
        let mut render_key = player_panel_history_idle_render_key(summary.as_ref());
        let mut history_link_rejected = idle.history_link_rejected;
        if idle.render_key.contains("/s/")
            && summary
                .as_ref()
                .and_then(|summary| summary.public_url.as_deref())
                .is_none()
        {
            return;
        }
        if render_key == idle.render_key {
            return;
        }
        let mut result = idle
            .channel_id
            .edit_message(
                &ctx.http,
                idle.message_id,
                player_panel_history_idle_edit(summary.as_ref()),
            )
            .await;
        let rejected_link = matches!(&result, Err(error) if error_status_code(error) == Some(400))
            && summary
                .as_ref()
                .is_some_and(|summary| summary.public_url.is_some());
        if rejected_link {
            history_link_rejected = true;
            let without_link = summary.as_ref().map(|summary| {
                let mut summary = summary.clone();
                summary.public_url = None;
                summary
            });
            result = idle
                .channel_id
                .edit_message(
                    &ctx.http,
                    idle.message_id,
                    player_panel_history_idle_edit(without_link.as_ref()),
                )
                .await;
            render_key = player_panel_history_idle_render_key(without_link.as_ref());
        }
        if let Err(error) = result {
            if is_unknown_message(&error) {
                self.player_panels
                    .remove_idle_message(guild_id, idle.message_id);
                return;
            }
            warn!(
                guild_id = guild_id.get(),
                message_id = idle.message_id.get(),
                error = %sanitize_log_message(&error.to_string()),
                "failed to update idle session history panel"
            );
        } else if self.player_panels.idle(guild_id) == Some(idle.clone()) {
            let mut updated = idle;
            updated.render_key = render_key;
            updated.history_link_rejected = history_link_rejected;
            updated.session_ended |= summary
                .as_ref()
                .is_some_and(|summary| summary.session_ended);
            self.player_panels.set_idle(guild_id, updated);
        }
    }

    fn idle_history_metadata(
        &self,
        history_session_id: Option<&str>,
    ) -> (bool, Option<String>, String) {
        let mut summary = self.session_history.as_ref().and_then(|history| {
            history_session_id.and_then(|id| history.panel_summary_for_session(id))
        });
        let session_ended = summary
            .as_ref()
            .is_some_and(|summary| summary.session_ended);
        if let Some(summary) = summary.as_mut() {
            summary.public_url = None;
        }
        (
            session_ended,
            history_session_id.map(str::to_owned),
            player_panel_history_idle_render_key(summary.as_ref()),
        )
    }

    fn active_history_session_id(&self, guild_id: GuildKey) -> Option<String> {
        self.session_history
            .as_ref()
            .and_then(|history| history.active_panel_summary(guild_id.get()))
            .map(|summary| summary.session_id)
    }

    fn idle_panel_edit(&self, history_session_id: Option<&str>) -> serenity::all::EditMessage {
        let Some(history) = self.session_history.as_ref() else {
            return player_panel_idle_edit();
        };
        let summary = history_session_id
            .and_then(|id| history.panel_summary_for_session(id))
            .map(|mut summary| {
                summary.public_url = None;
                summary
            });
        player_panel_history_idle_edit(summary.as_ref())
    }

    fn schedule_uploaded_idle_history_refresh(&self, ctx: &Context, guild_id: GuildKey) {
        let idle = self.player_panels.idle(guild_id);
        let published = self
            .session_history
            .as_ref()
            .and_then(|history| {
                idle.as_ref()
                    .and_then(|idle| idle.history_session_id.as_deref())
                    .and_then(|id| history.panel_summary_for_session(id))
            })
            .is_some_and(|summary| summary.public_url.is_some());
        if !published {
            return;
        }
        let gateway = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            gateway.refresh_idle_history_panel(&ctx, guild_id).await;
        });
    }

    async fn refresh_player_panel(&self, ctx: &Context, guild_key: GuildKey) {
        self.refresh_player_panel_with_repost(ctx, guild_key, false)
            .await;
    }

    async fn refresh_player_panel_reposting(&self, ctx: &Context, guild_key: GuildKey) {
        self.refresh_player_panel_with_repost(ctx, guild_key, true)
            .await;
    }

    async fn refresh_player_panel_with_repost(
        &self,
        ctx: &Context,
        guild_key: GuildKey,
        mut force_repost: bool,
    ) {
        if self.startup.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let mut message_missing = false;
        for attempt in 0..4 {
            if self.startup.shutting_down.load(Ordering::Acquire) {
                return;
            }
            match self
                .refresh_player_panel_once(ctx, guild_key, force_repost, message_missing)
                .await
            {
                PanelRefreshResult::Updated
                | PanelRefreshResult::Unchanged
                | PanelRefreshResult::NoPanel => return,
                PanelRefreshResult::NoPlayback(generation) => {
                    self.finalize_panel_after_grace(ctx, guild_key, generation)
                        .await;
                    return;
                }
                PanelRefreshResult::Retryable {
                    repost,
                    message_missing: missing,
                } => {
                    force_repost = repost;
                    message_missing = missing;
                    if attempt == 3 {
                        warn!(
                            guild_id = guild_key.get(),
                            "player panel request failed after bounded retries"
                        );
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
                PanelRefreshResult::Permanent(generation) => {
                    self.player_panels.remove_generation(guild_key, generation);
                    return;
                }
            }
        }
    }

    fn update_player_panel_end_followup(
        &self,
        ctx: &Context,
        guild_key: GuildKey,
        expected_end_pending: bool,
        request_id: wotoha_core::TrackRequestId,
    ) {
        if !expected_end_pending {
            self.player_panels.clear_end_followup(guild_key);
            return;
        }
        if self.startup.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Some(generation) = self.player_panels.claim_end_followup(guild_key, request_id) else {
            return;
        };

        let gateway = self.clone();
        let ctx = ctx.clone();
        let task = tokio::spawn(async move {
            for _ in 0..PLAYER_PANEL_END_FOLLOWUP_LIMIT {
                tokio::time::sleep(PLAYER_PANEL_END_FOLLOWUP_INTERVAL).await;
                if gateway.startup.shutting_down.load(Ordering::Acquire)
                    || !gateway
                        .player_panels
                        .end_followup_is_current(guild_key, generation)
                    || !gateway.player_panels.contains(guild_key)
                {
                    break;
                }
                let Some(snapshot) = gateway.control.now_playing_snapshot(guild_key).await else {
                    break;
                };
                if snapshot.request_id != request_id {
                    break;
                }
                if snapshot.expected_end_unix_seconds.is_some() {
                    gateway
                        .player_panels
                        .finish_end_followup(guild_key, generation);
                    gateway.refresh_player_panel(&ctx, guild_key).await;
                    return;
                }
            }
            gateway
                .player_panels
                .finish_end_followup(guild_key, generation);
        });
        self.player_panels
            .set_end_followup_abort(guild_key, generation, task.abort_handle());
    }

    async fn refresh_player_panel_once(
        &self,
        ctx: &Context,
        guild_key: GuildKey,
        force_repost: bool,
        message_missing: bool,
    ) -> PanelRefreshResult {
        let _panel_guard = self.player_panels.lock(guild_key).await;
        if self.startup.shutting_down.load(Ordering::Acquire) {
            return PanelRefreshResult::NoPanel;
        }
        let Some(mut panel) = self.player_panels.get(guild_key) else {
            return PanelRefreshResult::NoPanel;
        };
        if let Some(session_id) = self.active_history_session_id(guild_key) {
            panel.history_session_id = Some(session_id);
            if !self.player_panels.update(guild_key, panel.clone()) {
                return PanelRefreshResult::NoPanel;
            }
        }
        let Some(snapshot) = self.control.now_playing_snapshot(guild_key).await else {
            return PanelRefreshResult::NoPlayback(panel.generation);
        };
        self.update_player_panel_end_followup(
            ctx,
            guild_key,
            snapshot.metadata.duration.is_some() && snapshot.expected_end_unix_seconds.is_none(),
            snapshot.request_id,
        );
        let queue = self.control.queue_preview(guild_key, usize::MAX);
        let queue_ref = queue.as_ref();
        let requesters = self.panel_requesters(guild_key, queue_ref);
        let requested_by = self.control.requester_for(guild_key, snapshot.request_id);
        let requested_avatar = requested_by.and_then(|user| self.avatar_emojis.lookup(user.get()));
        let components = render_player_panel(&PlayerPanelView {
            now_playing: &snapshot,
            queue: queue_ref,
            requesters: &requesters,
            requested_by,
            requested_avatar: requested_avatar.as_ref(),
            looping: self.control.loop_enabled(guild_key),
            shuffle: self.control.shuffle_enabled(guild_key),
            automix: self.control.automix_enabled(guild_key),
        });
        let payload = serde_json::to_string(&components).unwrap_or_default();
        if !force_repost
            && payload == panel.last_payload
            && panel.request_id == Some(snapshot.request_id)
        {
            return PanelRefreshResult::Unchanged;
        }

        let changed_track = track_changed(panel.request_id, snapshot.request_id);
        if self.startup.shutting_down.load(Ordering::Acquire) {
            return PanelRefreshResult::NoPanel;
        }
        let decision = if force_repost {
            PanelEditDecision::Repost
        } else if changed_track {
            match ctx.http.get_channel(panel.channel_id).await {
                Ok(channel) => {
                    if self.startup.shutting_down.load(Ordering::Acquire) {
                        return PanelRefreshResult::NoPanel;
                    }
                    let latest = channel.guild().and_then(|channel| channel.last_message_id);
                    edit_or_repost(true, true, latest == Some(panel.message_id))
                }
                Err(_) => edit_or_repost(true, false, false),
            }
        } else {
            PanelEditDecision::Edit
        };

        if decision == PanelEditDecision::Repost {
            if self.startup.shutting_down.load(Ordering::Acquire) {
                return PanelRefreshResult::NoPanel;
            }
            match panel
                .channel_id
                .send_message(&ctx.http, player_panel_message(components.clone()))
                .await
            {
                Ok(new_message) => {
                    if self.startup.shutting_down.load(Ordering::Acquire)
                        || self
                            .player_panels
                            .get(guild_key)
                            .is_none_or(|current| current.generation != panel.generation)
                    {
                        let _ = new_message.delete(&ctx.http).await;
                        return PanelRefreshResult::NoPanel;
                    }
                    let old_message_id = panel.message_id;
                    panel.message_id = new_message.id;
                    panel.request_id = Some(snapshot.request_id);
                    panel.last_payload = payload;
                    if !self.player_panels.update(guild_key, panel.clone()) {
                        let _ = new_message.delete(&ctx.http).await;
                        return PanelRefreshResult::NoPanel;
                    }
                    if let Err(error) = panel
                        .channel_id
                        .delete_message(&ctx.http, old_message_id)
                        .await
                        && !is_unknown_message(&error)
                    {
                        warn!(
                            guild_id = guild_key.get(),
                            message_id = old_message_id.get(),
                            error = %sanitize_log_message(&error.to_string()),
                            "failed to delete previous player panel after repost"
                        );
                    }
                    return PanelRefreshResult::Updated;
                }
                Err(error) => {
                    let failure_action =
                        panel_http_failure_action(error_status_code(&error), false);
                    if !repost_failure_should_edit_old_panel(message_missing, failure_action) {
                        return panel_request_failure(
                            &error,
                            true,
                            message_missing,
                            panel.generation,
                        );
                    }
                    warn!(
                        guild_id = guild_key.get(),
                        error = %sanitize_log_message(&error.to_string()),
                        "failed to repost player panel; falling back to editing its current message"
                    );
                }
            }
        }

        if self.startup.shutting_down.load(Ordering::Acquire) {
            return PanelRefreshResult::NoPanel;
        }
        match panel
            .channel_id
            .edit_message(&ctx.http, panel.message_id, player_panel_edit(components))
            .await
        {
            Ok(_) => {
                panel.request_id = Some(snapshot.request_id);
                panel.last_payload = payload;
                if self.player_panels.update(guild_key, panel) {
                    PanelRefreshResult::Updated
                } else {
                    PanelRefreshResult::NoPanel
                }
            }
            Err(error)
                if panel_http_failure_action(
                    error_status_code(&error),
                    is_unknown_message(&error),
                ) == PanelHttpFailureAction::RepostOnce =>
            {
                PanelRefreshResult::Retryable {
                    repost: true,
                    message_missing: true,
                }
            }
            Err(error) => panel_request_failure(&error, false, false, panel.generation),
        }
    }

    async fn finalize_panel_after_grace(
        &self,
        ctx: &Context,
        guild_key: GuildKey,
        generation: u64,
    ) {
        tokio::time::sleep(PLAYER_PANEL_NO_PLAYBACK_GRACE).await;
        let _panel_guard = self.player_panels.lock(guild_key).await;
        let Some(panel) = self.player_panels.get(guild_key) else {
            return;
        };
        let decision = self.panel_finalization_decision(guild_key, generation);
        if decision != PanelFinalizationDecision::Finalize {
            if decision == PanelFinalizationDecision::Refresh {
                self.invalidate_and_refresh_panel(ctx, guild_key, panel);
            }
            return;
        }

        let mut idle_edit_succeeded = false;
        let mut idle_message_missing = false;
        for attempt in 0..3 {
            match self.panel_finalization_decision(guild_key, generation) {
                PanelFinalizationDecision::Skip => return,
                PanelFinalizationDecision::Refresh => {
                    self.invalidate_and_refresh_panel(ctx, guild_key, panel.clone());
                    return;
                }
                PanelFinalizationDecision::Finalize => {}
            }
            let result = panel
                .channel_id
                .edit_message(
                    &ctx.http,
                    panel.message_id,
                    self.idle_panel_edit(panel.history_session_id.as_deref()),
                )
                .await;

            match self.panel_finalization_decision(guild_key, generation) {
                PanelFinalizationDecision::Skip => return,
                PanelFinalizationDecision::Refresh => {
                    self.invalidate_and_refresh_panel(ctx, guild_key, panel.clone());
                    return;
                }
                PanelFinalizationDecision::Finalize => {}
            }

            match result {
                Ok(_) => {
                    idle_edit_succeeded = true;
                    break;
                }
                Err(error) if is_unknown_message(&error) => {
                    idle_message_missing = true;
                    break;
                }
                Err(error) if is_temporary_discord_error(&error) && attempt < 2 => {
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
                Err(error) => {
                    warn!(
                        guild_id = guild_key.get(),
                        message_id = panel.message_id.get(),
                        error = %sanitize_log_message(&error.to_string()),
                        "failed to finalize idle player panel"
                    );
                    break;
                }
            }
        }
        match self.panel_finalization_decision(guild_key, generation) {
            PanelFinalizationDecision::Finalize => {
                if self.player_panels.remove_generation(guild_key, generation)
                    && idle_edit_succeeded
                    && !idle_message_missing
                {
                    let (session_ended, history_session_id, render_key) =
                        self.idle_history_metadata(panel.history_session_id.as_deref());
                    self.player_panels.set_idle(
                        guild_key,
                        IdlePlayerPanel {
                            channel_id: panel.channel_id,
                            message_id: panel.message_id,
                            session_ended,
                            history_session_id,
                            render_key,
                            history_link_rejected: false,
                        },
                    );
                }
                self.schedule_uploaded_idle_history_refresh(ctx, guild_key);
            }
            PanelFinalizationDecision::Refresh => {
                self.invalidate_and_refresh_panel(ctx, guild_key, panel);
            }
            PanelFinalizationDecision::Skip => {}
        }
    }

    fn panel_finalization_decision(
        &self,
        guild_key: GuildKey,
        generation: u64,
    ) -> PanelFinalizationDecision {
        let generation_matches = self
            .player_panels
            .get(guild_key)
            .is_some_and(|panel| panel.generation == generation);
        let playback_active = self.control.has_current_track(guild_key)
            || self
                .control
                .queue_preview(guild_key, 1)
                .is_some_and(|queue| queue.total_queued() > 0);
        panel_finalization_decision(
            self.startup.shutting_down.load(Ordering::Acquire),
            generation_matches,
            playback_active,
        )
    }

    fn invalidate_and_refresh_panel(
        &self,
        ctx: &Context,
        guild_key: GuildKey,
        mut panel: PlayerPanelEntry,
    ) {
        panel.last_payload.clear();
        if !self.player_panels.update(guild_key, panel) {
            return;
        }
        let gateway = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            gateway.refresh_player_panel(&ctx, guild_key).await;
        });
    }

    async fn finalize_disconnected_panel(
        &self,
        ctx: &Context,
        guild_key: GuildKey,
        panel: PlayerPanelEntry,
    ) {
        let _panel_guard = self.player_panels.lock(guild_key).await;
        if self.startup.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if let Some(current) = self.player_panels.get(guild_key) {
            if current.message_id != panel.message_id || current.channel_id != panel.channel_id {
                self.schedule_superseded_panel_delete(
                    ctx,
                    guild_key,
                    panel.channel_id,
                    panel.message_id,
                );
            }
            return;
        }
        for attempt in 0..3 {
            if self.startup.shutting_down.load(Ordering::Acquire) {
                return;
            }
            if let Some(current) = self.player_panels.get(guild_key) {
                if current.message_id != panel.message_id || current.channel_id != panel.channel_id
                {
                    self.schedule_superseded_panel_delete(
                        ctx,
                        guild_key,
                        panel.channel_id,
                        panel.message_id,
                    );
                }
                return;
            }
            match panel
                .channel_id
                .edit_message(
                    &ctx.http,
                    panel.message_id,
                    self.idle_panel_edit(panel.history_session_id.as_deref()),
                )
                .await
            {
                Ok(_) => {
                    if self.startup.shutting_down.load(Ordering::Acquire) {
                        return;
                    }
                    match self.player_panels.get(guild_key) {
                        Some(current)
                            if current.message_id != panel.message_id
                                || current.channel_id != panel.channel_id =>
                        {
                            self.schedule_superseded_panel_delete(
                                ctx,
                                guild_key,
                                panel.channel_id,
                                panel.message_id,
                            );
                        }
                        Some(_) => {}
                        None => {
                            let (session_ended, history_session_id, render_key) =
                                self.idle_history_metadata(panel.history_session_id.as_deref());
                            self.player_panels.set_idle(
                                guild_key,
                                IdlePlayerPanel {
                                    channel_id: panel.channel_id,
                                    message_id: panel.message_id,
                                    session_ended,
                                    history_session_id,
                                    render_key,
                                    history_link_rejected: false,
                                },
                            );
                        }
                    }
                    self.schedule_uploaded_idle_history_refresh(ctx, guild_key);
                    return;
                }
                Err(error) if is_unknown_message(&error) => {
                    self.player_panels
                        .remove_idle_message(guild_key, panel.message_id);
                    return;
                }
                Err(error) if is_temporary_discord_error(&error) && attempt < 2 => {
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
                Err(error) => {
                    warn!(
                        guild_id = guild_key.get(),
                        message_id = panel.message_id.get(),
                        error = %sanitize_log_message(&error.to_string()),
                        "failed to finalize disconnected player panel"
                    );
                    if !self.startup.shutting_down.load(Ordering::Acquire) {
                        match self.player_panels.get(guild_key) {
                            Some(current)
                                if current.message_id != panel.message_id
                                    || current.channel_id != panel.channel_id =>
                            {
                                self.schedule_superseded_panel_delete(
                                    ctx,
                                    guild_key,
                                    panel.channel_id,
                                    panel.message_id,
                                );
                            }
                            Some(_) => {}
                            None => {
                                let (session_ended, history_session_id, render_key) =
                                    self.idle_history_metadata(panel.history_session_id.as_deref());
                                self.player_panels.set_idle(
                                    guild_key,
                                    IdlePlayerPanel {
                                        channel_id: panel.channel_id,
                                        message_id: panel.message_id,
                                        session_ended,
                                        history_session_id,
                                        render_key,
                                        history_link_rejected: false,
                                    },
                                );
                            }
                        }
                    }
                    self.schedule_uploaded_idle_history_refresh(ctx, guild_key);
                    return;
                }
            }
        }
    }

    fn schedule_superseded_panel_delete(
        &self,
        ctx: &Context,
        guild_key: GuildKey,
        channel_id: ChannelId,
        message_id: serenity::all::MessageId,
    ) {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if let Err(delete_error) = channel_id.delete_message(&ctx.http, message_id).await {
                if is_unknown_message(&delete_error) {
                    return;
                }
                if let Err(edit_error) = channel_id
                    .edit_message(&ctx.http, message_id, player_panel_idle_edit())
                    .await
                {
                    warn!(
                        guild_id = guild_key.get(),
                        message_id = message_id.get(),
                        delete_error = %sanitize_log_message(&delete_error.to_string()),
                        edit_error = %sanitize_log_message(&edit_error.to_string()),
                        "failed to remove or finalize superseded player panel"
                    );
                }
            }
        });
    }

    fn restore_saved_panel(
        &self,
        ctx: &Context,
        guild_key: GuildKey,
        saved_panel: Option<SavedPlayerPanel>,
        restored: bool,
    ) {
        let Some(saved_panel) = saved_panel else {
            return;
        };
        let entry = PlayerPanelEntry {
            channel_id: ChannelId::new(saved_panel.channel_id),
            message_id: serenity::all::MessageId::new(saved_panel.message_id),
            request_id: None,
            last_payload: String::new(),
            generation: 0,
            history_session_id: self.active_history_session_id(guild_key),
        };
        if restored {
            let start_epoch = self.player_panels.epoch(guild_key);
            let Some(generation) = self
                .player_panels
                .register_if_absent(guild_key, entry.clone())
            else {
                let gateway = self.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    gateway
                        .finalize_disconnected_panel(&ctx, guild_key, entry)
                        .await;
                });
                return;
            };
            if start_epoch != self.player_panels.epoch(guild_key)
                || !self.control.has_current_track(guild_key)
            {
                self.player_panels.remove_generation(guild_key, generation);
                let gateway = self.clone();
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    gateway
                        .finalize_disconnected_panel(&ctx, guild_key, entry)
                        .await;
                });
                return;
            }
            let gateway = self.clone();
            let ctx = ctx.clone();
            tokio::spawn(async move {
                gateway.refresh_player_panel(&ctx, guild_key).await;
                if gateway.player_panels.contains(guild_key) {
                    info!(guild_id = guild_key.get(), "restored saved player panel");
                } else {
                    warn!(
                        guild_id = guild_key.get(),
                        "could not restore saved player panel; playback continues without it"
                    );
                }
            });
        } else {
            let gateway = self.clone();
            let ctx = ctx.clone();
            tokio::spawn(async move {
                gateway
                    .finalize_disconnected_panel(&ctx, guild_key, entry)
                    .await;
            });
        }
    }

    pub async fn notify_restart(&self, http: &Http) {
        let targets = self
            .notification_channels
            .iter()
            .filter(|entry| self.control.has_current_track(*entry.key()))
            .map(|entry| *entry.value())
            .take(MAX_RESTART_NOTIFICATIONS)
            .collect::<Vec<_>>();
        let notifications = targets.into_iter().map(|channel_id| async move {
            tokio::time::timeout(
                RESTART_NOTIFICATION_TIMEOUT,
                channel_id.send_message(
                    http,
                    CreateMessage::new()
                        .allowed_mentions(CreateAllowedMentions::new())
                        .embed(update_restart_embed()),
                ),
            )
            .await
        });

        for result in join_all(notifications).await {
            match result {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    error!(error = %error, "failed to send update restart notification")
                }
                Err(_) => error!("restart notification timed out"),
            }
        }
    }

    pub async fn persist_restart_state(&self) {
        self.startup.shutting_down.store(true, Ordering::Release);
        let mut voice_connections = self
            .active_voice_channels
            .iter()
            .map(|entry| {
                let guild_id = *entry.key();
                let panel = self
                    .player_panels
                    .get(guild_id)
                    .map(|panel| SavedPlayerPanel {
                        channel_id: panel.channel_id.get(),
                        message_id: panel.message_id.get(),
                    });
                (guild_id, *entry.value(), panel)
            })
            .collect::<Vec<_>>();
        voice_connections.sort_unstable_by_key(|(guild_id, _, _)| guild_id.get());
        voice_connections.truncate(MAX_RESTART_SNAPSHOTS);
        let connections = join_all(voice_connections.into_iter().map(
            |(guild_id, channel_id, panel)| {
                let control = self.control.clone();
                async move {
                    let playback = control.restart_snapshot(guild_id).await;
                    (guild_id, channel_id, playback, panel)
                }
            },
        ))
        .await;
        if let Err(error) = self.reconnect_store.save(&connections) {
            error!(error = %error, "failed to persist voice reconnect handoff");
        } else {
            info!(
                connections = connections.len(),
                "persisted voice reconnect handoff"
            );
        }
        if let Some(history) = &self.session_history {
            match tokio::time::timeout(Duration::from_secs(5), history.flush()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    error!(error = %error, "failed to persist session history at shutdown")
                }
                Err(_) => error!("session history shutdown persistence timed out"),
            }
        }
    }

    async fn restore_voice_connections(&self, ctx: &Context) {
        let connections = match self.reconnect_store.take() {
            Ok(connections) => connections,
            Err(error) => {
                error!(error = %error, "failed to consume voice reconnect handoff");
                if let Some(history) = &self.session_history {
                    history.end_unrestored_sessions(&HashSet::new());
                }
                return;
            }
        };

        let mut restored_history_guilds = HashSet::new();
        for (guild_id, channel_id, playback, saved_panel) in connections {
            match self.runtime.ensure_joined(guild_id, channel_id).await {
                Ok(_) => {
                    self.active_voice_channels.insert(guild_id, channel_id);
                    self.record_active_voice_counts();
                    let serenity_guild_id = serenity::all::GuildId::new(guild_id.get());
                    let bot_user_id = UserKey::new(ctx.cache.current_user().id.get());
                    let guild_cache_available = ctx.cache.guild(serenity_guild_id).is_some();
                    let voice_decision = self.control.bootstrap_voice_state(
                        guild_id,
                        channel_id,
                        self.guild_voice_snapshot(ctx, serenity_guild_id, bot_user_id),
                    );
                    if guild_cache_available
                        && voice_decision == VoiceUpdateDecision::DisconnectAlone
                    {
                        self.active_voice_channels.remove(&guild_id);
                        self.record_active_voice_counts();
                        self.notification_channels.remove(&guild_id);
                        self.reset_disconnected_guild(ctx, serenity_guild_id, guild_id)
                            .await;
                        self.restore_saved_panel(ctx, guild_id, saved_panel, false);
                        info!(
                            guild_id = guild_id.get(),
                            channel_id = channel_id.get(),
                            "skipped voice reconnect because the channel is empty"
                        );
                        continue;
                    }
                    restored_history_guilds.insert(guild_id.get());
                    if let (Some(history), Some(voice_session_id)) = (
                        self.session_history.as_ref(),
                        self.control.current_voice_session_id(guild_id),
                    ) {
                        history.restore_voice_session(guild_id.get(), voice_session_id);
                    }
                    let mut playback_restored = false;
                    if let Some(snapshot) = playback {
                        let mode_state = ModeNicknameState {
                            looping: snapshot.looping,
                            shuffle: snapshot.shuffle_enabled,
                            automix: snapshot.automix_enabled,
                        };
                        let restored = self
                            .control
                            .restore_restart_snapshot(guild_id, snapshot)
                            .await;
                        if !restored {
                            error!(
                                guild_id = guild_id.get(),
                                "failed to restore playback after restart"
                            );
                        } else {
                            playback_restored = true;
                            self.mode_nickname_states.insert(guild_id, mode_state);
                            self.apply_mode_nickname(ctx, serenity_guild_id, mode_state)
                                .await;
                        }
                    } else {
                        self.mode_nickname_states
                            .insert(guild_id, ModeNicknameState::default());
                        self.apply_mode_nickname(
                            ctx,
                            serenity_guild_id,
                            ModeNicknameState::default(),
                        )
                        .await;
                    }
                    self.restore_saved_panel(ctx, guild_id, saved_panel, playback_restored);
                    info!(
                        guild_id = guild_id.get(),
                        channel_id = channel_id.get(),
                        "restored voice connection after restart"
                    );
                }
                Err(error) => {
                    error!(
                        guild_id = guild_id.get(),
                        channel_id = channel_id.get(),
                        error = %error,
                        "failed to restore voice connection after restart"
                    );
                    self.restore_saved_panel(ctx, guild_id, saved_panel, false);
                }
            }
        }
        if let Some(history) = &self.session_history {
            history.end_unrestored_sessions(&restored_history_guilds);
        }
    }

    async fn handle_play(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
    ) -> serenity::Result<()> {
        let url = command
            .data
            .options
            .iter()
            .find(|option| option.name == PLAY_COMMAND_URL_OPTION)
            .and_then(|option| option.value.as_str());
        let file = command
            .data
            .options
            .iter()
            .find(|option| option.name == PLAY_COMMAND_FILE_OPTION)
            .and_then(|option| match &option.value {
                CommandDataOptionValue::Attachment(id) => command.data.resolved.attachments.get(id),
                _ => None,
            })
            .map(|attachment| AttachmentInput {
                url: &attachment.url,
                filename: &attachment.filename,
                title: attachment.title.as_deref(),
                content_type: attachment.content_type.as_deref(),
            });
        let source = match choose_direct_play_source(url, file, unix_now_seconds()) {
            Ok(source) => source,
            Err(error) => {
                let message = direct_play_input_error_message(error);
                return command
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .allowed_mentions(CreateAllowedMentions::new())
                                .embed(error_embed(message)),
                        ),
                    )
                    .await;
            }
        };
        self.handle_play_sources(ctx, command, vec![source], None)
            .await
    }

    async fn handle_message_play(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
    ) -> serenity::Result<()> {
        let Some(ResolvedTarget::Message(message)) = command.data.target() else {
            return command
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .ephemeral(true)
                            .allowed_mentions(CreateAllowedMentions::new())
                            .embed(play_reply_embed(
                                "対象のメッセージを読み取れませんでした。",
                                PlayReplyOutcome::Failure,
                            )),
                    ),
                )
                .await;
        };

        let primary_inputs = message
            .attachments
            .iter()
            .map(|attachment| AttachmentInput {
                url: &attachment.url,
                filename: &attachment.filename,
                title: attachment.title.as_deref(),
                content_type: attachment.content_type.as_deref(),
            })
            .collect::<Vec<_>>();
        let snapshot_inputs = message
            .message_snapshots
            .iter()
            .flat_map(|snapshot| snapshot.attachments.iter())
            .map(|attachment| AttachmentInput {
                url: &attachment.url,
                filename: &attachment.filename,
                title: attachment.title.as_deref(),
                content_type: attachment.content_type.as_deref(),
            })
            .collect::<Vec<_>>();
        let snapshot_texts = message
            .message_snapshots
            .iter()
            .map(|snapshot| snapshot.content.as_str())
            .collect::<Vec<_>>();
        let guild_name = command
            .guild_id
            .and_then(|guild_id| ctx.cache.guild(guild_id))
            .map(|guild| sanitize_log_message(guild.name.as_str()))
            .unwrap_or_else(|| "<unknown>".to_owned());
        let selection = select_message_payload(
            &primary_inputs,
            &message.content,
            &snapshot_inputs,
            &snapshot_texts,
            unix_now_seconds(),
        );
        info!(
            guild_id = command.guild_id.map_or(0, |guild_id| guild_id.get()),
            guild_name = guild_name.as_str(),
            user_id = command.user.id.get(),
            attachment_count = selection.attachment_count,
            playable_attachment_count = selection.playable_attachment_count,
            text_empty = message.content.trim().is_empty(),
            "message play input inspected"
        );

        if selection.sources.is_empty() {
            let message = if selection.failed_count > 0 {
                message_play_summary(
                    0,
                    selection.failed_count,
                    selection.omitted_count,
                    selection.expired_count,
                )
            } else {
                "対応する音声・動画ファイルまたは対応URLが見つかりませんでした。".to_owned()
            };
            return command
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .ephemeral(true)
                            .allowed_mentions(CreateAllowedMentions::new())
                            .embed(play_reply_embed(&message, PlayReplyOutcome::Failure)),
                    ),
                )
                .await;
        }
        let batch = BatchReply {
            failed_before_play: selection.failed_count,
            expired_before_play: selection.expired_count,
            omitted_count: selection.omitted_count,
            single_playable_attachment: selection.playable_attachment_count == 1
                && selection.sources.len() == 1
                && selection.sources[0].is_attachment,
        };
        self.handle_play_sources(ctx, command, selection.sources, Some(batch))
            .await
    }

    async fn handle_play_sources(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        sources: Vec<PlaySource>,
        batch: Option<BatchReply>,
    ) -> serenity::Result<()> {
        let interaction_started = Instant::now();
        let Some(guild_id) = command.guild_id else {
            return Ok(());
        };
        let guild_key = GuildKey::new(guild_id.get());
        let guild_name = ctx
            .cache
            .guild(guild_id)
            .map(|guild| sanitize_log_message(guild.name.as_str()))
            .unwrap_or_else(|| "<unknown>".to_owned());
        let source_summary = sources
            .iter()
            .find(|source| !source.is_attachment)
            .map(|source| summarize_url_for_logs(&source.url));
        if batch.is_none() || source_summary.is_some() {
            let source_summary = source_summary.as_deref().unwrap_or("<attachment>");
            append_debug_log(format!(
                "discord: play request received guild_id={} guild={} user_id={} source={}",
                guild_id.get(),
                guild_name,
                command.user.id.get(),
                source_summary
            ));
            info!(
                guild_id = guild_id.get(),
                guild_name = guild_name.as_str(),
                user_id = command.user.id.get(),
                source = source_summary,
                "received play request"
            );
        }

        let Some(user_channel) = self.user_voice_channel(ctx, guild_id, command.user.id) else {
            return command
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .ephemeral(true)
                            .allowed_mentions(CreateAllowedMentions::new())
                            .embed(error_embed(MSG_JOIN_VOICE_FIRST)),
                    ),
                )
                .await;
        };
        let public_defer = play_reply_visibility(self.player_panels.contains(guild_key))
            == PlayReplyVisibility::PublicPanel;
        let user_channel_key = ChannelKey::new(user_channel.get());
        match self
            .control
            .voice_action_access(guild_key, Some(user_channel_key))
        {
            VoiceActionAccess::NoActiveChannel | VoiceActionAccess::SameChannel { .. } => {}
            VoiceActionAccess::DifferentChannel { .. } => {
                return command
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .allowed_mentions(CreateAllowedMentions::new())
                                .embed(error_embed(MSG_PLAYING_IN_ANOTHER_VOICE)),
                        ),
                    )
                    .await;
            }
            VoiceActionAccess::UserNotInVoice => {
                return command
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .ephemeral(true)
                                .allowed_mentions(CreateAllowedMentions::new())
                                .embed(error_embed(MSG_JOIN_VOICE_FIRST)),
                        ),
                    )
                    .await;
            }
        }

        command
            .create_response(&ctx.http, deferred_play_response(!public_defer))
            .await?;
        operational_metrics().observe_interaction_ack(interaction_started.elapsed());

        let mut failure_count = batch.map_or(0, |batch| batch.failed_before_play);
        let mut expired_count = batch.map_or(0, |batch| batch.expired_before_play);
        let mut last_failure_message = None;
        let control = self.control.clone();
        let preflight_inputs = sources
            .iter()
            .enumerate()
            .filter(|(_, source)| source.is_attachment)
            .map(|(index, source)| (index, source.url.clone()))
            .collect();
        let preflight_results = ordered_bounded_map(
            preflight_inputs,
            MAX_ATTACHMENT_PREFLIGHT_CONCURRENCY,
            move |url| {
                let control = control.clone();
                async move { control.preflight_source(&url).await }
            },
        )
        .await
        .into_iter()
        .collect::<HashMap<_, _>>();
        let mut playable_sources = Vec::with_capacity(sources.len());
        for (index, source) in sources.into_iter().enumerate() {
            if !source.is_attachment {
                playable_sources.push(source);
                continue;
            }
            match preflight_results
                .get(&index)
                .expect("each attachment has a preflight result")
            {
                Ok(()) => playable_sources.push(source),
                Err(error) => {
                    failure_count += 1;
                    let failure_kind = self.control.playback_failure_kind(error);
                    if failure_kind == Some(PlaybackFailureKind::AttachmentUnavailable) {
                        expired_count += 1;
                    }
                    last_failure_message = Some(playback_failure_message(failure_kind).to_owned());
                    warn!(
                        guild_id = guild_id.get(),
                        guild_name = guild_name.as_str(),
                        user_id = command.user.id.get(),
                        failure_kind = ?failure_kind,
                        "Discord attachment preflight failed"
                    );
                }
            }
        }
        let sources = playable_sources;
        if sources.is_empty() {
            let message = batch.map_or_else(
                || {
                    last_failure_message
                        .as_deref()
                        .unwrap_or("再生できる音源を確認できませんでした。")
                        .to_owned()
                },
                |batch| {
                    if batch.single_playable_attachment {
                        last_failure_message
                            .as_deref()
                            .unwrap_or("再生できる音源を確認できませんでした。")
                            .to_owned()
                    } else {
                        message_play_summary(0, failure_count, batch.omitted_count, expired_count)
                    }
                },
            );
            respond_to_deferred_play_message(
                ctx,
                command,
                public_defer,
                &message,
                PlayReplyOutcome::Failure,
                EphemeralReplyCleanup::Keep,
                &self.startup,
            )
            .await?;
            return Ok(());
        }

        // Serialize the active-channel check and connection reservation per guild. A second
        // request must re-read the caller's voice state after acquiring this lock because its
        // initial check may have raced with another join or disconnect.
        let voice_operation_lock = self
            .voice_operation_locks
            .entry(guild_key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .value()
            .clone();
        let _voice_operation = voice_operation_lock.lock().await;
        let Some(user_channel) = self.user_voice_channel(ctx, guild_id, command.user.id) else {
            respond_to_deferred_play_message(
                ctx,
                command,
                public_defer,
                MSG_JOIN_VOICE_FIRST,
                PlayReplyOutcome::Failure,
                EphemeralReplyCleanup::Keep,
                &self.startup,
            )
            .await?;
            return Ok(());
        };
        let user_channel_key = ChannelKey::new(user_channel.get());
        match self
            .control
            .voice_action_access(guild_key, Some(user_channel_key))
        {
            VoiceActionAccess::NoActiveChannel | VoiceActionAccess::SameChannel { .. } => {}
            VoiceActionAccess::DifferentChannel { .. } => {
                respond_to_deferred_play_message(
                    ctx,
                    command,
                    public_defer,
                    MSG_PLAYING_IN_ANOTHER_VOICE,
                    PlayReplyOutcome::Failure,
                    EphemeralReplyCleanup::Keep,
                    &self.startup,
                )
                .await?;
                return Ok(());
            }
            VoiceActionAccess::UserNotInVoice => {
                respond_to_deferred_play_message(
                    ctx,
                    command,
                    public_defer,
                    MSG_JOIN_VOICE_FIRST,
                    PlayReplyOutcome::Failure,
                    EphemeralReplyCleanup::Keep,
                    &self.startup,
                )
                .await?;
                return Ok(());
            }
        }
        let joined_now = match self
            .runtime
            .ensure_joined(guild_key, user_channel_key)
            .await
        {
            Ok(joined) => joined,
            Err(error) => {
                let safe_error = sanitize_log_message(&error.to_string());
                append_debug_log(format!("discord: ensure_joined failed: {safe_error}"));
                respond_to_deferred_play_message(
                    ctx,
                    command,
                    public_defer,
                    "接続に失敗しました。しばらくしてから再試行してください。",
                    PlayReplyOutcome::Failure,
                    EphemeralReplyCleanup::Keep,
                    &self.startup,
                )
                .await?;
                return Ok(());
            }
        };
        self.active_voice_channels
            .insert(guild_key, user_channel_key);
        let bot_user_id = UserKey::new(ctx.cache.current_user().id.get());
        let guild_cache_available = ctx.cache.guild(guild_id).is_some();
        let voice_decision = self.control.bootstrap_voice_state(
            guild_key,
            user_channel_key,
            self.guild_voice_snapshot(ctx, guild_id, bot_user_id),
        );
        if guild_cache_available && voice_decision == VoiceUpdateDecision::DisconnectAlone {
            self.active_voice_channels.remove(&guild_key);
            self.record_active_voice_counts();
            self.reset_disconnected_guild(ctx, guild_id, guild_key)
                .await;
            respond_to_deferred_play_message(
                ctx,
                command,
                public_defer,
                MSG_JOIN_ACTIVE_VOICE,
                PlayReplyOutcome::Failure,
                EphemeralReplyCleanup::Keep,
                &self.startup,
            )
            .await?;
            return Ok(());
        }
        // The connection and voice index are committed now, so later requests can validate their
        // channel while this request resolves and queues media.
        drop(_voice_operation);

        let requested_by = UserKey::new(command.user.id.get());
        let mut outcomes = Vec::new();
        for source in sources {
            match self
                .control
                .play_as(guild_key, &source.url, requested_by)
                .await
            {
                Ok(outcome) => outcomes.push(outcome),
                Err(error) => {
                    failure_count += 1;
                    let failure_kind = self.control.playback_failure_kind(&error);
                    if failure_kind == Some(PlaybackFailureKind::AttachmentUnavailable) {
                        expired_count += 1;
                    }
                    let failure = playback_failure_message(failure_kind);
                    last_failure_message = Some(failure.to_owned());
                    if source.is_attachment {
                        warn!(
                            guild_id = guild_id.get(),
                            guild_name = guild_name.as_str(),
                            user_id = command.user.id.get(),
                            failure_kind = ?failure_kind,
                            "attachment play source request failed"
                        );
                    } else {
                        let safe_error = sanitize_log_message(&error.to_string());
                        error!(
                            guild_id = guild_id.get(),
                            guild_name = guild_name.as_str(),
                            user_id = command.user.id.get(),
                            source = summarize_url_for_logs(&source.url),
                            error = safe_error.as_str(),
                            "play request failed"
                        );
                    }
                }
            }
        }

        if outcomes.is_empty() {
            if joined_now && !self.control.has_current_track(guild_key) {
                self.active_voice_channels.remove(&guild_key);
                self.record_active_voice_counts();
                self.reset_disconnected_guild(ctx, guild_id, guild_key)
                    .await;
            }
            let message = batch.map_or_else(
                || {
                    last_failure_message
                        .as_deref()
                        .unwrap_or("再生できる音源を確認できませんでした。")
                        .to_owned()
                },
                |batch| {
                    if batch.single_playable_attachment {
                        last_failure_message
                            .as_deref()
                            .unwrap_or("再生できる音源を確認できませんでした。")
                            .to_owned()
                    } else {
                        message_play_summary(0, failure_count, batch.omitted_count, expired_count)
                    }
                },
            );
            respond_to_deferred_play_message(
                ctx,
                command,
                public_defer,
                &message,
                PlayReplyOutcome::Failure,
                EphemeralReplyCleanup::Keep,
                &self.startup,
            )
            .await?;
            return Ok(());
        }

        self.notification_channels
            .insert(guild_key, command.channel_id);
        self.control.notify_state_update(guild_key);
        let last_outcome = outcomes.last().expect("successful play outcome");
        let update_notice_lock = self
            .update_notice_locks
            .entry(guild_key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .value()
            .clone();
        let _update_notice_guard = update_notice_lock.lock().await;
        let update_summary_sent = self
            .send_update_summary_if_needed(ctx, command, guild_key)
            .await;
        let mut original_defer_deleted = false;
        let publish_public_defer = if update_summary_sent && public_defer {
            match command.delete_response(&ctx.http).await {
                Ok(()) => original_defer_deleted = true,
                Err(error) => {
                    original_defer_deleted = true;
                    if let Err(retry_error) = command.delete_response(&ctx.http).await {
                        warn!(
                            guild_id = guild_id.get(),
                            first_error = %sanitize_log_message(&error.to_string()),
                            retry_error = %sanitize_log_message(&retry_error.to_string()),
                            "failed to remove public play defer before update panel"
                        );
                    }
                }
            }
            false
        } else {
            public_defer
        };
        let safe_canonical_key = sanitize_log_message(last_outcome.request.canonical_key.as_ref());
        let (safe_title, safe_artist) = if last_outcome.request.provider_id.as_ref() == "discord" {
            (String::new(), String::new())
        } else {
            (
                sanitize_log_message(last_outcome.request.metadata.title.as_ref()),
                sanitize_log_message(last_outcome.request.metadata.author.as_ref()),
            )
        };
        if batch.is_some() {
            info!(
                guild_id = guild_id.get(),
                guild_name = guild_name.as_str(),
                user_id = command.user.id.get(),
                added = outcomes.len(),
                "message play request resolved successfully"
            );
        } else {
            append_debug_log(format!(
                "discord: control.play ok guild_id={} guild={} user_id={} provider={} key={} now_playing={}",
                guild_key.get(),
                guild_name,
                command.user.id.get(),
                last_outcome.request.provider_id.as_ref(),
                safe_canonical_key,
                last_outcome.now_playing
            ));
            info!(
                guild_id = guild_id.get(),
                guild_name = guild_name.as_str(),
                user_id = command.user.id.get(),
                provider_id = last_outcome.request.provider_id.as_ref(),
                canonical_key = safe_canonical_key.as_str(),
                title = safe_title.as_str(),
                artist = safe_artist.as_str(),
                now_playing = last_outcome.now_playing,
                "play request resolved successfully"
            );
        }

        let private_reply = batch.and_then(|batch| {
            batch_private_reply(
                outcomes.len(),
                failure_count,
                batch.omitted_count,
                expired_count,
            )
        });
        let private_reply_outcome = batch.and_then(|batch| {
            (failure_count > 0 || batch.omitted_count > 0)
                .then(|| batch_reply_outcome(outcomes.len(), failure_count, batch.omitted_count))
        });
        let avatar_source = command
            .user
            .avatar
            .as_ref()
            .map_or(AvatarRequestSource::Default, |hash| {
                AvatarRequestSource::Hash(hash.to_string())
            });
        let panel_result = self
            .publish_or_reply_player_panel(
                ctx,
                command,
                guild_key,
                PlayPanelRequest {
                    request: &last_outcome.request,
                    public_defer: publish_public_defer,
                    reported_now_playing: outcomes.len() == 1 && last_outcome.now_playing,
                    private_reply,
                    private_reply_outcome,
                    original_defer_deleted,
                    update_summary_sent,
                },
            )
            .await;
        drop(_update_notice_guard);
        self.schedule_avatar_emoji_request(ctx, requested_by, avatar_source);
        if let Err(error) = panel_result {
            error!(
                guild_id = guild_id.get(),
                request_id = last_outcome.request.request_id.get(),
                error = %sanitize_log_message(&error.to_string()),
                "failed to respond to play request"
            );
        }
        self.refresh_mode_nickname(ctx, guild_id, guild_key, None, None, None)
            .await;
        Ok(())
    }

    async fn handle_component(
        &self,
        ctx: &Context,
        component: &ComponentInteraction,
    ) -> serenity::Result<()> {
        let interaction_started = Instant::now();
        let Some(guild_id) = component.guild_id else {
            return Ok(());
        };
        let guild_key = GuildKey::new(guild_id.get());

        let Some(action) = component_action(&component.data.custom_id) else {
            return Ok(());
        };
        let actor_channel = self
            .user_voice_channel(ctx, guild_id, component.user.id)
            .map(|channel_id| ChannelKey::new(channel_id.get()));

        // A component interaction has a short acknowledgement deadline.  The
        // control operation may wait on per-guild playback state, so acknowledge
        // before taking that lock or performing any follow-up HTTP work.
        component.defer(&ctx.http).await?;
        operational_metrics().observe_interaction_ack(interaction_started.elapsed());

        let outcome = self
            .control
            .handle_component(guild_key, actor_channel, action)
            .await;
        self.control.notify_state_update(guild_key);

        let mode_update = match &outcome {
            ComponentOutcome::Skip { .. } => Some((None, Some(false), None)),
            ComponentOutcome::Loop { enabled } => Some((None, Some(*enabled), None)),
            ComponentOutcome::Shuffle { enabled } => Some((Some(*enabled), None, None)),
            ComponentOutcome::AutoMix { enabled } => Some((None, None, Some(*enabled))),
            _ => None,
        };
        if let Some((shuffle_override, looping_override, automix_override)) = mode_update {
            let gateway = self.clone();
            let ctx = ctx.clone();
            tokio::spawn(async move {
                gateway
                    .refresh_mode_nickname(
                        &ctx,
                        guild_id,
                        guild_key,
                        shuffle_override,
                        looping_override,
                        automix_override,
                    )
                    .await;
            });
        }

        match outcome {
            ComponentOutcome::Skip { .. } => {}
            ComponentOutcome::Loop { .. } => {}
            ComponentOutcome::Shuffle { .. } => {}
            ComponentOutcome::AutoMix { .. } => {}
            ComponentOutcome::QueuePreview(preview) => {
                component
                    .create_followup(
                        &ctx.http,
                        CreateInteractionResponseFollowup::new()
                            .flags(MessageFlags::EPHEMERAL)
                            .allowed_mentions(CreateAllowedMentions::new())
                            .embed(queue_embed(&preview)),
                    )
                    .await?;
            }
            ComponentOutcome::QueueEmpty => {
                component
                    .create_followup(
                        &ctx.http,
                        CreateInteractionResponseFollowup::new()
                            .flags(MessageFlags::EPHEMERAL)
                            .allowed_mentions(CreateAllowedMentions::new())
                            .embed(error_embed(MSG_QUEUE_EMPTY)),
                    )
                    .await?;
            }
            ComponentOutcome::NoTrackPlaying => {
                component
                    .create_followup(
                        &ctx.http,
                        CreateInteractionResponseFollowup::new()
                            .flags(MessageFlags::EPHEMERAL)
                            .allowed_mentions(CreateAllowedMentions::new())
                            .embed(error_embed(MSG_NO_TRACK_PLAYING)),
                    )
                    .await?;
            }
            ComponentOutcome::VoiceChannelRequired => {
                component
                    .create_followup(
                        &ctx.http,
                        CreateInteractionResponseFollowup::new()
                            .flags(MessageFlags::EPHEMERAL)
                            .allowed_mentions(CreateAllowedMentions::new())
                            .embed(error_embed(MSG_JOIN_ACTIVE_VOICE)),
                    )
                    .await?;
            }
        }

        Ok(())
    }

    fn user_voice_channel(
        &self,
        ctx: &Context,
        guild_id: serenity::all::GuildId,
        user_id: serenity::all::UserId,
    ) -> Option<ChannelId> {
        let guild = ctx.cache.guild(guild_id)?;
        guild.voice_states.get(&user_id)?.channel_id
    }

    fn guild_voice_snapshot(
        &self,
        ctx: &Context,
        guild_id: serenity::all::GuildId,
        bot_user_id: UserKey,
    ) -> Vec<VoicePeerSnapshot> {
        Self::guild_voice_snapshot_from_cache(&ctx.cache, guild_id, bot_user_id)
    }

    fn guild_voice_snapshot_from_cache(
        cache: &Cache,
        guild_id: serenity::all::GuildId,
        bot_user_id: UserKey,
    ) -> Vec<VoicePeerSnapshot> {
        let Some(guild) = cache.guild(guild_id) else {
            return Vec::new();
        };

        guild
            .voice_states
            .iter()
            .filter_map(|(user_id, state)| {
                let user_key = UserKey::new(user_id.get());
                if user_key == bot_user_id {
                    return None;
                }

                state.channel_id.map(|channel_id| VoicePeerSnapshot {
                    user_id: user_key,
                    channel_id: ChannelKey::new(channel_id.get()),
                    is_bot: state
                        .member
                        .as_ref()
                        .map(|member| member.user.bot)
                        .or_else(|| cache.user(*user_id).map(|user| user.bot))
                        .unwrap_or(false),
                    is_deafened: state.deaf || state.self_deaf,
                })
            })
            .collect()
    }
}

fn render_mode_nickname(base: &str, state: ModeNicknameState) -> String {
    let clean_base = base
        .replace(MODE_NICKNAME_LOOP, "")
        .replace(MODE_NICKNAME_SHUFFLE, "")
        .replace(MODE_NICKNAME_AUTOMIX, "")
        .trim()
        .to_owned();
    let mut indicators = Vec::with_capacity(3);
    if state.looping {
        indicators.push(MODE_NICKNAME_LOOP);
    }
    if state.shuffle && !state.looping {
        indicators.push(MODE_NICKNAME_SHUFFLE);
    }
    if state.automix {
        indicators.push(MODE_NICKNAME_AUTOMIX);
    }
    if indicators.is_empty() {
        return clean_base
            .chars()
            .take(DISCORD_NICKNAME_MAX_CHARS)
            .collect();
    }

    let suffix = indicators.join("");
    let base_limit = DISCORD_NICKNAME_MAX_CHARS.saturating_sub(suffix.chars().count());
    let truncated_base = clean_base.chars().take(base_limit).collect::<String>();
    format!("{truncated_base}{suffix}")
}

impl<P> DiscordGateway<P, SongbirdRuntime>
where
    P: PlaybackService,
{
    pub async fn build_songbird_client(
        discord_token: impl Into<String>,
        control: ControlService<P>,
        runtime: SongbirdRuntime,
        songbird: Arc<Songbird>,
    ) -> Result<Client, Box<dyn std::error::Error + Send + Sync>> {
        let handler = Self::new(control, runtime);
        let intents = serenity::all::GatewayIntents::GUILDS
            | serenity::all::GatewayIntents::GUILD_VOICE_STATES;

        let client = Client::builder(discord_token.into(), intents)
            .cache_settings(recommended_cache_settings())
            .event_handler(handler)
            .register_songbird_with(songbird)
            .await?;

        Ok(client)
    }
}

#[async_trait]
impl<P, R> EventHandler for DiscordGateway<P, R>
where
    P: PlaybackService,
    R: VoiceGatewayRuntime,
{
    async fn ready(&self, ctx: Context, ready: Ready) {
        append_debug_log("discord: ready event received");
        operational_metrics().record_gateway_ready();
        operational_metrics().set_active_guilds(self.active_voice_channels.len());
        operational_metrics().set_active_voice_sessions(self.active_voice_channels.len());
        update_version_activity(&ctx, &self.startup, true);
        self.update_notes
            .initialize_ready(ready.guilds.iter().map(|guild| guild.id.get()))
            .await;
        self.start_mode_nickname_updates(&ctx).await;
        self.start_player_panel_updates(&ctx).await;
        self.start_playback_notice_updates(&ctx).await;
        self.start_history_panel_updates(&ctx).await;
        self.schedule_avatar_emoji_load(&ctx);
        self.start_avatar_emoji_cleanup_task(&ctx);
        if self.startup.boot_tasks_done.swap(true, Ordering::AcqRel) {
            info!("Gateway ready received again; skipping boot-only tasks");
            return;
        }

        info!(guild_count = ready.guilds.len(), "Bot is ready");

        for guild in &ready.guilds {
            self.control
                .notify_state_update(GuildKey::new(guild.id.get()));
        }

        self.restore_voice_connections(&ctx).await;
        self.startup.restore_finished.store(true, Ordering::Release);

        if let Err(error) = ensure_global_commands(&ctx).await {
            error!(error = %error, "failed to synchronize slash commands");
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        append_debug_log(format!(
            "discord: interaction_create kind={:?}",
            interaction.kind()
        ));
        match interaction {
            Interaction::Command(command)
                if command.data.kind == CommandType::ChatInput
                    && command.data.name == PLAY_COMMAND_NAME =>
            {
                if let Err(error) = self.handle_play(&ctx, &command).await {
                    error!(error = %error, "play command failed");
                }
            }
            Interaction::Command(command)
                if command.data.kind == CommandType::Message
                    && command.data.name == MESSAGE_PLAY_COMMAND_NAME =>
            {
                if let Err(error) = self.handle_message_play(&ctx, &command).await {
                    error!(error = %error, "message play command failed");
                }
            }
            Interaction::Component(component) => {
                if let Err(error) = self.handle_component(&ctx, &component).await {
                    error!(error = %error, "component interaction failed");
                }
            }
            _ => {}
        }
    }

    async fn guild_create(&self, ctx: Context, guild: Guild, is_new: Option<bool>) {
        if is_new == Some(true) {
            self.update_notes.record_new_guild(guild.id.get()).await;
        }
        update_version_activity(&ctx, &self.startup, false);
    }

    async fn guild_delete(&self, ctx: Context, incomplete: UnavailableGuild, _full: Option<Guild>) {
        let guild_key = GuildKey::new(incomplete.id.get());
        if guild_delete_is_removal(incomplete.unavailable) {
            self.player_panels.remove_idle(guild_key);
            self.update_notice_locks.remove(&guild_key);
            self.update_notes.remove_guild(incomplete.id.get()).await;
        }
        update_version_activity(&ctx, &self.startup, false);
    }

    async fn voice_state_update(&self, ctx: Context, _old: Option<VoiceState>, new: VoiceState) {
        let Some(guild_id) = new.guild_id else {
            return;
        };
        let guild_key = GuildKey::new(guild_id.get());
        let user_id = UserKey::new(new.user_id.get());
        let new_channel = new
            .channel_id
            .map(|channel_id| ChannelKey::new(channel_id.get()));
        let bot_user_id = UserKey::new(ctx.cache.current_user().id.get());
        if user_id == bot_user_id {
            if let Err(error) = self
                .runtime
                .handle_gateway_event(VoiceGatewayEvent::StateUpdate(VoiceGatewayStateUpdate {
                    guild_id: guild_key,
                    user_id,
                    channel_id: new_channel,
                    session_id: new.session_id.clone(),
                }))
                .await
            {
                error!(
                    guild_id = guild_key.get(),
                    user_id = user_id.get(),
                    error = %error,
                    "failed to forward voice state update to runtime"
                );
            }
            self.control
                .update_bot_voice_channel(guild_key, new_channel);
            match new_channel {
                Some(channel_id) => {
                    self.active_voice_channels.insert(guild_key, channel_id);
                    self.record_active_voice_counts();
                }
                None => {
                    self.active_voice_channels.remove(&guild_key);
                    self.record_active_voice_counts();
                    self.notification_channels.remove(&guild_key);
                    self.reset_disconnected_guild(&ctx, guild_id, guild_key)
                        .await;
                }
            }
            return;
        }

        let active_channel = self
            .active_voice_channels
            .get(&guild_key)
            .map(|channel_id| *channel_id.value());
        let Some(active_channel) = active_channel else {
            return;
        };
        if ctx.cache.guild(guild_id).is_none() {
            // An incomplete cache cannot establish that the room is empty.
            return;
        }
        // Serenity runs event handlers asynchronously after updating cache.
        // The event payload may already be stale by the time it arrives, so
        // use the latest cache as the sole source of peer membership.
        let decision = self.control.bootstrap_voice_state(
            guild_key,
            active_channel,
            self.guild_voice_snapshot(&ctx, guild_id, bot_user_id),
        );
        if decision != VoiceUpdateDecision::DisconnectAlone {
            return;
        }

        self.active_voice_channels.remove(&guild_key);
        self.record_active_voice_counts();
        self.notification_channels.remove(&guild_key);
        self.reset_disconnected_guild(&ctx, guild_id, guild_key)
            .await;
    }

    async fn voice_server_update(&self, _ctx: Context, event: VoiceServerUpdateEvent) {
        let Some(guild_id) = event.guild_id else {
            return;
        };
        let guild_key = GuildKey::new(guild_id.get());
        if let Err(error) = self
            .runtime
            .handle_gateway_event(VoiceGatewayEvent::ServerUpdate(VoiceGatewayServerUpdate {
                guild_id: guild_key,
                endpoint: event.endpoint,
                token: event.token,
            }))
            .await
        {
            error!(
                guild_id = guild_key.get(),
                error = %error,
                "failed to forward voice server update to runtime"
            );
        }
    }

    async fn cache_ready(&self, ctx: Context, guilds: Vec<serenity::all::GuildId>) {
        update_version_activity(&ctx, &self.startup, false);
        append_debug_log(format!("discord: cache_ready guild_count={}", guilds.len()));
        info!(guild_count = guilds.len(), "Cache is ready");
    }
}

async fn ensure_global_commands(ctx: &Context) -> serenity::Result<()> {
    let current = Command::get_global_commands(&ctx.http).await?;
    let shapes = current
        .iter()
        .map(|command| ExistingCommandShape {
            id: command.id.get(),
            name: command.name.clone(),
            kind: command.kind,
            definition_matches: if command.name == PLAY_COMMAND_NAME
                && command.kind == CommandType::ChatInput
            {
                matches_play_command(command)
            } else if command.name == MESSAGE_PLAY_COMMAND_NAME
                && command.kind == CommandType::Message
            {
                matches_message_play_command(command)
            } else {
                false
            },
        })
        .collect::<Vec<_>>();
    for action in command_sync_plan(&shapes) {
        match action {
            CommandSyncAction::Create(KnownCommand::Play) => {
                let _ = Command::create_global_command(&ctx.http, play_command()).await?;
            }
            CommandSyncAction::Edit(KnownCommand::Play, id) => {
                let _ = Command::edit_global_command(
                    &ctx.http,
                    serenity::all::CommandId::new(id),
                    play_command(),
                )
                .await?;
            }
            CommandSyncAction::Create(KnownCommand::MessagePlay) => {
                let _ = Command::create_global_command(&ctx.http, message_play_command()).await?;
            }
            CommandSyncAction::Edit(KnownCommand::MessagePlay, id) => {
                let _ = Command::edit_global_command(
                    &ctx.http,
                    serenity::all::CommandId::new(id),
                    message_play_command(),
                )
                .await?;
            }
        }
    }
    Ok(())
}

fn matches_play_command(command: &Command) -> bool {
    command.name == PLAY_COMMAND_NAME
        && command.description == PLAY_COMMAND_DESCRIPTION
        && command.kind == serenity::all::CommandType::ChatInput
        && !command.nsfw
        && command.options.len() == 2
        && command
            .options
            .iter()
            .any(|option| option.name == PLAY_COMMAND_URL_OPTION && matches_play_option(option))
        && command
            .options
            .iter()
            .any(|option| option.name == PLAY_COMMAND_FILE_OPTION && matches_file_option(option))
}

fn matches_play_option(option: &serenity::all::CommandOption) -> bool {
    option.name == PLAY_COMMAND_URL_OPTION
        && option.description == "URL"
        && option.kind == CommandOptionType::String
        && !option.required
        && option.choices.is_empty()
        && option.options.is_empty()
        && option.channel_types.is_empty()
        && option.min_value.is_none()
        && option.max_value.is_none()
        && option.min_length == Some(1)
        && option.max_length == Some(PLAY_COMMAND_URL_MAX_LENGTH)
        && !option.autocomplete
}

fn matches_file_option(option: &serenity::all::CommandOption) -> bool {
    option.name == PLAY_COMMAND_FILE_OPTION
        && option.description == "音声・動画ファイル"
        && option.kind == CommandOptionType::Attachment
        && !option.required
        && option.choices.is_empty()
        && option.options.is_empty()
        && option.channel_types.is_empty()
        && option.min_value.is_none()
        && option.max_value.is_none()
        && option.min_length.is_none()
        && option.max_length.is_none()
        && !option.autocomplete
}

fn matches_message_play_command(command: &Command) -> bool {
    command.name == MESSAGE_PLAY_COMMAND_NAME
        && command.description.is_empty()
        && command.kind == CommandType::Message
        && !command.nsfw
        && command.options.is_empty()
}

fn play_command() -> CreateCommand {
    CreateCommand::new(PLAY_COMMAND_NAME)
        .description(PLAY_COMMAND_DESCRIPTION)
        .add_option(
            CreateCommandOption::new(CommandOptionType::String, PLAY_COMMAND_URL_OPTION, "URL")
                .required(false)
                .min_length(1)
                .max_length(PLAY_COMMAND_URL_MAX_LENGTH),
        )
        .add_option(
            CreateCommandOption::new(
                CommandOptionType::Attachment,
                PLAY_COMMAND_FILE_OPTION,
                "音声・動画ファイル",
            )
            .required(false),
        )
}

fn message_play_command() -> CreateCommand {
    CreateCommand::new(MESSAGE_PLAY_COMMAND_NAME).kind(CommandType::Message)
}

fn error_embed(message: &str) -> CreateEmbed {
    CreateEmbed::new()
        .description(message)
        .color(Colour::new(COLOR_ERROR))
}

fn playback_failure_notice_message(notice: &PlaybackNotice) -> String {
    let title = escape_markdown(&display_text(&notice.title, 120));
    if notice.next_track_follows && !notice.looping {
        format!("「{title}」の再生が途中で止まったため、次の曲に進みます。")
    } else {
        format!("「{title}」の再生が途中で止まりました。")
    }
}

fn direct_play_input_error_message(error: DirectPlayInputError) -> &'static str {
    match error {
        DirectPlayInputError::ChooseOne => "url か file のどちらか一方だけ指定してください。",
        DirectPlayInputError::UnsupportedUrl => MSG_UNSUPPORTED_PLAY_SOURCE,
        DirectPlayInputError::UnsupportedFile => {
            "対応している音声・動画ファイルを指定してください。"
        }
        DirectPlayInputError::ExpiredAttachment => {
            "添付ファイルのリンク期限が切れています。ファイルを再投稿してください。"
        }
    }
}

fn message_play_summary(added: usize, failed: usize, omitted: usize, expired: usize) -> String {
    if added == 0 && failed > 0 && failed == expired {
        return playback_failure_message(Some(PlaybackFailureKind::AttachmentUnavailable))
            .to_owned();
    }
    let mut parts = Vec::new();
    if failed > 0 {
        parts.push(format!("{failed}曲は再生できませんでした"));
    }
    if omitted > 0 {
        parts.push(format!("上限のため{omitted}曲は追加されませんでした"));
    }
    let details = parts.join("、");
    if added > 0 {
        if details.is_empty() {
            "キューに追加しました".to_owned()
        } else {
            format!("キューに追加しました。{details}。")
        }
    } else if details.is_empty() {
        "再生できる音源を確認できませんでした。".to_owned()
    } else {
        format!("{details}。")
    }
}

fn batch_private_reply(
    added: usize,
    failed: usize,
    omitted: usize,
    expired: usize,
) -> Option<String> {
    (failed > 0 || omitted > 0).then(|| message_play_summary(added, failed, omitted, expired))
}

fn guild_delete_is_removal(unavailable: bool) -> bool {
    !unavailable
}

fn unix_now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn ordered_bounded_map<T, U, E, F, Fut>(
    items: Vec<(usize, T)>,
    concurrency: usize,
    operation: F,
) -> Vec<(usize, Result<U, E>)>
where
    T: Send + 'static,
    U: Send + 'static,
    E: Send + 'static,
    F: Fn(T) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<U, E>> + Send + 'static,
{
    stream::iter(items.into_iter().map(move |(index, item)| {
        let operation = operation.clone();
        async move { (index, operation(item).await) }
    }))
    .buffered(concurrency.max(1))
    .collect()
    .await
}

fn component_action(custom_id: &str) -> Option<ComponentAction> {
    // This handler remains for old cards already posted in Discord. Their
    // controls are guild-scoped and still target the current playback state.
    let action_id = custom_id
        .split_once(':')
        .map_or(custom_id, |(action_id, _)| action_id);
    match action_id {
        BUTTON_SKIP => Some(ComponentAction::Skip),
        BUTTON_LOOP => Some(ComponentAction::Loop),
        BUTTON_SHUFFLE => Some(ComponentAction::Shuffle),
        BUTTON_AUTOMIX => Some(ComponentAction::AutoMix),
        BUTTON_QUEUE => Some(ComponentAction::Queue {
            limit: QUEUE_PREVIEW_LIMIT,
        }),
        _ => None,
    }
}

fn deferred_play_response(ephemeral: bool) -> CreateInteractionResponse {
    let message = CreateInteractionResponseMessage::new();
    CreateInteractionResponse::Defer(if ephemeral {
        message.ephemeral(true)
    } else {
        message
    })
}

async fn respond_to_deferred_play_message(
    ctx: &Context,
    command: &CommandInteraction,
    public_defer: bool,
    message: &str,
    outcome: PlayReplyOutcome,
    cleanup: EphemeralReplyCleanup,
    startup: &Arc<StartupState>,
) -> serenity::Result<()> {
    if public_defer {
        respond_to_public_play_defer(ctx, command, play_reply_embed(message, outcome)).await
    } else {
        command
            .edit_response(
                &ctx.http,
                EditInteractionResponse::new()
                    .content("")
                    .embed(play_reply_embed(message, outcome))
                    .allowed_mentions(CreateAllowedMentions::new()),
            )
            .await?;
        if cleanup == EphemeralReplyCleanup::DeleteAfterDelay {
            schedule_ephemeral_reply_delete(
                startup.clone(),
                ctx,
                command,
                EphemeralReplyDeleteTarget::Original,
            );
        }
        Ok(())
    }
}

async fn respond_to_ephemeral_play_followup(
    ctx: &Context,
    command: &CommandInteraction,
    message: &str,
    outcome: PlayReplyOutcome,
    cleanup: EphemeralReplyCleanup,
    startup: &Arc<StartupState>,
) -> serenity::Result<()> {
    let response = command
        .create_followup(
            &ctx.http,
            CreateInteractionResponseFollowup::new()
                .flags(MessageFlags::EPHEMERAL)
                .allowed_mentions(CreateAllowedMentions::new())
                .embed(play_reply_embed(message, outcome)),
        )
        .await?;
    if cleanup == EphemeralReplyCleanup::DeleteAfterDelay {
        schedule_ephemeral_reply_delete(
            startup.clone(),
            ctx,
            command,
            EphemeralReplyDeleteTarget::Followup(response.id),
        );
    }
    Ok(())
}

fn schedule_ephemeral_reply_delete(
    startup: Arc<StartupState>,
    ctx: &Context,
    command: &CommandInteraction,
    target: EphemeralReplyDeleteTarget,
) {
    if startup.shutting_down.load(Ordering::Acquire) {
        return;
    }
    let ctx = ctx.clone();
    let command = command.clone();
    tokio::spawn(async move {
        tokio::time::sleep(EPHEMERAL_SUCCESS_REPLY_DELETE_DELAY).await;
        if startup.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let result = match target {
            EphemeralReplyDeleteTarget::Original => command.delete_response(&ctx.http).await,
            EphemeralReplyDeleteTarget::Followup(message_id) => {
                command.delete_followup(&ctx.http, message_id).await
            }
        };
        if let Err(error) = result {
            if is_unknown_message(&error) {
                debug!("ephemeral successful play reply was already deleted");
            } else {
                warn!(
                    error = %sanitize_log_message(&error.to_string()),
                    "failed to delete ephemeral successful play reply"
                );
            }
        }
    });
}

async fn clear_public_play_defer(
    ctx: &Context,
    command: &CommandInteraction,
) -> serenity::Result<bool> {
    if let Err(error) = command
        .edit_response(
            &ctx.http,
            EditInteractionResponse::new()
                .content(SILENT_PLAY_ACK)
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await
    {
        let safe_error = sanitize_log_message(&error.to_string());
        error!(
            error = safe_error.as_str(),
            "failed to clear public deferred play response before private reply"
        );
        if let Err(delete_error) = command.delete_response(&ctx.http).await {
            let safe_delete_error = sanitize_log_message(&delete_error.to_string());
            error!(
                error = safe_delete_error.as_str(),
                "failed to remove public deferred play response before private reply"
            );
            return Err(delete_error);
        }
        return Ok(true);
    }
    Ok(false)
}

async fn respond_to_public_play_defer(
    ctx: &Context,
    command: &CommandInteraction,
    embed: CreateEmbed,
) -> serenity::Result<()> {
    let original_deleted = clear_public_play_defer(ctx, command).await?;
    let followup_result = command
        .create_followup(
            &ctx.http,
            CreateInteractionResponseFollowup::new()
                .flags(MessageFlags::EPHEMERAL)
                .allowed_mentions(CreateAllowedMentions::new())
                .embed(embed),
        )
        .await;

    if !original_deleted && let Err(error) = command.delete_response(&ctx.http).await {
        let safe_error = sanitize_log_message(&error.to_string());
        warn!(
            error = safe_error.as_str(),
            "failed to remove public deferred play response after private error"
        );
    }

    followup_result.map(|_| ())
}

async fn respond_to_public_play_defer_content(
    ctx: &Context,
    command: &CommandInteraction,
    content: &str,
    outcome: PlayReplyOutcome,
    cleanup: EphemeralReplyCleanup,
    startup: &Arc<StartupState>,
) -> serenity::Result<()> {
    let original_deleted = clear_public_play_defer(ctx, command).await?;
    let followup_result = command
        .create_followup(
            &ctx.http,
            CreateInteractionResponseFollowup::new()
                .flags(MessageFlags::EPHEMERAL)
                .allowed_mentions(CreateAllowedMentions::new())
                .embed(play_reply_embed(content, outcome)),
        )
        .await;
    if !original_deleted && let Err(error) = command.delete_response(&ctx.http).await {
        warn!(
            error = %sanitize_log_message(&error.to_string()),
            "failed to remove raced public play response after private reply"
        );
    }
    let followup = followup_result?;
    if cleanup == EphemeralReplyCleanup::DeleteAfterDelay {
        schedule_ephemeral_reply_delete(
            startup.clone(),
            ctx,
            command,
            EphemeralReplyDeleteTarget::Followup(followup.id),
        );
    }
    Ok(())
}

async fn respond_to_deleted_public_play_defer_content(
    ctx: &Context,
    command: &CommandInteraction,
    content: &str,
    outcome: PlayReplyOutcome,
    cleanup: EphemeralReplyCleanup,
    startup: &Arc<StartupState>,
) -> serenity::Result<()> {
    let _ = command.delete_response(&ctx.http).await;
    let followup = command
        .create_followup(
            &ctx.http,
            CreateInteractionResponseFollowup::new()
                .flags(MessageFlags::EPHEMERAL)
                .allowed_mentions(CreateAllowedMentions::new())
                .embed(play_reply_embed(content, outcome)),
        )
        .await?;
    if cleanup == EphemeralReplyCleanup::DeleteAfterDelay {
        schedule_ephemeral_reply_delete(
            startup.clone(),
            ctx,
            command,
            EphemeralReplyDeleteTarget::Followup(followup.id),
        );
    }
    Ok(())
}

fn queue_embed(preview: &QueuePreview) -> CreateEmbed {
    let mut embed = CreateEmbed::new()
        .title("📜 Playlist")
        .color(Colour::new(COLOR_INFO));

    if let Some(current) = preview.current() {
        embed = embed.field(
            "Now playing",
            truncate_embed_text(current.metadata.title.as_ref(), EMBED_FIELD_LIMIT),
            false,
        );
    }

    if !preview.upcoming().is_empty() {
        embed = embed.field("Next Up", queue_lines(preview), false);
    }

    embed
}

fn queue_lines(preview: &QueuePreview) -> String {
    let mut lines = String::new();
    let overflow_suffix = if preview.total_queued() > preview.upcoming().len() {
        format!(
            "\n...and {} more songs",
            preview.total_queued() - preview.upcoming().len()
        )
    } else {
        String::new()
    };
    let budget = EMBED_FIELD_LIMIT.saturating_sub(overflow_suffix.len());

    for (index, track) in preview.upcoming().iter().enumerate() {
        let line = format!(
            "{}. {}\n",
            index + 1,
            truncate_embed_text(track.metadata.title.as_ref(), EMBED_TITLE_LIMIT)
        );
        if lines.len().saturating_add(line.len()) > budget {
            break;
        }
        lines.push_str(&line);
    }

    if !overflow_suffix.is_empty() {
        lines.push_str(&overflow_suffix);
    }

    lines
}

fn truncate_embed_text(text: &str, max_len: usize) -> String {
    let text = sanitize_display_text(text);
    if text.chars().count() <= max_len {
        return text;
    }

    let keep = max_len.saturating_sub(3);
    let mut out = String::with_capacity(max_len);
    for (index, ch) in text.chars().enumerate() {
        if index >= keep {
            break;
        }
        out.push(ch);
    }
    out.push_str("...");
    out
}

fn sanitize_display_text(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_control() && ch != '\n' && ch != '\t' {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use super::{
        BOT_BASE_NICKNAME, BUILD_VERSION, COLOR_ERROR, COLOR_INFO, DISCORD_NICKNAME_MAX_CHARS,
        EMBED_FIELD_LIMIT, EPHEMERAL_SUCCESS_REPLY_DELETE_DELAY, EphemeralReplyCleanup,
        MESSAGE_PLAY_COMMAND_NAME, ModeNicknameState, PLAY_COMMAND_FILE_OPTION,
        PLAY_COMMAND_URL_OPTION, PanelFinalizationDecision, PlayReplyOutcome, batch_private_reply,
        batch_reply_outcome, component_action, deferred_play_response, ephemeral_reply_cleanup,
        guild_delete_is_removal, matches_file_option, matches_message_play_command,
        matches_play_option, message_play_command, message_play_summary, ordered_bounded_map,
        panel_finalization_decision, play_command, play_reply_embed, playback_failure_message,
        playback_failure_notice_message, queue_addition_reply, queue_lines, render_mode_nickname,
        reply_title, should_send_version_activity, truncate_embed_text, update_notice_message,
        version_activity,
    };
    use serenity::all::{
        ActivityType, Command, CreateAllowedMentions, CreateInteractionResponseMessage,
        CreateMessage, MessageFlags,
    };
    use wotoha_contracts::{GuildKey, PlaybackFailureKind, PlaybackNotice};
    use wotoha_control::ComponentAction;
    use wotoha_core::{
        GuildPlayerState, PreparedSource, TrackMetadata, TrackRequest,
        ui::{BUTTON_AUTOMIX, BUTTON_LOOP, BUTTON_QUEUE, BUTTON_SHUFFLE, BUTTON_SKIP},
    };

    #[test]
    fn offline_twitch_has_a_dedicated_japanese_message() {
        assert_eq!(
            playback_failure_message(Some(PlaybackFailureKind::NotLive)),
            "このチャンネルは現在配信していません。"
        );
    }

    #[test]
    fn only_success_only_private_play_replies_are_auto_deleted() {
        assert_eq!(
            ephemeral_reply_cleanup(false),
            EphemeralReplyCleanup::DeleteAfterDelay
        );
        assert_eq!(ephemeral_reply_cleanup(true), EphemeralReplyCleanup::Keep);
        assert_eq!(
            EPHEMERAL_SUCCESS_REPLY_DELETE_DELAY,
            std::time::Duration::from_secs(5)
        );
    }

    #[test]
    fn truncate_embed_text_enforces_limit() {
        let output = truncate_embed_text(&"a".repeat(300), 32);
        assert!(output.chars().count() <= 32);
        assert!(output.ends_with("..."));
    }

    #[tokio::test]
    async fn attachment_preflight_keeps_batch_order_while_bounded() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let active_for_operation = active.clone();
        let peak_for_operation = peak.clone();
        let results = ordered_bounded_map(vec![(0, 30_u64), (1, 5), (2, 15)], 2, move |delay| {
            let active = active_for_operation.clone();
            let peak = peak_for_operation.clone();
            async move {
                let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now_active, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(delay)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok::<_, ()>(delay)
            }
        })
        .await;
        assert_eq!(results, vec![(0, Ok(30)), (1, Ok(5)), (2, Ok(15))]);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn old_queue_cards_keep_a_bounded_queue_handler() {
        let mut state = GuildPlayerState::default();
        state.enqueue(track("current".to_owned(), 0));
        for index in 1..20 {
            state.enqueue(track(format!("track {}", "x".repeat(180)), index));
        }

        let lines = queue_lines(&state.queue_preview(20));
        assert!(lines.len() <= EMBED_FIELD_LIMIT);
        assert!(matches!(
            component_action(BUTTON_QUEUE),
            Some(ComponentAction::Queue { .. })
        ));
    }

    #[test]
    fn old_card_control_ids_still_route_to_current_guild_actions() {
        for (custom_id, expected) in [
            (BUTTON_SKIP, ComponentAction::Skip),
            (BUTTON_LOOP, ComponentAction::Loop),
            (BUTTON_SHUFFLE, ComponentAction::Shuffle),
            (BUTTON_AUTOMIX, ComponentAction::AutoMix),
        ] {
            assert_eq!(component_action(custom_id), Some(expected));
            assert_eq!(
                component_action(&format!("{custom_id}:old-request")),
                Some(expected)
            );
        }
    }

    #[test]
    fn version_activity_contains_build_version() {
        let version = BUILD_VERSION.strip_prefix('v').unwrap_or(BUILD_VERSION);
        let activity = version_activity(42);
        assert_eq!(activity.kind, ActivityType::Playing);
        assert_eq!(activity.name, format!("v{version} | in 42 servers"));
    }

    #[test]
    fn update_summary_message_allows_only_the_here_mention_when_permitted() {
        let permitted = serde_json::to_value(update_notice_message("Summary", true)).unwrap();
        assert_eq!(permitted["content"], "@here\nSummary");
        assert!(permitted["embeds"].as_array().is_none_or(Vec::is_empty));
        assert_eq!(
            permitted["allowed_mentions"]["parse"],
            serde_json::json!(["everyone"])
        );
        assert!(
            permitted["allowed_mentions"]["users"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            permitted["allowed_mentions"]["roles"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let ordinary = serde_json::to_value(update_notice_message("Summary", false)).unwrap();
        assert_eq!(ordinary["content"], "Summary");
        assert!(ordinary["embeds"].as_array().is_none_or(Vec::is_empty));
        assert!(
            ordinary["allowed_mentions"]["parse"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            ordinary["allowed_mentions"]["users"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            ordinary["allowed_mentions"]["roles"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn play_reply_payloads_use_outcome_colors_and_embed_descriptions() {
        for (outcome, description, color) in [
            (
                PlayReplyOutcome::Success,
                "「Track」を再生中です",
                COLOR_INFO,
            ),
            (
                PlayReplyOutcome::PartialFailure,
                "キューに追加しました。1曲は再生できませんでした。",
                COLOR_ERROR,
            ),
            (
                PlayReplyOutcome::Failure,
                "再生できる音源を確認できませんでした。",
                COLOR_ERROR,
            ),
            (
                PlayReplyOutcome::LimitOnly,
                "キューに追加しました。上限のため1曲は追加されませんでした。",
                COLOR_INFO,
            ),
        ] {
            let payload = serde_json::to_value(
                CreateInteractionResponseMessage::new()
                    .ephemeral(true)
                    .allowed_mentions(CreateAllowedMentions::new())
                    .embed(play_reply_embed(description, outcome)),
            )
            .unwrap();
            assert_eq!(payload["embeds"][0]["description"], description);
            assert_eq!(payload["embeds"][0]["color"], color);
            assert!(
                payload
                    .get("content")
                    .is_none_or(|content| content.is_null())
            );
            assert_eq!(payload["flags"], MessageFlags::EPHEMERAL.bits());
            assert!(
                payload["allowed_mentions"]["parse"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn batch_reply_color_is_selected_from_counts() {
        assert_eq!(batch_reply_outcome(2, 0, 0), PlayReplyOutcome::Success);
        assert_eq!(
            batch_reply_outcome(2, 1, 0),
            PlayReplyOutcome::PartialFailure
        );
        assert_eq!(batch_reply_outcome(0, 2, 1), PlayReplyOutcome::Failure);
        assert_eq!(batch_reply_outcome(2, 0, 1), PlayReplyOutcome::LimitOnly);
    }

    #[test]
    fn file_menu_reply_uses_generic_queue_text_and_counts_only_failures() {
        assert_eq!(message_play_summary(1, 0, 0, 0), "キューに追加しました");
        assert_eq!(
            message_play_summary(3, 1, 0, 0),
            "キューに追加しました。1曲は再生できませんでした。"
        );
        assert_eq!(
            message_play_summary(2, 1, 2, 1),
            "キューに追加しました。1曲は再生できませんでした、上限のため2曲は追加されませんでした。"
        );
        assert_eq!(
            message_play_summary(0, 2, 0, 2),
            "ファイルのリンクの有効期限が切れたか、ファイルが削除されています。もう一度アップロードしてください。"
        );
        assert_eq!(
            message_play_summary(0, 1, 2, 0),
            "1曲は再生できませんでした、上限のため2曲は追加されませんでした。"
        );
        assert_eq!(batch_private_reply(1, 0, 0, 0), None);
        assert_eq!(batch_private_reply(5, 0, 0, 0), None);
        assert_eq!(
            batch_private_reply(3, 1, 0, 0).as_deref(),
            Some("キューに追加しました。1曲は再生できませんでした。")
        );
    }

    #[test]
    fn status_sends_on_ready_and_only_after_count_changes_otherwise() {
        assert!(should_send_version_activity(None, 4, false));
        assert!(should_send_version_activity(Some(4), 4, true));
        assert!(!should_send_version_activity(Some(4), 4, false));
        assert!(should_send_version_activity(Some(4), 5, false));
        assert!(should_send_version_activity(Some(5), 4, false));
    }

    #[test]
    fn play_defer_is_public_or_ephemeral_as_decided_before_processing() {
        let public = serde_json::to_value(deferred_play_response(false)).unwrap();
        let private = serde_json::to_value(deferred_play_response(true)).unwrap();
        assert_eq!(public["type"], 5);
        assert!(public["data"].get("flags").is_none());
        assert_eq!(private["data"]["flags"], MessageFlags::EPHEMERAL.bits());
    }

    #[test]
    fn play_reply_title_escapes_markdown_and_keeps_truncation_ellipsis() {
        let title = reply_title(&track("*".repeat(140), 0));
        assert!(title.starts_with("\\*"));
        assert!(title.ends_with('…'));
    }

    #[test]
    fn playback_failure_notice_uses_panel_title_rules_and_expected_text() {
        let notice = PlaybackNotice {
            guild_id: GuildKey::new(1),
            title: "*broken*\ntrack".into(),
            next_track_follows: true,
            looping: false,
        };
        assert_eq!(
            playback_failure_notice_message(&notice),
            "「\\*broken\\* track」の再生が途中で止まったため、次の曲に進みます。"
        );
        let no_next = PlaybackNotice {
            next_track_follows: false,
            ..notice.clone()
        };
        assert_eq!(
            playback_failure_notice_message(&no_next),
            "「\\*broken\\* track」の再生が途中で止まりました。"
        );
        let looping = PlaybackNotice {
            next_track_follows: true,
            looping: true,
            ..notice
        };
        assert_eq!(
            playback_failure_notice_message(&looping),
            "「\\*broken\\* track」の再生が途中で止まりました。"
        );
    }

    #[test]
    fn playback_failure_notice_embed_is_red_and_disables_mentions() {
        let message = playback_failure_notice_message(&PlaybackNotice {
            guild_id: GuildKey::new(1),
            title: "@everyone".into(),
            next_track_follows: false,
            looping: false,
        });
        let payload = serde_json::to_value(
            CreateMessage::new()
                .embed(super::error_embed(&message))
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .unwrap();
        assert_eq!(payload["embeds"][0]["color"], COLOR_ERROR);
        assert_eq!(payload["embeds"][0]["description"], message);
        assert!(
            payload["allowed_mentions"]["parse"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn queued_play_reply_is_generic() {
        assert_eq!(queue_addition_reply(), "キューに追加しました");
    }

    #[test]
    fn guild_outage_does_not_count_as_removal() {
        assert!(!guild_delete_is_removal(true));
        assert!(guild_delete_is_removal(false));
    }

    #[test]
    fn panel_finalizer_rechecks_playback_shutdown_and_generation() {
        assert_eq!(
            panel_finalization_decision(false, true, false),
            PanelFinalizationDecision::Finalize
        );
        assert_eq!(
            panel_finalization_decision(false, true, true),
            PanelFinalizationDecision::Refresh
        );
        assert_eq!(
            panel_finalization_decision(true, true, false),
            PanelFinalizationDecision::Skip
        );
        assert_eq!(
            panel_finalization_decision(false, false, false),
            PanelFinalizationDecision::Skip
        );
    }

    #[test]
    fn mode_nickname_reflects_loop_shuffle_and_automix() {
        assert_eq!(
            render_mode_nickname(
                BOT_BASE_NICKNAME,
                ModeNicknameState {
                    looping: true,
                    shuffle: true,
                    automix: false,
                },
            ),
            "音葉🔁"
        );
        assert_eq!(
            render_mode_nickname(
                BOT_BASE_NICKNAME,
                ModeNicknameState {
                    looping: false,
                    shuffle: true,
                    automix: true,
                },
            ),
            "音葉🔀🎧"
        );
        assert_eq!(
            render_mode_nickname(BOT_BASE_NICKNAME, ModeNicknameState::default()),
            "音葉"
        );
    }

    #[test]
    fn mode_nickname_states_render_independently_and_respect_limit() {
        let guild_a = ModeNicknameState {
            looping: true,
            ..ModeNicknameState::default()
        };
        let guild_b = ModeNicknameState {
            shuffle: true,
            ..ModeNicknameState::default()
        };
        assert_eq!(render_mode_nickname(BOT_BASE_NICKNAME, guild_a), "音葉🔁");
        assert_eq!(render_mode_nickname(BOT_BASE_NICKNAME, guild_b), "音葉🔀");

        let base = format!("{} 🔁 🔀 🎧", "音".repeat(DISCORD_NICKNAME_MAX_CHARS));
        let nickname = render_mode_nickname(&base, ModeNicknameState::default());
        assert_eq!(nickname, "音".repeat(DISCORD_NICKNAME_MAX_CHARS));
    }

    #[test]
    fn play_command_declares_bounded_url_option() {
        let value = serde_json::to_value(play_command()).expect("command serializes");
        assert_eq!(value["options"].as_array().unwrap().len(), 2);
        let url = value["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["name"] == PLAY_COMMAND_URL_OPTION)
            .unwrap();
        let file = value["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["name"] == PLAY_COMMAND_FILE_OPTION)
            .unwrap();
        assert_eq!(url["required"], false);
        assert_eq!(url["min_length"], 1);
        assert_eq!(url["max_length"], 2048);
        assert_eq!(file["type"], 11);
        assert_eq!(file["description"], "音声・動画ファイル");
        assert_eq!(file["required"], false);
        let file_option: serenity::all::CommandOption =
            serde_json::from_value(file.clone()).expect("file option deserializes");
        assert!(matches_file_option(&file_option));

        let message = serde_json::to_value(message_play_command()).unwrap();
        assert_eq!(message["name"], MESSAGE_PLAY_COMMAND_NAME);
        assert_eq!(message["type"], 3);
        assert!(message.get("description").is_none());
        assert!(message["options"].as_array().unwrap().is_empty());
    }

    #[test]
    fn command_matcher_rejects_schema_drift() {
        let option = |max_length| {
            serde_json::from_value(serde_json::json!({
                "type": 3,
                "name": "url",
                "name_localizations": null,
                "description": "URL",
                "description_localizations": null,
                "required": false,
                "choices": [],
                "options": [],
                "channel_types": [],
                "min_value": null,
                "max_value": null,
                "min_length": 1,
                "max_length": max_length,
                "autocomplete": false
            }))
            .expect("command option deserializes")
        };

        assert!(matches_play_option(&option(serde_json::json!(2048))));
        assert!(!matches_play_option(&option(serde_json::json!(2047))));
        assert!(!matches_play_option(&option(serde_json::Value::Null)));
    }

    #[test]
    fn message_command_matcher_rejects_definition_drift() {
        let mut command: Command = serde_json::from_value(serde_json::json!({
            "id": "1",
            "type": 3,
            "application_id": "2",
            "guild_id": null,
            "name": MESSAGE_PLAY_COMMAND_NAME,
            "description": "",
            "options": [],
            "default_member_permissions": null,
            "dm_permission": null,
            "nsfw": false,
            "integration_types": [],
            "contexts": null,
            "version": "3",
            "handler": null
        }))
        .expect("message command deserializes");
        assert!(matches_message_play_command(&command));
        command.description = "unexpected".to_owned();
        assert!(!matches_message_play_command(&command));
    }

    fn track(title: String, index: usize) -> TrackRequest {
        TrackRequest::new(
            "test",
            format!("key-{index}"),
            format!("https://example.com/requested/{index}"),
            format!("https://example.com/canonical/{index}"),
            format!("https://example.com/source/{index}"),
            PreparedSource::http(
                format!("https://example.com/stream/{index}"),
                Vec::new(),
                None,
                None,
            ),
            TrackMetadata::new(
                title,
                "author",
                format!("https://example.com/watch/{index}"),
                None,
                None,
            ),
        )
    }
}
