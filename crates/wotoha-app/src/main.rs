mod cloudflare;

use std::{
    collections::HashMap,
    error::Error,
    fmt,
    fs::OpenOptions,
    io::{self, Write},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use serenity::{all::GatewayIntents, async_trait, client::Client};
use songbird::SerenityInit;
use tracing::{info, level_filters::LevelFilter};
use tracing_appender::{non_blocking, non_blocking::WorkerGuard};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use wotoha_contracts::{
    ChannelKey, EnqueueOutcome, FrameScheduledTransitionSupport, GuildKey, NowPlayingSnapshot,
    PlaybackFailureKind, PlaybackId, PlaybackNotice, PlaybackRestartSnapshot, PlaybackService,
    RuntimeEventSink, RuntimeTrackHandle, TrackStartOptions, TransitionArmResult, UserKey,
    VoiceActionAccess, VoiceGatewayEvent, VoiceGatewayRuntime, VoicePeerSnapshot, VoiceRuntime,
    VoiceUpdateDecision,
};
use wotoha_control::ControlService;
use wotoha_core::{
    BotConfig, QueuePreview, TrackRequest, TrackRequestId,
    automix::EqTransition,
    config::{AutoMixPlannerMode, PlaybackConfig},
    debug::{append_debug_log, sanitize_log_message},
    operational_metrics,
};
use wotoha_media::{MediaResolver, YtDlpBackend, resolve_ytdlp_toolchain};
use wotoha_runtime::{
    DiscordGateway, SongbirdRuntime, recommended_cache_settings, reconnect_self_check_read,
    reconnect_self_check_write, reconnect_sidecar_path, self_check_embedded_models,
};
use wotoha_telemetry::{SessionHistory, SessionHistoryConfig, TelemetryRecorder};
use wotoha_voice::PlaybackCoordinator;

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(app_main())
}

async fn app_main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if args.iter().any(|argument| argument == "--version") {
        println!(
            "wotoha {} (commit {})",
            option_env!("WOTOHA_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
            option_env!("WOTOHA_SOURCE_COMMIT").unwrap_or("unknown")
        );
        return Ok(());
    }
    if args.iter().any(|argument| argument == "--self-check") {
        return self_check().await;
    }
    if args
        .first()
        .is_some_and(|argument| argument == "--ytdlp-check")
    {
        let Some(directory) = args.get(1) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--ytdlp-check requires a version directory",
            )
            .into());
        };
        if args.len() != 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--ytdlp-check accepts exactly one version directory",
            )
            .into());
        }
        return ytdlp_check(PathBuf::from(directory)).await;
    }
    let config = BotConfig::load()?;
    let (writer, _log_guard): (BoxMakeWriter, Option<WorkerGuard>) = if config.logging.file_enabled
    {
        std::fs::create_dir_all(&config.logging.directory)?;
        let log_path = config.logging.file_path();
        rotate_runtime_log(&log_path)?;
        let log_file = match OpenOptions::new().create(true).append(true).open(&log_path) {
            Ok(file) => file,
            Err(error) => {
                eprintln!(
                    "wotoha: optional file logging unavailable at {}: {error}; continuing on stdout",
                    log_path.display()
                );
                OpenOptions::new()
                    .write(true)
                    .open(if cfg!(unix) { "/dev/null" } else { "NUL" })?
            }
        };
        let (file_writer, guard) = non_blocking(log_file);
        (
            BoxMakeWriter::new(SanitizingMakeWriter::new(DualMakeWriter::new(
                file_writer,
                std::io::stdout,
            ))),
            Some(guard),
        )
    } else {
        (
            BoxMakeWriter::new(SanitizingMakeWriter::new(std::io::stdout)),
            None,
        )
    };
    let env_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .parse(&config.logging.rust_log)?
        .add_directive("symphonia_format_isomp4=error".parse()?);
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(config.logging.ansi)
        .with_writer(writer)
        .init();
    append_debug_log("main: boot starting");
    append_debug_log("main: config loaded");
    info!(
        build_version = option_env!("WOTOHA_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
        source_commit = option_env!("WOTOHA_SOURCE_COMMIT").unwrap_or("unknown"),
        image_version = std::env::var("WOTOHA_IMAGE_VERSION")
            .ok()
            .as_deref()
            .unwrap_or("unknown"),
        "build identity"
    );
    info!(
        log_dir = %config.logging.directory.display(),
        log_file = %config.logging.file_name,
        log_file_enabled = config.logging.file_enabled,
        log_ansi = config.logging.ansi,
        telemetry_enabled = config.telemetry_enabled,
        default_volume = config.playback.default_volume,
        loudness_normalization_enabled = config.playback.loudness.enabled,
        loudness_target_lufs = config.playback.loudness.target_lufs,
        loudness_max_boost_db = config.playback.loudness.max_boost_db,
        loudness_true_peak_ceiling_dbtp = config.playback.loudness.true_peak_ceiling_dbtp,
        max_queue_len = config.playback.max_queue_len,
        max_pending_enqueues = config.playback.max_pending_enqueues,
        automix_v2_shadow_enabled = config.playback.automix_v2_shadow_enabled,
        automix_planner_mode = ?config.playback.automix_planner_mode,
        "configuration loaded"
    );
    let resolver = MediaResolver::new()?;
    append_debug_log("main: media resolver created");
    let telemetry_path = std::env::var_os("WOTOHA_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/wotoha"))
        .join("telemetry.sqlite3");
    let telemetry = open_telemetry(config.telemetry_enabled, &telemetry_path);
    let session_history = SessionHistoryConfig::from_env().map(|settings| {
        Arc::new(SessionHistory::open(
            settings,
            reconnect_sidecar_path("session-history.json"),
        ))
    });
    let resolver_warmup = resolver.clone();
    let warmup_task = tokio::spawn(async move {
        append_debug_log("main: media provider warmup starting");
        resolver_warmup.warmup_providers().await;
        append_debug_log("main: media provider warmup finished");
    });
    let (playback_runtime, songbird) = SongbirdRuntime::paired()?;
    let v2_analysis_enabled = !matches!(
        config.playback.automix_planner_mode,
        AutoMixPlannerMode::Legacy
    );
    let playback_runtime = playback_runtime.with_v2_shadow_enabled(v2_analysis_enabled);
    let playback_runtime =
        ConfiguredVoiceRuntime::new(playback_runtime, config.playback.default_volume);
    append_debug_log("main: playback runtime created");
    let playback = PlaybackCoordinator::new_with_automix_loudness_and_planner_mode(
        resolver,
        playback_runtime.clone(),
        config.playback.automix.clone(),
        config.playback.loudness.clone(),
        config.playback.automix_planner_mode,
        config.playback.automix_beatmatch,
    );
    let playback = match session_history.as_ref() {
        Some(history) => playback.with_session_history(history.clone()),
        None => playback,
    };
    let playback = match telemetry.as_ref() {
        Some(telemetry) => playback.with_telemetry(telemetry.clone()),
        None => playback,
    };
    let shutdown_playback = playback.clone();
    let state_updates = playback.subscribe_state_updates();
    let mode_nickname_updates = state_updates.resubscribe();
    let player_panel_updates = state_updates.resubscribe();
    let playback = ConfiguredPlayback::new(playback, config.playback.clone());
    let control = ControlService::new(playback);
    let handler = DiscordGateway::new_with_state_updates_and_history(
        control.clone(),
        playback_runtime,
        mode_nickname_updates,
        player_panel_updates,
        session_history,
    );
    let shutdown_handler = handler.clone();
    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
    let mut client = Client::builder(config.discord_token, intents)
        .cache_settings(recommended_cache_settings())
        .event_handler(handler.clone())
        .register_songbird_with(songbird)
        .await?;
    let bridge_task = cloudflare::spawn_if_configured(
        control,
        handler.clone(),
        client.cache.clone(),
        state_updates,
        config.telemetry_enabled,
    );
    let http = client.http.clone();
    let shard_manager = client.shard_manager.clone();
    append_debug_log("main: serenity client built");
    if let Err(error) = warmup_task.await {
        append_debug_log(format!("main: media provider warmup task failed: {error}"));
    }

    append_debug_log("main: starting client");
    let mut gateway_error = None;
    let mut signal_error = None;
    tokio::select! {
        result = client.start() => {
            operational_metrics().record_gateway_disconnected();
            gateway_error = result.err();
        },
        result = shutdown_signal() => {
            if let Err(error) = result {
                signal_error = Some(error);
            } else {
                operational_metrics().record_shutdown_signal();
                append_debug_log("main: shutdown signal received; persisting active sessions");
                if tokio::time::timeout(
                    RESTART_STATE_TIMEOUT,
                    shutdown_handler.persist_restart_state(),
                )
                .await
                .is_err()
                {
                    append_debug_log("main: reconnect state persistence timed out");
                }
                shutdown_playback.shutdown();
                append_debug_log("main: reconnect state persisted; notifying active sessions");
                if tokio::time::timeout(
                    RESTART_NOTIFICATION_TIMEOUT,
                    shutdown_handler.notify_restart(&http),
                )
                .await
                .is_err()
                {
                    append_debug_log("main: restart notifications timed out");
                }
                if tokio::time::timeout(SHARD_SHUTDOWN_TIMEOUT, shard_manager.shutdown_all())
                    .await
                    .is_err()
                {
                    append_debug_log("main: shard shutdown timed out");
                }
            }
        }
    }
    shutdown_playback.shutdown();
    if let Some(task) = bridge_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(error) = signal_error {
        return Err(error.into());
    }
    if let Some(error) = gateway_error {
        return Err(error.into());
    }
    info!(snapshot = ?operational_metrics().snapshot(), "operational metrics snapshot");
    if let Some(telemetry) = &telemetry {
        telemetry.interrupt_all();
    }
    drop(_log_guard);
    append_debug_log("main: client exited");
    Ok(())
}

fn open_telemetry(enabled: bool, path: &std::path::Path) -> Option<TelemetryRecorder> {
    if !enabled {
        info!("playback telemetry disabled");
        return None;
    }

    match TelemetryRecorder::open(path) {
        Ok(recorder) => {
            info!(path = %path.display(), "playback telemetry enabled");
            Some(recorder)
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), error = %error, "playback telemetry unavailable; continuing without telemetry");
            None
        }
    }
}

const MAX_RUNTIME_LOG_BYTES: u64 = 10 * 1024 * 1024;
// Keep the total shutdown path comfortably below Compose's 30 second grace period.
const RESTART_STATE_TIMEOUT: Duration = Duration::from_secs(8);
const RESTART_NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(2);
const SHARD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

fn rotate_runtime_log(path: &std::path::Path) -> io::Result<()> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.len() <= MAX_RUNTIME_LOG_BYTES {
        return Ok(());
    }
    let rotated = path.with_extension("log.1");
    let _ = std::fs::remove_file(&rotated);
    std::fs::rename(path, rotated)
}

async fn self_check() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let data_dir = PathBuf::from(
        std::env::var_os("WOTOHA_DATA_DIR")
            .or_else(|| {
                std::env::var_os("WOTOHA_RECONNECT_STATE_FILE").and_then(|path| {
                    PathBuf::from(path)
                        .parent()
                        .map(|parent| parent.as_os_str().to_owned())
                })
            })
            .unwrap_or_else(|| "/wotoha".into()),
    );
    for relative in ["cache/analysis", "logs", "tools"] {
        std::fs::create_dir_all(data_dir.join(relative))?;
    }
    if let Some(mode) = std::env::var_os("WOTOHA_SELF_CHECK_RECONNECT") {
        match mode.to_string_lossy().as_ref() {
            "write" => reconnect_self_check_write().map_err(io::Error::other)?,
            "read" => reconnect_self_check_read().map_err(io::Error::other)?,
            value => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("WOTOHA_SELF_CHECK_RECONNECT must be write or read, got {value}"),
                )
                .into());
            }
        }
    }
    let probe = data_dir.join(".wotoha-self-check");
    std::fs::write(&probe, b"wotoha self-check\n")?;
    std::fs::remove_file(&probe)?;

    self_check_embedded_models().map_err(io::Error::other)?;
    let ytdlp = resolve_ytdlp_toolchain()
        .await
        .map_err(|error| io::Error::other(format!("yt-dlp resolver: {error}")))?;
    let cli_version = check_tool("yt-dlp", ytdlp.cli.path.clone()).await?;
    if ytdlp.cli.version != "unknown" && cli_version != ytdlp.cli.version {
        return Err(
            io::Error::other("selected yt-dlp CLI version did not match its manifest").into(),
        );
    }
    println!(
        "wotoha self-check: backend=cli path={} version={} origin={}",
        ytdlp.cli.path.display(),
        cli_version,
        ytdlp.cli.origin.as_str()
    );
    if !ytdlp.python.path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "selected yt-dlp Python package is unavailable",
        )
        .into());
    }
    println!(
        "wotoha self-check: backend=python-worker path={} version={} origin={}",
        ytdlp.python.path.display(),
        ytdlp.python.version,
        ytdlp.python.origin.as_str()
    );
    let deno_version = check_tool(
        "Deno",
        resolve_tool_path("WOTOHA_DENO_PATH", [PathBuf::from("/app/tools/deno")])?,
    )
    .await?;
    println!(
        "wotoha self-check: Deno version={}",
        deno_version.lines().next().unwrap_or("unknown")
    );
    println!("wotoha self-check: OK (data={})", data_dir.display());
    Ok(())
}

fn resolve_tool_path<const N: usize>(
    environment: &str,
    defaults: [PathBuf; N],
) -> Result<PathBuf, io::Error> {
    if let Some(path) = std::env::var_os(environment) {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{environment} must be an absolute path"),
            ));
        }
        return Ok(path);
    }
    defaults
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{environment} tool is unavailable"),
            )
        })
}

async fn check_tool(
    name: &str,
    path: PathBuf,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let output = tokio::process::Command::new(&path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{name} self-check failed at {} with status {}",
            path.display(),
            output.status
        ))
        .into());
    }
    let version = String::from_utf8_lossy(&output.stdout);
    if version.trim().is_empty() {
        return Err(io::Error::other(format!("{name} returned no version")).into());
    }
    Ok(version.trim().to_owned())
}

async fn ytdlp_check(directory: PathBuf) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    const DEFAULT_CANARIES: &str = "https://www.youtube.com/watch?v=H7HmzwI67ec https://www.youtube.com/watch?v=kJQP7kiw5Fk https://www.youtube.com/watch?v=dQw4w9WgXcQ";
    const CHECK_TIMEOUT: Duration = Duration::from_secs(120);
    let configured =
        std::env::var("WOTOHA_YTDLP_CANARY_URLS").unwrap_or_else(|_| DEFAULT_CANARIES.to_owned());
    let canaries = configured.split_whitespace().collect::<Vec<_>>();
    if canaries.is_empty() || canaries.len() > 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WOTOHA_YTDLP_CANARY_URLS must contain between 1 and 32 URLs",
        )
        .into());
    }
    let resolver = MediaResolver::new()?;
    let deadline = tokio::time::Instant::now() + CHECK_TIMEOUT;
    let mut all_backends_pass = true;
    for (name, backend) in [
        ("cli", YtDlpBackend::Cli),
        ("python-worker", YtDlpBackend::PythonWorker),
    ] {
        let mut passed = 0_usize;
        for (index, url) in canaries.iter().enumerate() {
            let (reason, recovered) = match tokio::time::timeout_at(
                deadline,
                resolver.check_ytdlp_candidate(&directory, backend, url),
            )
            .await
            {
                Ok(Ok(recovered)) => (None, recovered),
                Ok(Err(reason)) => (Some(reason), false),
                Err(_) => (Some("timeout".to_owned()), false),
            };
            let ok = reason.is_none();
            if let Some(reason) = reason {
                println!(
                    "wotoha ytdlp-check: backend={name} canary={} result=fail reason={reason}",
                    index + 1
                );
            } else if recovered {
                println!(
                    "wotoha ytdlp-check: backend={name} canary={} result=pass recovery=default-clients-new-session",
                    index + 1
                );
            } else {
                println!(
                    "wotoha ytdlp-check: backend={name} canary={} result=pass",
                    index + 1
                );
            }
            passed += usize::from(ok);
        }
        let backend_passes = passed.saturating_mul(3) >= canaries.len().saturating_mul(2);
        println!(
            "wotoha ytdlp-check: backend={name} passed={passed}/{} result={}",
            canaries.len(),
            if backend_passes { "pass" } else { "fail" }
        );
        all_backends_pass &= backend_passes;
    }
    if !all_backends_pass {
        println!("wotoha ytdlp-check: result=fail");
        return Err(io::Error::other("yt-dlp candidate failed its canary check").into());
    }
    Ok(())
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }

    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

#[derive(Clone)]
struct ConfiguredVoiceRuntime<R> {
    inner: R,
    default_volume: f32,
}

impl<R> ConfiguredVoiceRuntime<R> {
    fn new(inner: R, default_volume: f32) -> Self {
        Self {
            inner,
            default_volume,
        }
    }
}

#[async_trait]
impl<R> VoiceRuntime for ConfiguredVoiceRuntime<R>
where
    R: VoiceRuntime,
{
    type Error = R::Error;

    fn is_retryable_playback_error(&self, error: &Self::Error) -> bool {
        self.inner.is_retryable_playback_error(error)
    }

    fn playback_failure_kind(&self, error: &Self::Error) -> Option<PlaybackFailureKind> {
        self.inner.playback_failure_kind(error)
    }

    async fn play_track(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        request: &TrackRequest,
        events: RuntimeEventSink,
    ) -> Result<Arc<dyn RuntimeTrackHandle>, Self::Error> {
        let handle = self
            .inner
            .play_track(guild_id, session_id, playback_id, request, events)
            .await?;
        Ok(Arc::new(ConfiguredTrackHandle::new(
            handle,
            self.default_volume,
        )))
    }

    async fn play_track_with_options(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        request: &TrackRequest,
        events: RuntimeEventSink,
        mut options: TrackStartOptions,
    ) -> Result<Arc<dyn RuntimeTrackHandle>, Self::Error> {
        options.initial_gain = (self.default_volume * options.initial_gain).clamp(0.0, 2.0);
        let handle = self
            .inner
            .play_track_with_options(guild_id, session_id, playback_id, request, events, options)
            .await?;
        Ok(Arc::new(ConfiguredTrackHandle::new(
            handle,
            self.default_volume,
        )))
    }

    async fn prepare_track_with_options(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        playback_id: PlaybackId,
        request: &TrackRequest,
        events: RuntimeEventSink,
        mut options: TrackStartOptions,
    ) -> Result<Arc<dyn RuntimeTrackHandle>, Self::Error> {
        options.initial_gain = (self.default_volume * options.initial_gain).clamp(0.0, 2.0);
        let handle = self
            .inner
            .prepare_track_with_options(guild_id, session_id, playback_id, request, events, options)
            .await?;
        Ok(Arc::new(ConfiguredTrackHandle::new(
            handle,
            self.default_volume,
        )))
    }

    async fn arm_transition(
        &self,
        guild_id: GuildKey,
        session_id: u64,
        outgoing_playback_id: PlaybackId,
        incoming_playback_id: PlaybackId,
        target_position: Duration,
        generation: u64,
        events: RuntimeEventSink,
    ) -> TransitionArmResult {
        self.inner
            .arm_transition(
                guild_id,
                session_id,
                outgoing_playback_id,
                incoming_playback_id,
                target_position,
                generation,
                events,
            )
            .await
    }

    async fn analyze_track(
        &self,
        request: &TrackRequest,
    ) -> Option<wotoha_core::automix::TrackAnalysis> {
        self.inner.analyze_track(request).await
    }

    async fn analyze_track_v2(
        &self,
        request: &TrackRequest,
    ) -> Option<wotoha_core::analysis::TrackAnalysisV2> {
        self.inner.analyze_track_v2(request).await
    }

    fn cached_track_analysis(
        &self,
        request: &TrackRequest,
    ) -> Option<wotoha_core::automix::TrackAnalysis> {
        self.inner.cached_track_analysis(request)
    }

    async fn cached_track_analysis_async(
        &self,
        request: &TrackRequest,
    ) -> Option<wotoha_core::automix::TrackAnalysis> {
        self.inner.cached_track_analysis_async(request).await
    }

    fn cached_track_analysis_v2(
        &self,
        request: &TrackRequest,
    ) -> Option<wotoha_core::analysis::TrackAnalysisV2> {
        self.inner.cached_track_analysis_v2(request)
    }

    async fn disconnect_guild(&self, guild_id: GuildKey) -> Result<(), Self::Error> {
        self.inner.disconnect_guild(guild_id).await
    }
}

#[async_trait]
impl<R> VoiceGatewayRuntime for ConfiguredVoiceRuntime<R>
where
    R: VoiceGatewayRuntime,
{
    async fn ensure_joined(
        &self,
        guild_id: GuildKey,
        channel_id: ChannelKey,
    ) -> Result<bool, Self::Error> {
        self.inner.ensure_joined(guild_id, channel_id).await
    }

    async fn handle_gateway_event(&self, event: VoiceGatewayEvent) -> Result<(), Self::Error> {
        self.inner.handle_gateway_event(event).await
    }
}

struct ConfiguredTrackHandle {
    inner: Arc<dyn RuntimeTrackHandle>,
    default_volume: f32,
}

impl ConfiguredTrackHandle {
    fn new(inner: Arc<dyn RuntimeTrackHandle>, default_volume: f32) -> Self {
        Self {
            inner,
            default_volume,
        }
    }
}

#[async_trait]
impl RuntimeTrackHandle for ConfiguredTrackHandle {
    fn stop(&self) {
        self.inner.stop();
    }

    fn set_volume(&self, volume: f32) {
        self.inner
            .set_volume((self.default_volume * volume).clamp(0.0, 2.0));
    }

    fn frame_scheduled_transition_support(&self) -> FrameScheduledTransitionSupport {
        self.inner.frame_scheduled_transition_support()
    }

    fn arm_shared_output_frame(&self) -> bool {
        self.inner.arm_shared_output_frame()
    }

    fn pause(&self) {
        self.inner.pause();
    }

    fn resume(&self) {
        self.inner.resume();
    }

    async fn position(&self) -> Option<Duration> {
        self.inner.position().await
    }

    async fn seek(&self, position: Duration) -> bool {
        self.inner.seek(position).await
    }

    fn schedule_equalizer_transition(&self, transition: EqTransition) -> bool {
        self.inner.schedule_equalizer_transition(transition)
    }

    fn cancel_equalizer_transition(&self, id: u64) {
        self.inner.cancel_equalizer_transition(id);
    }
}

#[derive(Clone)]
struct ConfiguredPlayback<P> {
    inner: P,
    config: PlaybackConfig,
    pending_by_guild: Arc<Mutex<HashMap<GuildKey, usize>>>,
}

impl<P> ConfiguredPlayback<P> {
    fn new(inner: P, config: PlaybackConfig) -> Self {
        Self {
            inner,
            config,
            pending_by_guild: Arc::default(),
        }
    }
}

impl<P> ConfiguredPlayback<P>
where
    P: PlaybackService,
{
    fn reserve_enqueue(
        &self,
        guild_id: GuildKey,
    ) -> Result<PendingReservation, ConfiguredPlaybackError<P::Error>> {
        let queued = self
            .inner
            .queue_preview(guild_id, 0)
            .map(|preview| preview.total_queued())
            .unwrap_or(0);
        let mut pending_by_guild = self
            .pending_by_guild
            .lock()
            .expect("configured playback pending counters");
        let pending = pending_by_guild.get(&guild_id).copied().unwrap_or(0);
        if queued + pending >= self.config.max_queue_len
            || pending >= self.config.max_pending_enqueues
        {
            return Err(ConfiguredPlaybackError::QueueFull {
                max_queue_len: self.config.max_queue_len,
                max_pending_enqueues: self.config.max_pending_enqueues,
            });
        }

        pending_by_guild.insert(guild_id, pending + 1);
        Ok(PendingReservation::new(
            guild_id,
            Arc::clone(&self.pending_by_guild),
        ))
    }
}

struct PendingReservation {
    guild_id: GuildKey,
    pending_by_guild: Arc<Mutex<HashMap<GuildKey, usize>>>,
}

impl PendingReservation {
    fn new(guild_id: GuildKey, pending_by_guild: Arc<Mutex<HashMap<GuildKey, usize>>>) -> Self {
        Self {
            guild_id,
            pending_by_guild,
        }
    }
}

impl Drop for PendingReservation {
    fn drop(&mut self) {
        let mut pending_by_guild = self
            .pending_by_guild
            .lock()
            .expect("configured playback pending counters");
        match pending_by_guild.get_mut(&self.guild_id) {
            Some(count) if *count > 1 => *count -= 1,
            Some(_) => {
                pending_by_guild.remove(&self.guild_id);
            }
            None => {}
        }
    }
}

#[derive(Debug)]
enum ConfiguredPlaybackError<E> {
    Inner(E),
    QueueFull {
        max_queue_len: usize,
        max_pending_enqueues: usize,
    },
}

impl<E> fmt::Display for ConfiguredPlaybackError<E>
where
    E: fmt::Display,
{
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inner(error) => error.fmt(out),
            Self::QueueFull {
                max_queue_len,
                max_pending_enqueues,
            } => write!(
                out,
                "queue is full for this guild (configured limits: max_queue_len={max_queue_len}, max_pending_enqueues={max_pending_enqueues})"
            ),
        }
    }
}

impl<E> Error for ConfiguredPlaybackError<E>
where
    E: Error + 'static,
{
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Inner(error) => Some(error),
            Self::QueueFull { .. } => None,
        }
    }
}

#[async_trait]
impl<P> PlaybackService for ConfiguredPlayback<P>
where
    P: PlaybackService,
{
    type Error = ConfiguredPlaybackError<P::Error>;

    fn notify_state_update(&self, guild_id: GuildKey) {
        self.inner.notify_state_update(guild_id);
    }

    fn subscribe_playback_notices(
        &self,
    ) -> Option<tokio::sync::broadcast::Receiver<PlaybackNotice>> {
        self.inner.subscribe_playback_notices()
    }

    async fn preflight_source(&self, source_url: &str) -> Result<(), Self::Error> {
        self.inner
            .preflight_source(source_url)
            .await
            .map_err(ConfiguredPlaybackError::Inner)
    }

    async fn enqueue(
        &self,
        guild_id: GuildKey,
        source_url: &str,
    ) -> Result<EnqueueOutcome, Self::Error> {
        let _reservation = self.reserve_enqueue(guild_id)?;
        self.inner
            .enqueue(guild_id, source_url)
            .await
            .map_err(ConfiguredPlaybackError::Inner)
    }

    async fn enqueue_as(
        &self,
        guild_id: GuildKey,
        source_url: &str,
        requested_by: UserKey,
    ) -> Result<EnqueueOutcome, Self::Error> {
        let _reservation = self.reserve_enqueue(guild_id)?;
        self.inner
            .enqueue_as(guild_id, source_url, requested_by)
            .await
            .map_err(ConfiguredPlaybackError::Inner)
    }

    fn playback_failure_kind(&self, error: &Self::Error) -> Option<PlaybackFailureKind> {
        match error {
            ConfiguredPlaybackError::Inner(error) => self.inner.playback_failure_kind(error),
            ConfiguredPlaybackError::QueueFull { .. } => None,
        }
    }

    fn queue_preview(&self, guild_id: GuildKey, limit: usize) -> Option<QueuePreview> {
        self.inner.queue_preview(guild_id, limit)
    }

    fn requester_for(&self, guild_id: GuildKey, request_id: TrackRequestId) -> Option<UserKey> {
        self.inner.requester_for(guild_id, request_id)
    }

    fn voice_member_ids(&self, guild_id: GuildKey) -> Vec<UserKey> {
        self.inner.voice_member_ids(guild_id)
    }

    async fn now_playing_snapshot(&self, guild_id: GuildKey) -> Option<NowPlayingSnapshot> {
        self.inner.now_playing_snapshot(guild_id).await
    }

    async fn toggle_loop(&self, guild_id: GuildKey) -> Option<bool> {
        self.inner.toggle_loop(guild_id).await
    }

    async fn toggle_loop_for_request(
        &self,
        guild_id: GuildKey,
        request_id: TrackRequestId,
    ) -> Option<bool> {
        self.inner
            .toggle_loop_for_request(guild_id, request_id)
            .await
    }

    async fn skip(&self, guild_id: GuildKey) -> Option<bool> {
        self.inner.skip(guild_id).await
    }

    async fn skip_for_request(
        &self,
        guild_id: GuildKey,
        request_id: TrackRequestId,
    ) -> Option<bool> {
        self.inner.skip_for_request(guild_id, request_id).await
    }

    fn has_current_track(&self, guild_id: GuildKey) -> bool {
        self.inner.has_current_track(guild_id)
    }

    fn current_voice_session_id(&self, guild_id: GuildKey) -> Option<u64> {
        self.inner.current_voice_session_id(guild_id)
    }

    async fn toggle_shuffle(&self, guild_id: GuildKey) -> Option<bool> {
        self.inner.toggle_shuffle(guild_id).await
    }

    async fn toggle_shuffle_for_request(
        &self,
        guild_id: GuildKey,
        request_id: TrackRequestId,
    ) -> Option<bool> {
        self.inner
            .toggle_shuffle_for_request(guild_id, request_id)
            .await
    }

    fn shuffle_enabled(&self, guild_id: GuildKey) -> bool {
        self.inner.shuffle_enabled(guild_id)
    }

    fn automix_enabled(&self, guild_id: GuildKey) -> bool {
        self.inner.automix_enabled(guild_id)
    }

    async fn toggle_automix(&self, guild_id: GuildKey) -> Option<bool> {
        self.inner.toggle_automix(guild_id).await
    }

    async fn toggle_automix_for_request(
        &self,
        guild_id: GuildKey,
        request_id: TrackRequestId,
    ) -> Option<bool> {
        self.inner
            .toggle_automix_for_request(guild_id, request_id)
            .await
    }

    async fn restart_snapshot(&self, guild_id: GuildKey) -> Option<PlaybackRestartSnapshot> {
        self.inner.restart_snapshot(guild_id).await
    }

    async fn restore_restart_snapshot(
        &self,
        guild_id: GuildKey,
        snapshot: PlaybackRestartSnapshot,
    ) -> bool {
        self.inner
            .restore_restart_snapshot(guild_id, snapshot)
            .await
    }

    async fn disconnect_guild(&self, guild_id: GuildKey) {
        self.inner.disconnect_guild(guild_id).await;
    }

    fn bootstrap_voice_state(
        &self,
        guild_id: GuildKey,
        bot_channel: ChannelKey,
        peers: Vec<VoicePeerSnapshot>,
    ) -> VoiceUpdateDecision {
        self.inner
            .bootstrap_voice_state(guild_id, bot_channel, peers)
    }

    fn update_bot_voice_channel(&self, guild_id: GuildKey, new_channel: Option<ChannelKey>) {
        self.inner.update_bot_voice_channel(guild_id, new_channel);
    }

    fn clear_voice_state(&self, guild_id: GuildKey) {
        self.inner.clear_voice_state(guild_id);
    }

    fn apply_peer_voice_state(
        &self,
        guild_id: GuildKey,
        user_id: UserKey,
        old_channel: Option<ChannelKey>,
        new_channel: Option<ChannelKey>,
    ) -> VoiceUpdateDecision {
        self.inner
            .apply_peer_voice_state(guild_id, user_id, old_channel, new_channel)
    }

    fn voice_action_access(
        &self,
        guild_id: GuildKey,
        actor_channel: Option<ChannelKey>,
    ) -> VoiceActionAccess {
        self.inner.voice_action_access(guild_id, actor_channel)
    }

    fn voice_action_access_for_user(
        &self,
        guild_id: GuildKey,
        user_id: UserKey,
    ) -> VoiceActionAccess {
        self.inner.voice_action_access_for_user(guild_id, user_id)
    }

    fn voice_connected(&self, guild_id: GuildKey) -> bool {
        self.inner.voice_connected(guild_id)
    }

    fn loop_enabled(&self, guild_id: GuildKey) -> bool {
        self.inner.loop_enabled(guild_id)
    }
}

struct DualMakeWriter<A, B> {
    left: A,
    right: B,
}

impl<A, B> DualMakeWriter<A, B> {
    fn new(left: A, right: B) -> Self {
        Self { left, right }
    }
}

impl<'a, A, B> MakeWriter<'a> for DualMakeWriter<A, B>
where
    A: MakeWriter<'a>,
    B: MakeWriter<'a>,
{
    type Writer = DualWriter<A::Writer, B::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        DualWriter::new(self.left.make_writer(), self.right.make_writer())
    }
}

struct DualWriter<A, B> {
    left: A,
    right: B,
}

impl<A, B> DualWriter<A, B> {
    fn new(left: A, right: B) -> Self {
        Self { left, right }
    }
}

impl<A, B> Write for DualWriter<A, B>
where
    A: Write,
    B: Write,
{
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.left.write_all(buf)?;
        self.right.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.left.flush()?;
        self.right.flush()
    }
}

struct SanitizingMakeWriter<W> {
    inner: W,
}

impl<W> SanitizingMakeWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner }
    }
}

impl<'a, W> MakeWriter<'a> for SanitizingMakeWriter<W>
where
    W: MakeWriter<'a>,
{
    type Writer = SanitizingWriter<W::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        SanitizingWriter::new(self.inner.make_writer())
    }
}

struct SanitizingWriter<W> {
    inner: W,
    buffered: Vec<u8>,
}

impl<W> SanitizingWriter<W>
where
    W: Write,
{
    fn new(inner: W) -> Self {
        Self {
            inner,
            buffered: Vec::new(),
        }
    }

    fn flush_complete_lines(&mut self) -> io::Result<()> {
        while let Some(position) = self.buffered.iter().position(|byte| *byte == b'\n') {
            let line = self.buffered.drain(..=position).collect::<Vec<_>>();
            let content = &line[..line.len().saturating_sub(1)];
            self.write_sanitized(content, true)?;
        }
        Ok(())
    }

    fn flush_buffered_tail(&mut self) -> io::Result<()> {
        if self.buffered.is_empty() {
            return Ok(());
        }

        let tail = std::mem::take(&mut self.buffered);
        self.write_sanitized(&tail, false)
    }

    fn write_sanitized(&mut self, bytes: &[u8], add_newline: bool) -> io::Result<()> {
        let message = String::from_utf8_lossy(bytes);
        let sanitized = sanitize_log_message(message.as_ref());
        self.inner.write_all(sanitized.as_bytes())?;
        if add_newline {
            self.inner.write_all(b"\n")?;
        }
        Ok(())
    }
}

impl<W> Write for SanitizingWriter<W>
where
    W: Write,
{
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buffered.extend_from_slice(buf);
        self.flush_complete_lines()?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buffered_tail()?;
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ConfiguredPlayback, ConfiguredPlaybackError, ConfiguredTrackHandle, ConfiguredVoiceRuntime,
        PendingReservation,
    };
    use async_trait::async_trait;
    use std::{
        error::Error,
        fmt,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use wotoha_contracts::{
        ChannelKey, EnqueueOutcome, GuildKey, NowPlayingSnapshot, PlaybackId, PlaybackService,
        RuntimeEventSink, RuntimeTrackHandle, TrackStartOptions, UserKey, VoiceActionAccess,
        VoicePeerSnapshot, VoiceRuntime, VoiceUpdateDecision,
    };
    use wotoha_core::{
        GuildPlayerState, PreparedSource, QueuePreview, TrackMetadata, TrackRequest,
        automix::{AutoMixConfig, EqTransition, EqTransitionRole},
        config::{AutoMixPlannerMode, LoudnessConfig, PlaybackConfig},
    };
    use wotoha_telemetry::{PlaybackStart, outbox_count};

    #[derive(Clone, Default)]
    struct MockPlayback {
        queue_preview: Arc<Mutex<Option<QueuePreview>>>,
        now_playing: Arc<Mutex<Option<NowPlayingSnapshot>>>,
        enqueue_calls: Arc<AtomicUsize>,
    }

    #[derive(Debug)]
    struct MockPlaybackError;

    impl fmt::Display for MockPlaybackError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("mock playback error")
        }
    }

    impl Error for MockPlaybackError {}

    #[async_trait]
    impl PlaybackService for MockPlayback {
        type Error = MockPlaybackError;

        async fn enqueue(
            &self,
            _guild_id: GuildKey,
            source_url: &str,
        ) -> Result<EnqueueOutcome, Self::Error> {
            self.enqueue_calls.fetch_add(1, Ordering::SeqCst);
            Ok(EnqueueOutcome {
                now_playing: true,
                request: track_request(source_url),
            })
        }

        fn queue_preview(&self, _guild_id: GuildKey, _limit: usize) -> Option<QueuePreview> {
            self.queue_preview.lock().unwrap().clone()
        }

        async fn now_playing_snapshot(&self, _guild_id: GuildKey) -> Option<NowPlayingSnapshot> {
            self.now_playing.lock().unwrap().clone()
        }

        async fn toggle_loop(&self, _guild_id: GuildKey) -> Option<bool> {
            None
        }

        async fn skip(&self, _guild_id: GuildKey) -> Option<bool> {
            None
        }

        fn has_current_track(&self, _guild_id: GuildKey) -> bool {
            false
        }

        async fn toggle_shuffle(&self, _guild_id: GuildKey) -> Option<bool> {
            None
        }

        async fn disconnect_guild(&self, _guild_id: GuildKey) {}

        fn bootstrap_voice_state(
            &self,
            _guild_id: GuildKey,
            _bot_channel: ChannelKey,
            _peers: Vec<VoicePeerSnapshot>,
        ) -> VoiceUpdateDecision {
            VoiceUpdateDecision::Ignore
        }

        fn update_bot_voice_channel(&self, _guild_id: GuildKey, _new_channel: Option<ChannelKey>) {}

        fn clear_voice_state(&self, _guild_id: GuildKey) {}

        fn apply_peer_voice_state(
            &self,
            _guild_id: GuildKey,
            _user_id: UserKey,
            _old_channel: Option<ChannelKey>,
            _new_channel: Option<ChannelKey>,
        ) -> VoiceUpdateDecision {
            VoiceUpdateDecision::Ignore
        }

        fn voice_action_access(
            &self,
            _guild_id: GuildKey,
            _actor_channel: Option<ChannelKey>,
        ) -> VoiceActionAccess {
            VoiceActionAccess::NoActiveChannel
        }
    }

    struct MockTrackHandle {
        stopped: Arc<AtomicUsize>,
        volumes: Arc<Mutex<Vec<f32>>>,
        equalizer_transitions: Arc<Mutex<Vec<EqTransition>>>,
        cancelled_equalizers: Arc<Mutex<Vec<u64>>>,
    }

    #[async_trait]
    impl RuntimeTrackHandle for MockTrackHandle {
        fn stop(&self) {
            self.stopped.fetch_add(1, Ordering::SeqCst);
        }

        fn set_volume(&self, volume: f32) {
            self.volumes.lock().unwrap().push(volume);
        }

        fn schedule_equalizer_transition(&self, transition: EqTransition) -> bool {
            self.equalizer_transitions.lock().unwrap().push(transition);
            true
        }

        fn cancel_equalizer_transition(&self, id: u64) {
            self.cancelled_equalizers.lock().unwrap().push(id);
        }
    }

    #[derive(Clone, Default)]
    struct MockVoiceRuntime {
        start_options: Arc<Mutex<Vec<TrackStartOptions>>>,
        volumes: Arc<Mutex<Vec<f32>>>,
    }

    #[async_trait]
    impl VoiceRuntime for MockVoiceRuntime {
        type Error = MockPlaybackError;

        async fn play_track(
            &self,
            _guild_id: GuildKey,
            _session_id: u64,
            _playback_id: PlaybackId,
            _request: &TrackRequest,
            _events: RuntimeEventSink,
        ) -> Result<Arc<dyn RuntimeTrackHandle>, Self::Error> {
            Ok(Arc::new(MockTrackHandle {
                stopped: Arc::default(),
                volumes: self.volumes.clone(),
                equalizer_transitions: Arc::default(),
                cancelled_equalizers: Arc::default(),
            }))
        }

        async fn play_track_with_options(
            &self,
            guild_id: GuildKey,
            session_id: u64,
            playback_id: PlaybackId,
            request: &TrackRequest,
            events: RuntimeEventSink,
            options: TrackStartOptions,
        ) -> Result<Arc<dyn RuntimeTrackHandle>, Self::Error> {
            self.start_options.lock().unwrap().push(options);
            self.play_track(guild_id, session_id, playback_id, request, events)
                .await
        }

        async fn disconnect_guild(&self, _guild_id: GuildKey) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    fn playback_config(max_queue_len: usize, max_pending_enqueues: usize) -> PlaybackConfig {
        PlaybackConfig {
            default_volume: 0.25,
            loudness: LoudnessConfig {
                enabled: true,
                target_lufs: -16.0,
                max_boost_db: 6.0,
                true_peak_ceiling_dbtp: -2.0,
            },
            max_queue_len,
            max_pending_enqueues,
            automix: AutoMixConfig {
                enabled: true,
                crossfade: Duration::from_secs(8),
                max_tempo_adjustment: 0.06,
                min_beat_confidence: 0.7,
            },
            automix_v2_shadow_enabled: false,
            automix_planner_mode: AutoMixPlannerMode::Legacy,
            automix_beatmatch: Default::default(),
        }
    }

    fn track_request(key: &str) -> TrackRequest {
        let track_url = format!("https://example.invalid/{key}");
        TrackRequest::new(
            "test",
            key,
            track_url.clone(),
            track_url.clone(),
            format!("https://media.example.invalid/{key}.opus"),
            PreparedSource::http(
                format!("https://stream.example.invalid/{key}.opus"),
                Vec::new(),
                None,
                None,
            ),
            TrackMetadata::new(key, "tester", track_url, None, None),
        )
    }

    fn queued_preview(total_queued: usize) -> QueuePreview {
        let mut state = GuildPlayerState::default();
        state.enqueue(track_request("current"));
        for index in 0..total_queued {
            state.enqueue(track_request(&format!("queued-{index}")));
        }
        state.queue_preview(0)
    }

    #[tokio::test]
    async fn configured_playback_rejects_queue_limit_before_inner_enqueue() {
        let inner = MockPlayback::default();
        *inner.queue_preview.lock().unwrap() = Some(queued_preview(1));
        let playback = ConfiguredPlayback::new(inner.clone(), playback_config(1, 1));

        let result = playback.enqueue(GuildKey::new(1), "overflow").await;

        assert!(matches!(
            result,
            Err(ConfiguredPlaybackError::QueueFull { .. })
        ));
        assert_eq!(inner.enqueue_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn configured_playback_forwards_now_playing_snapshot() {
        let inner = MockPlayback::default();
        let request = track_request("current");
        let expected = NowPlayingSnapshot {
            playback_id: PlaybackId::new(42),
            request_id: request.request_id,
            provider_id: Arc::from("youtube"),
            metadata: request.metadata,
            position: Some(Duration::from_secs(7)),
            expected_end_unix_seconds: Some(1_800_000_000),
        };
        *inner.now_playing.lock().unwrap() = Some(expected.clone());
        let playback = ConfiguredPlayback::new(inner, playback_config(8, 1));

        let actual = playback.now_playing_snapshot(GuildKey::new(1)).await;

        assert_eq!(actual, Some(expected));
    }

    #[test]
    fn pending_reservation_releases_counter_on_drop() {
        let inner = MockPlayback::default();
        let playback = ConfiguredPlayback::new(inner, playback_config(8, 1));
        let guild_id = GuildKey::new(2);
        let reservation = playback.reserve_enqueue(guild_id).unwrap();

        assert!(matches!(
            playback.reserve_enqueue(guild_id),
            Err(ConfiguredPlaybackError::QueueFull { .. })
        ));

        drop(reservation);

        let _next: PendingReservation = playback.reserve_enqueue(guild_id).unwrap();
    }

    #[test]
    fn configured_track_handle_applies_default_volume() {
        let stopped = Arc::new(AtomicUsize::new(0));
        let volumes = Arc::new(Mutex::new(Vec::new()));
        let inner = Arc::new(MockTrackHandle {
            stopped: stopped.clone(),
            volumes: volumes.clone(),
            equalizer_transitions: Arc::default(),
            cancelled_equalizers: Arc::default(),
        });
        let handle = ConfiguredTrackHandle::new(inner, 0.25);

        handle.set_volume(0.4);
        handle.stop();

        assert_eq!(*volumes.lock().unwrap(), vec![0.1]);
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn configured_voice_runtime_composes_master_and_track_gain_once() {
        let inner = MockVoiceRuntime::default();
        let runtime = ConfiguredVoiceRuntime::new(inner.clone(), 0.25);
        let (events, _receiver) = RuntimeEventSink::channel();
        let handle = runtime
            .play_track_with_options(
                GuildKey::new(1),
                1,
                PlaybackId::new(1),
                &track_request("track"),
                events,
                TrackStartOptions {
                    initial_gain: 0.5,
                    ..TrackStartOptions::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(inner.start_options.lock().unwrap()[0].initial_gain, 0.125);
        handle.set_volume(0.5);
        assert_eq!(*inner.volumes.lock().unwrap(), vec![0.125]);
    }

    #[test]
    fn configured_track_handle_forwards_equalizer_control() {
        let equalizer_transitions = Arc::new(Mutex::new(Vec::new()));
        let cancelled_equalizers = Arc::new(Mutex::new(Vec::new()));
        let inner = Arc::new(MockTrackHandle {
            stopped: Arc::default(),
            volumes: Arc::default(),
            equalizer_transitions: equalizer_transitions.clone(),
            cancelled_equalizers: cancelled_equalizers.clone(),
        });
        let handle = ConfiguredTrackHandle::new(inner, 0.25);
        let transition = EqTransition {
            id: 7,
            source_start: Duration::from_secs(30),
            duration: Duration::from_secs(8),
            role: EqTransitionRole::Outgoing,
            harmonic_compatibility: None,
        };

        assert!(handle.schedule_equalizer_transition(transition));
        handle.cancel_equalizer_transition(transition.id);

        assert_eq!(*equalizer_transitions.lock().unwrap(), vec![transition]);
        assert_eq!(*cancelled_equalizers.lock().unwrap(), vec![transition.id]);
    }

    fn telemetry_test_directory() -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "wotoha-app-telemetry-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn disabled_telemetry_does_not_create_or_change_the_database() {
        let directory = telemetry_test_directory();
        let database = directory.join("telemetry.sqlite3");

        assert!(super::open_telemetry(false, &database).is_none());
        assert!(!database.exists());

        let existing = b"existing telemetry data";
        std::fs::write(&database, existing).unwrap();
        assert!(super::open_telemetry(false, &database).is_none());
        assert_eq!(std::fs::read(&database).unwrap(), existing);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn enabled_telemetry_records_an_event() {
        let directory = telemetry_test_directory();
        let database = directory.join("telemetry.sqlite3");
        let recorder = super::open_telemetry(true, &database).unwrap();
        let playback_id = recorder.start(
            PlaybackStart {
                guild_id: "18446744073709551615".to_owned(),
                source: "youtube".to_owned(),
                source_id: Some("video-id".to_owned()),
                request_source: None,
                request_source_id: None,
                request_url: None,
                source_url: Some("https://www.youtube.com/watch?v=video-id".to_owned()),
                title: Some("Test track".to_owned()),
                artist: Some("Test artist".to_owned()),
                artwork_url: None,
                duration_ms: Some(100),
                isrc: None,
                requested_by: None,
                enqueue_type: "manual".to_owned(),
            },
            Default::default(),
        );
        std::thread::sleep(Duration::from_millis(30));
        recorder.finish(&playback_id, "completed");
        recorder.interrupt_all();
        drop(recorder);

        assert_eq!(outbox_count(&database).unwrap(), 1);

        std::fs::remove_dir_all(directory).unwrap();
    }
}
